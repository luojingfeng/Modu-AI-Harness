//! Multi-tab container.
//!
//! # Memory design
//!
//! There can be many tabs (one per session), but **they do not all need to
//! keep a line buffer resident**. There is a hard cap on how many tabs keep
//! a buffer at once; beyond it the least-recently visited one is frozen —
//! freezing only clears the line buffer, keeps the input draft and the tab
//! itself, and refetching history from the server by window when switched
//! back to.
//!
//! That makes the TUI memory upper bound `MAX_BUFFERED_TABS × per-pane cap`,
//! independent of the session total. That is where "one TUI process, many
//! tabs" saves memory versus "one process per session".

use modu_protocol::{ActivityState, SessionId};

use crate::pane::Pane;
use crate::subagent::{
    Lifecycle, MAX_SUBAGENTS, Row, SubagentStatus, SubagentView, parse_lifecycle, split_wire,
};
use crate::todo::{TodoItem, TodoStatus};

/// Cap on how many tabs keep a line buffer at once.
///
/// 8 × 5000 lines × ~80 chars ≈ 3.2 MB, inside the TUI's 6 MB budget.
pub const MAX_BUFFERED_TABS: usize = 8;

/// 为解析清单块留多长的文本尾巴（字符）。
///
/// 一个清单块最多 `MAX_PLAN_ITEMS` 条、每条一两百字，4 KB 足够装下整块；留得再长
/// 只是让"上一次的清单块"更容易被误当成最新的那一块。
const PLAN_TAIL_CHARS: usize = 4096;

/// A tab's running state. Used for the tab-bar icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabState {
    /// Idle, waiting for input.
    Idle,
    /// Generating.
    Streaming,
    /// The last request errored.
    Error,
    /// The session is stopped on an out-of-bounds operation, waiting for the
    /// user to approve or deny.
    ///
    /// A distinct state rather than reusing `Streaming`: this is not "running",
    /// it is "stuck, and only the user can move it".
    AwaitingApproval,
}

impl TabState {
    /// Status icon on the tab bar.
    pub fn icon(self) -> &'static str {
        match self {
            TabState::Idle => "·",
            TabState::Streaming => "●",
            TabState::Error => "✗",
            TabState::AwaitingApproval => "⚠",
        }
    }
}

/// 一条排队中的消息。
///
/// 存的是**显示用正文 + 附件表**，而不是展开后的正文：排队的消息回头也要能
/// 在消息区显示成短标签，而编辑它时要能把真路径一起放回草稿。真路径只在
/// 真正发出去的那一刻由 [`crate::attach::expand`] 换回来，只有一份真源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub shown: String,
    pub attachments: Vec<crate::attach::Attachment>,
}

/// One tab: one session + its pane.
#[derive(Debug)]
pub struct Tab {
    pub session: SessionId,
    /// Backend's writable persistent log, used to reboot this exact conversation.
    pub persistent_id: Option<String>,
    title: String,
    pane: Pane,
    state: TabState,
    activity: ActivityState,
    /// Whether it still holds a line buffer. A frozen tab needs to refetch
    /// history when switched back to.
    buffered: bool,
    /// Sequence number of the last time this became the active tab, for LRU freeze.
    last_active: u64,
    /// Pending approval to answer: (request_id, call summary).
    pending_approval: std::collections::VecDeque<(u64, String)>,
    pub approval_selected: usize,
    pub approval_scroll: usize,
    pub questions: std::collections::VecDeque<crate::question::QuestionDialog>,
    pub queued: std::collections::VecDeque<Queued>,
    pub queue_paused: bool,
    /// 刚刚发过一次**插队**，还在等它引发的那个 `Interrupted`。
    ///
    /// 插队和"按 Esc 停下"在后端是同一个事件，前端只能靠自己刚做过什么来区分：
    /// 按 Esc 停的是"别干了"，队列得跟着停；插队是"先办这条"，队列该继续排着。
    /// 没有这一格，插队之后剩下那几条会莫名其妙地卡住，得按一次 Ctrl+R 才动。
    pub interjected: bool,
    pub yolo: bool,
    pub resetting: bool,
}

impl Tab {
    pub fn pane(&self) -> &Pane {
        &self.pane
    }

    pub fn pane_mut(&mut self) -> &mut Pane {
        &mut self.pane
    }

    pub fn state(&self) -> TabState {
        self.state
    }

    pub fn activity(&self) -> ActivityState {
        self.activity
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn is_buffered(&self) -> bool {
        self.buffered
    }
}

/// 一个正在跑的 goal。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalRun {
    pub objective: String,
    /// 已经跑到第几轮（0 = 刚开跑，还没打完第一轮）。
    pub round: u32,
}

/// 子代理配额，前端自己的副本（`modu-tui` 不依赖 `modu-core`，这是**过线**的那一份）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwarmLimits {
    pub root_limit: u32,
    /// 单层最大数：同一层级同时在跑的上限。
    pub max_concurrent: u32,
    /// 整体最大数：一个进程内**所有层级加起来**的 agent 总数。
    pub max_total: u32,
    /// 嵌套深度上限（主会话是 0）。
    pub max_depth: u32,
}

/// 什么地方在等人操作。
///
/// 终端的状态上报要靠它区分 `blocked` 的种类（批准 / 提问）：`kind` 只有在
/// `blocked` 里才有意义，而两种 "blocked" 对用户是两件事。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attention {
    /// 一个越界的工具调用在等批准。
    Approval,
    /// 模型在等用户回答。
    Question,
}

/// Multi-tab application state.
#[derive(Debug)]
pub struct App {
    /// MCP servers as the backend last reported them (`Event::McpServers`).
    pub mcp: Vec<modu_protocol::McpServerView>,
    /// Bumped on every report, so an open `/mcp` list knows to refresh.
    pub mcp_revision: u64,
    tabs: Vec<Tab>,
    active: usize,
    /// Monotonically increasing visit sequence.
    clock: u64,
    /// Whether the connection is still valid.
    connected: bool,
    /// Child agents observed on the parent stream (Grok tasks pane).
    subagents: Vec<SubagentView>,
    /// The model's todo list per session, as last reported by `UpdatePlan`.
    ///
    /// Per session, not per tab-position: a session's plan outlives the turn
    /// that wrote it — it is the session's plan, and switching tabs must not
    /// hand one session another's list.
    todos: std::collections::HashMap<SessionId, Vec<TodoItem>>,
    /// 每个会话最近流过的文本尾巴，专供清单解析（见 [`Self::absorb_plan`]）。
    plan_tail: std::collections::HashMap<SessionId, String>,
    /// 正在跑的 goal（会话 → 目标）。`None` 表示这一轮之后没有在跑的。
    ///
    /// 开始/结束由后端的 `GoalState` 事件说了算；**轮次**从循环自己打的
    /// `[Goal round N]` 里认（那是唯一由循环保证的标记）。
    goal: std::collections::HashMap<SessionId, GoalRun>,
    /// 重连之后等第一份 `Window`（见 [`Self::mark_reattach_pending`]）。
    reattach_pending: bool,
    /// 后端当前生效的子代理配额，按会话记。
    ///
    /// **来自后端的 `SwarmLimits` 事件**，不是客户端自己发出去的那个数：弹窗里显示的
    /// 必须是"真正在用的"（后端会钳制、也有自己的默认值），否则用户看到的数与自己的
    /// 设置无关。
    swarm: std::collections::HashMap<SessionId, SwarmLimits>,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    pub fn new() -> Self {
        Self {
            mcp: Vec::new(),
            mcp_revision: 0,
            tabs: Vec::new(),
            active: 0,
            clock: 0,
            connected: true,
            subagents: Vec::new(),
            todos: std::collections::HashMap::new(),
            plan_tail: std::collections::HashMap::new(),
            goal: std::collections::HashMap::new(),
            swarm: std::collections::HashMap::new(),
            reattach_pending: false,
        }
    }

    /// 重连上了，等第一份 `Window` 回来。
    ///
    /// 那份转录是从服务端**重取**的（屏幕上的内容在重取之前已经清掉），而断线
    /// 期间流过去、推送失败被丢掉的字节没有第二次机会——所以重取回来的转录里
    /// **不会有**那些文本。回来的那一份要当面说清楚这件事，否则用户会以为
    /// "刚才明明跑了一段，怎么没了"。
    pub fn mark_reattach_pending(&mut self) {
        self.reattach_pending = true;
    }

    /// 取一次"刚重连过"的标记（只报一次）。
    pub fn take_reattach_pending(&mut self) -> bool {
        std::mem::take(&mut self.reattach_pending)
    }

    /// The plan as last reported for this session, if any.
    pub fn todos(&self, session: SessionId) -> Option<&Vec<TodoItem>> {
        self.todos.get(&session)
    }

    /// 活动会话正在跑的 goal（没有就是 `None`）。
    pub fn goal(&self) -> Option<&GoalRun> {
        let session = self.active_tab()?.session;
        self.goal.get(&session)
    }

    /// 后端说"开始跑"（`objective` 有值）或"跑完了"（`None`）。
    pub fn set_goal(&mut self, session: SessionId, objective: Option<String>) {
        match objective {
            Some(objective) => {
                self.goal.insert(
                    session,
                    GoalRun {
                        objective,
                        round: 0,
                    },
                );
            }
            None => {
                self.goal.remove(&session);
            }
        }
    }

    /// 从正文里认轮次：`[Goal round 3]`。
    ///
    /// 只认**正在跑**的会话，且只增不减：循环打的这行也可能出现在历史回溯里，
    /// 让回溯把轮次改小会让标记跳回去。
    fn absorb_goal_round(&mut self, session: SessionId, text: &str) {
        let mut latest = 0;
        for line in text.lines() {
            if let Some(rest) = line.trim().strip_prefix("[Goal round ")
                && let Some(n) = rest.trim_end_matches(']').trim().parse::<u32>().ok()
            {
                latest = latest.max(n);
            }
        }
        if latest == 0 {
            return;
        }
        if let Some(run) = self.goal.get_mut(&session)
            && latest > run.round
        {
            run.round = latest;
        }
    }

    /// 活动标签页所在会话的配额，后端还没报过就是 `None`。
    pub fn swarm_limits(&self) -> Option<SwarmLimits> {
        let session = self.active_tab()?.session;
        self.swarm.get(&session).copied()
    }

    pub fn set_swarm_limits(&mut self, session: SessionId, limits: SwarmLimits) {
        self.swarm.insert(session, limits);
    }

    /// Whether any item is mid-execution — the strip's spinner is the only
    /// thing that changes without an event, so the loop has to keep ticking.
    pub fn has_running_todo(&self) -> bool {
        self.active_tab()
            .and_then(|tab| self.todos.get(&tab.session))
            .is_some_and(|items| items.iter().any(|i| i.status == TodoStatus::InProgress))
    }

    /// 每个打开标签页的会话 id，按标签顺序（重连后要逐个补订阅/历史/计划）。
    pub fn tabs_in_order(&self) -> Vec<SessionId> {
        self.tabs.iter().map(|t| t.session).collect()
    }

    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    pub fn active_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active)
    }

    pub fn set_connected(&mut self, ok: bool) {
        self.connected = ok;
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn subagents(&self) -> &[SubagentView] {
        &self.subagents
    }

    /// 当前标签页的子代理，按**显示顺序**排好（父在前、它的孩子紧跟其后），
    /// 每个都带上层级编号。
    ///
    /// 条带、Ctrl+G 面板、方向键选中的那一行、回车打开的那一个，四处都用这一份
    /// 顺序：各排各的，选中的行和打开的代理迟早对不上。
    pub fn subagent_tree(&self) -> Vec<Row<'_>> {
        let session = self.active_tab().map(|tab| tab.session);
        crate::subagent::tree(self.subagents.iter().filter(|s| Some(s.session) == session))
    }

    pub fn subagent_mut(&mut self, id: u64) -> Option<&mut SubagentView> {
        let session = self.active_tab().map(|t| t.session)?;
        self.subagent_for_mut(session, id)
    }

    fn subagent_for_mut(&mut self, session: u64, id: u64) -> Option<&mut SubagentView> {
        self.subagents
            .iter_mut()
            .find(|s| s.id == id && s.session == session)
    }

    /// Apply one structured sub-agent update (protocol 10).
    ///
    /// Same records as the text path below (`ingest_delta`), so the strip, the
    /// tasks pane and the framed view do not care which one fed them; this one
    /// additionally fills the child's own pane with tool cards and diffs.
    pub fn apply_subagent(&mut self, session: SessionId, update: modu_protocol::SubagentUpdate) {
        use modu_protocol::SubagentUpdate as U;
        let id = update.id();
        // A bare Usage tick for an unknown id (e.g. from an older server's
        // internal reviewer) must not conjure a phantom `Running` subagent row.
        if !matches!(update, U::Usage { .. }) {
            self.ensure_subagent(session, id);
        }
        let Some(sa) = self.subagent_for_mut(session, id) else {
            return;
        };
        match update {
            U::Started {
                parent,
                depth,
                topic,
                agent_type,
                model,
                background,
                ..
            } => {
                // A reused identity starts a new run: its clock restarts.
                if sa.status != SubagentStatus::Running || sa.finished.is_some() {
                    sa.started = std::time::Instant::now();
                    sa.finished = None;
                }
                sa.depth = depth;
                if parent.is_some() {
                    sa.parent = parent;
                }
                sa.status = SubagentStatus::Running;
                sa.activity = "Thinking".into();
                if !topic.is_empty() {
                    sa.topic = topic.clone();
                }
                sa.agent_type = agent_type;
                sa.model = model;
                sa.background = background;
                sa.pane.begin_turn();
                sa.pane.push_line(format!("› {topic}"));
                sa.pane.push_line("");
                sa.pane.mark_turn_start();
            }
            U::Text { text, .. } => {
                sa.push_transcript(&text);
                sa.pane.push_text(&text);
                let line = text.lines().last().unwrap_or("").trim();
                if !line.is_empty() {
                    sa.activity = line.chars().take(48).collect();
                }
            }
            U::ToolStarted {
                call_id,
                name,
                headline,
                ..
            } => {
                sa.tool_calls = sa.tool_calls.saturating_add(1);
                sa.activity = headline.chars().take(48).collect();
                sa.pane.tool_started(call_id, name, headline);
            }
            U::ToolFinished {
                call_id,
                ok,
                preview,
                diff,
                ..
            } => sa.pane.tool_finished(&call_id, ok, &preview, diff),
            U::Usage { tokens, .. } => sa.tokens = tokens,
            U::Finished {
                ok,
                tokens,
                tool_calls,
                ..
            } => {
                sa.status = if ok {
                    SubagentStatus::Done
                } else {
                    SubagentStatus::Failed
                };
                sa.tokens = tokens;
                sa.tool_calls = sa.tool_calls.max(tool_calls);
                sa.finished = Some(std::time::Instant::now());
                sa.pane.settle_tools();
            }
            U::Restored {
                parent,
                depth,
                topic,
                agent_type,
                ok,
                tokens,
                transcript,
                ..
            } => {
                sa.parent = parent;
                sa.depth = depth;
                sa.topic = topic;
                sa.agent_type = agent_type;
                sa.status = if ok {
                    SubagentStatus::Done
                } else {
                    SubagentStatus::Failed
                };
                sa.tokens = tokens;
                sa.activity = "restored".into();
                sa.finished = Some(sa.started);
                sa.transcript.clear();
                sa.push_transcript(&transcript);
                sa.pane = crate::pane::Pane::with_cap(crate::subagent::CHILD_PANE_ROWS);
                sa.pane.push_text(&transcript);
                sa.pane.push_line("");
            }
        }
    }

    /// The running children of the active tab, in tree order.
    pub fn running_subagent_ids(&self) -> Vec<u64> {
        self.subagent_tree()
            .iter()
            .filter(|row| row.agent.status == SubagentStatus::Running)
            .map(|row| row.agent.id)
            .collect()
    }

    /// Ingest a parent delta: strip child-multiplexed chunks, update
    /// lifecycle blocks, return the text that belongs on the parent scrollback.
    pub fn ingest_delta(&mut self, session: SessionId, text: &str) -> String {
        let (display, kids) = split_wire(text);
        for (id, chunk) in kids {
            self.ensure_subagent(session, id);
            if let Some(sa) = self.subagent_for_mut(session, id) {
                sa.push_transcript(&chunk);
                let line = chunk.lines().last().unwrap_or("").trim();
                if !line.is_empty() {
                    sa.activity = line.chars().take(48).collect();
                }
            }
        }
        self.absorb_plan(session, &display);
        self.absorb_goal_round(session, &display);
        for ev in parse_lifecycle(&display) {
            match ev {
                Lifecycle::Usage { id, tokens } => {
                    if let Some(sa) = self.subagent_for_mut(session, id) {
                        sa.tokens = tokens;
                    }
                }
                Lifecycle::Started {
                    id,
                    topic,
                    depth,
                    parent,
                } => {
                    self.ensure_subagent(session, id);
                    if let Some(sa) = self.subagent_for_mut(session, id) {
                        // 已结束的身份被复用时从本轮重新计时；运行中的重复
                        // started 标记只是重放，不能清零正在增长的时长。
                        if sa.status != SubagentStatus::Running {
                            sa.started = std::time::Instant::now();
                            sa.finished = None;
                        }
                        // 层级与父都来自标记行。父是**归属**：整棵树的编号和顺序都
                        // 从它长出来，缺了这一格，同层的孩子就只能排成平级行。
                        sa.depth = depth;
                        // 和主题一样只在报上来时写：重申一次 started（重放、重连）
                        // 不该把父子关系抹掉——那会让一整棵子树在屏幕上散开。
                        if parent.is_some() {
                            sa.parent = parent;
                        }
                        sa.status = SubagentStatus::Running;
                        sa.activity = "Thinking".into();
                        // 只在父进程报了主题时才写：重申一次 started（重放、重连）
                        // 不该把已经拿到的主题抹掉。
                        if !topic.is_empty() {
                            sa.topic = topic;
                        }
                    }
                }
                Lifecycle::Finished { id, tokens, ok } => {
                    self.ensure_subagent(session, id);
                    if let Some(sa) = self.subagent_for_mut(session, id) {
                        sa.status = if ok {
                            SubagentStatus::Done
                        } else {
                            SubagentStatus::Failed
                        };
                        sa.tokens = tokens;
                        sa.finished = Some(std::time::Instant::now());
                    }
                }
                Lifecycle::ReportHeader { id, meta } => {
                    self.ensure_subagent(session, id);
                    if let Some(sa) = self.subagent_for_mut(session, id) {
                        if sa.transcript.is_empty() {
                            sa.transcript.push_str(&meta);
                            sa.transcript.push('\n');
                        }
                    }
                }
            }
        }
        display
    }

    /// Store a plan block that arrived on the stream, if one did.
    ///
    /// A block that does not parse (split delta, unknown format) leaves the
    /// previous list in place — the strip is a progress display, and a list
    /// that flickers to half its length is worse than one update behind.
    ///
    /// 每一项的开始时间在这里兜住：解析不带时间戳，只有"上一版就是 InProgress"
    /// 才沿用旧起点，否则转圈会随着每次更新从头开始转。
    /// 用后端那份计划覆盖条带（`Op::GetPlan` → `Event::PlanState`）。
    ///
    /// 与解析文本那条路共用 [`Self::set_plan`]：同一个会话的计划只有一份状态，
    /// 两个来源（流过的清单块、后端权威状态）不该各自维护一套。
    pub fn set_plan(&mut self, session: SessionId, items: Vec<(String, TodoStatus)>) {
        let previous = self.todos.get(&session);
        let now = std::time::Instant::now();
        let items: Vec<TodoItem> = items
            .into_iter()
            .map(|(step, status)| {
                // 同一项还在进行：保留它的起点时间，转圈才不会因为"重新取了一次"
                // 就跳回第一帧（那会让人以为任务刚刚重开）。
                let since = previous
                    .and_then(|old| {
                        old.iter()
                            .find(|i| i.step == step && i.status == TodoStatus::InProgress)
                            .map(|i| i.since)
                    })
                    .filter(|_| status == TodoStatus::InProgress)
                    .unwrap_or(now);
                TodoItem {
                    step,
                    status,
                    since,
                }
            })
            .collect();
        if items.is_empty() {
            self.todos.remove(&session);
        } else {
            self.todos.insert(session, items);
        }
    }

    fn absorb_plan(&mut self, session: SessionId, text: &str) {
        // 清单块可能**跨分片**到达（一次工具结果被切成几个 delta）。只看当前这一片
        // 会解析失败，于是"保持上一版清单"——条带就停在旧版本上不动了，正是用户
        // 报的那个"进程在走、列表不刷新"。所以拿一段滚动的尾巴来解析：整块只要
        // 落在尾巴里就认得出来。
        let tail = self.plan_tail.entry(session).or_default();
        tail.push_str(text);
        if tail.len() > PLAN_TAIL_CHARS {
            // 按**字符**边界裁，不切在多字节中间
            let cut = tail.len() - PLAN_TAIL_CHARS;
            let cut = (cut..tail.len())
                .find(|i| tail.is_char_boundary(*i))
                .unwrap_or(cut);
            *tail = tail[cut..].to_string();
        }
        let Some(parsed) = crate::todo::parse(tail) else {
            return;
        };
        // A completed list is a backend claim that must have passed the server-side TODO
        // review gate. Do not let an assistant sentence, a copied transcript fragment, or
        // an unverified UpdatePlan delta mark the strip complete. The authoritative
        // `PlanState` event is allowed to apply it after the gate commits the plan.
        if !parsed.is_empty()
            && parsed
                .iter()
                .all(|(_, status)| *status == crate::todo::TodoStatus::Completed)
        {
            return;
        }
        self.set_plan(session, parsed);
    }

    fn ensure_subagent(&mut self, session: SessionId, id: u64) {
        if self
            .subagents
            .iter()
            .any(|s| s.id == id && s.session == session)
        {
            return;
        }
        if self.subagents.len() >= MAX_SUBAGENTS {
            // Never evict a running child: the user may be watching it, and the
            // tasks pane would lose the entry rather than the memory.
            match self
                .subagents
                .iter()
                .position(|s| s.status != SubagentStatus::Running)
            {
                Some(i) => {
                    self.subagents.remove(i);
                }
                None => return,
            }
        }
        self.subagents.push(SubagentView {
            depth: 1,
            parent: None,
            id,
            session,
            // 主题由随后的 `started` 事件补上；在它到达之前条带只显示 `agent#N`
            topic: String::new(),
            status: SubagentStatus::Running,
            started: std::time::Instant::now(),
            finished: None,
            tokens: 0,
            activity: "Thinking".into(),
            transcript: String::new(),
            agent_type: String::new(),
            model: String::new(),
            background: false,
            tool_calls: 0,
            pane: crate::pane::Pane::with_cap(crate::subagent::CHILD_PANE_ROWS),
        });
    }

    // ── Tab management ──

    /// Open a new tab, activate it, and return its index.
    pub fn open_tab(&mut self, session: SessionId, title: impl Into<String>) -> usize {
        self.clock += 1;
        let tab = Tab {
            session,
            persistent_id: None,
            title: title.into(),
            pane: Pane::new(),
            state: TabState::Idle,
            activity: ActivityState::Thinking,
            buffered: true,
            last_active: self.clock,
            pending_approval: Default::default(),
            approval_selected: 0,
            approval_scroll: 0,
            questions: Default::default(),
            queued: Default::default(),
            queue_paused: false,
            interjected: false,
            yolo: false,
            resetting: false,
        };
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        self.enforce_buffer_budget();
        self.active
    }

    /// Close a tab. When the active tab is closed, switch to a neighbour.
    pub fn close_tab(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.active = 0;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        } else if index < self.active {
            self.active -= 1;
        }
        self.touch_active();
        self.enforce_buffer_budget();
        true
    }

    /// Switch to the given tab.
    pub fn switch_to(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        self.active = index;
        self.touch_active();
        self.enforce_buffer_budget();
        true
    }

    /// Switch to the next tab (wrapping).
    pub fn next_tab(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        self.switch_to((self.active + 1) % self.tabs.len());
    }

    /// Switch to the previous tab (wrapping).
    pub fn prev_tab(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        self.switch_to((self.active + self.tabs.len() - 1) % self.tabs.len());
    }

    /// Find a tab index by session id.
    pub fn index_of(&self, session: SessionId) -> Option<usize> {
        self.tabs.iter().position(|t| t.session == session)
    }

    /// Mutable pane reference by session id.
    ///
    /// Event routing depends on this: modu events carry a session id, panes
    /// are stored per tab.
    pub fn pane_for(&mut self, session: SessionId) -> Option<&mut Pane> {
        self.index_of(session).map(|i| &mut self.tabs[i].pane)
    }

    pub fn tab_for_mut(&mut self, session: SessionId) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.session == session)
    }

    /// Set the state of a session's tab.
    pub fn set_state(&mut self, session: SessionId, state: TabState) {
        if let Some(i) = self.index_of(session) {
            self.tabs[i].state = state;
            if state == TabState::Streaming {
                self.tabs[i].activity = ActivityState::Thinking;
            }
            if state != TabState::Idle {
                // Error or streaming tabs are worth keeping visible; keep their buffer
                self.clock += 1;
                let c = self.clock;
                self.tabs[i].last_active = c;
            }
        }
    }

    pub fn state_of(&self, session: SessionId) -> Option<TabState> {
        self.index_of(session).map(|i| self.tabs[i].state)
    }

    pub fn set_activity(&mut self, session: SessionId, activity: ActivityState) {
        if let Some(i) = self.index_of(session) {
            self.tabs[i].activity = activity;
            self.clock += 1;
            self.tabs[i].last_active = self.clock;
        }
    }

    /// Record (or clear) a pending approval for a session.
    pub fn set_pending_approval(&mut self, session: SessionId, pending: Option<(u64, String)>) {
        if let Some(i) = self.index_of(session) {
            let tab = &mut self.tabs[i];
            if let Some(pending) = pending {
                if !tab.pending_approval.iter().any(|p| p.0 == pending.0) {
                    tab.pending_approval.push_back(pending);
                }
            } else {
                tab.pending_approval.pop_front();
                tab.approval_selected = 0;
                tab.approval_scroll = 0;
            }
        }
    }

    /// Pending approval on the currently active tab.
    pub fn active_pending_approval(&self) -> Option<(u64, String)> {
        self.active_tab()
            .and_then(|t| t.pending_approval.front().cloned())
    }

    /// Pending approval anywhere, with the session it belongs to.
    ///
    /// The auto-approve path needs the session to reply to; the key path only
    /// ever acts on the tab in front of the user.
    pub fn active_pending_approval_full(&self) -> Option<(SessionId, u64, String)> {
        self.tabs.iter().find_map(|t| {
            t.pending_approval
                .front()
                .cloned()
                .map(|(request_id, preview)| (t.session, request_id, preview))
        })
    }

    pub fn reset_tab(&mut self, session: SessionId) {
        self.begin_user_message(session);
        // 会话重置/换会话：清单跟着会话走，不能留给下一个会话。
        self.todos.remove(&session);
        self.goal.remove(&session);
        if let Some(tab) = self.tab_for_mut(session) {
            tab.persistent_id = None;
            tab.pane = Pane::new();
            tab.queued.clear();
            tab.questions.clear();
            tab.pending_approval.clear();
            tab.queue_paused = false;
            tab.interjected = false;
            tab.state = TabState::Idle;
            tab.activity = ActivityState::Thinking;
            tab.resetting = false;
        }
    }

    pub fn clear_approvals(&mut self, session: SessionId) {
        if let Some(tab) = self.tab_for_mut(session) {
            tab.pending_approval.clear();
        }
    }

    pub fn refresh_wait_state(&mut self, session: SessionId) {
        if let Some(tab) = self.tab_for_mut(session) {
            tab.state = if tab.pending_approval.is_empty() && tab.questions.is_empty() {
                TabState::Streaming
            } else {
                TabState::AwaitingApproval
            };
            tab.activity = ActivityState::Thinking;
        }
    }

    pub fn stop_subagents(&mut self, session: SessionId) {
        for child in self
            .subagents
            .iter_mut()
            .filter(|s| s.session == session && s.status == SubagentStatus::Running)
        {
            child.status = SubagentStatus::Failed;
            child.finished = Some(std::time::Instant::now());
            child.activity = "interrupted".into();
        }
    }

    pub fn begin_user_message(&mut self, session: SessionId) {
        // Finished children go with the next message; running ones (background
        // agents an earlier turn handed off) stay on the strip until they report.
        self.subagents
            .retain(|s| s.session != session || s.status == SubagentStatus::Running);
        // 已全部完成的清单随下一条消息收走：它已经不是"计划"，而是一条已经兑现的
        // 记录——记录留在消息区，输入框上方那几行让给下一个计划。
        //
        // 只收"全部完成"的：没做完的清单是还在用的计划，用户下一句话往往就是接着
        // 它说的。
        if self
            .todos
            .get(&session)
            .is_some_and(|items| crate::todo::all_done(items))
        {
            self.todos.remove(&session);
            self.goal.remove(&session);
        }
    }

    /// 全部标签页里最该有人管的那一处（批准优先于提问），连同它的说明。
    ///
    /// 说明是批准的工具摘要或第一道题的题干：状态只写一个 "blocked" 时，
    /// 用户还得回终端里找是哪一次调用。
    pub fn attention(&self) -> Option<(Attention, Option<&str>)> {
        let mut question = None;
        for tab in &self.tabs {
            if let Some((_, summary)) = tab.pending_approval.front() {
                return Some((Attention::Approval, Some(summary.as_str())));
            }
            if question.is_none()
                && let Some(dialog) = tab.questions.front()
            {
                question = Some((
                    Attention::Question,
                    dialog.prompt.questions.first().map(|q| q.question.as_str()),
                ));
            }
        }
        question
    }

    /// Whether any tab is currently streaming.
    pub fn any_streaming(&self) -> bool {
        self.tabs.iter().any(|t| t.state == TabState::Streaming)
    }

    /// Whether any tab needs a periodic repaint.
    ///
    /// A tab parked on an approval is **not** generating, but its activity bar
    /// shows a stopwatch — without it the seconds freeze while the session is
    /// the one thing the user most needs to act on.
    pub fn any_active(&self) -> bool {
        self.tabs
            .iter()
            .any(|t| matches!(t.state, TabState::Streaming | TabState::AwaitingApproval))
    }

    // ── Buffer budget ──

    fn touch_active(&mut self) {
        self.clock += 1;
        let c = self.clock;
        if let Some(t) = self.tabs.get_mut(self.active) {
            t.last_active = c;
        }
    }

    /// Freeze tabs that exceed the budget (least recently used first).
    ///
    /// The active tab is never frozen: that would make what the user is looking
    /// at vanish.
    fn enforce_buffer_budget(&mut self) {
        loop {
            let buffered = self.tabs.iter().filter(|t| t.buffered).count();
            if buffered <= MAX_BUFFERED_TABS {
                return;
            }
            // Find a freeze candidate: buffered, not active, and the buffer is
            // non-empty (freezing an empty one is pointless)
            let victim = self
                .tabs
                .iter()
                .enumerate()
                .filter(|(i, t)| *i != self.active && t.buffered && t.pane.visible_count() > 0)
                .min_by_key(|(_, t)| t.last_active)
                .map(|(i, _)| i);

            match victim {
                Some(i) => {
                    self.tabs[i].pane.clear_output();
                    self.tabs[i].buffered = false;
                }
                // Nothing freezeable (the rest are empty) — budget is already met
                None => return,
            }
        }
    }

    /// How many tabs currently keep a line buffer.
    pub fn buffered_tabs(&self) -> usize {
        self.tabs.iter().filter(|t| t.buffered).count()
    }

    /// Total line-buffer lines across all tabs, for observing memory.
    pub fn total_buffered_lines(&self) -> usize {
        self.tabs.iter().map(|t| t.pane.visible_count()).sum()
    }

    /// Mark a tab as re-fetched (call after switching back to a frozen tab and
    /// pulling history).
    pub fn mark_buffered(&mut self, index: usize) {
        if let Some(t) = self.tabs.get_mut(index) {
            t.buffered = true;
            self.clock += 1;
            let c = self.clock;
            t.last_active = c;
        }
        self.enforce_buffer_budget();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with(n: usize) -> App {
        let mut a = App::new();
        for i in 0..n {
            a.open_tab(i as SessionId + 1, format!("session {i}"));
        }
        a
    }

    #[test]
    fn starts_empty() {
        let a = App::new();
        assert!(a.is_empty());
        assert!(a.active_tab().is_none());
        assert!(a.is_connected());
    }

    #[test]
    fn opening_a_tab_activates_it() {
        let mut a = App::new();
        let idx = a.open_tab(7, "session");
        assert_eq!(idx, 0);
        assert_eq!(a.active_index(), 0);
        assert_eq!(a.active_tab().unwrap().session, 7);
        assert_eq!(a.active_tab().unwrap().title(), "session");
    }

    #[test]
    fn closing_the_active_tab_falls_back_to_a_neighbour() {
        let mut a = app_with(3);
        a.switch_to(2);
        a.close_tab(2);
        assert_eq!(a.len(), 2);
        assert_eq!(a.active_index(), 1, "should fall back to a neighbour tab");
    }

    #[test]
    fn closing_a_tab_before_the_active_one_shifts_the_index() {
        let mut a = app_with(3);
        a.switch_to(2);
        a.close_tab(0);
        assert_eq!(a.active_index(), 1, "index should shift left with the tab");
        assert_eq!(a.active_tab().unwrap().session, 3);
    }

    #[test]
    fn closing_the_last_tab_leaves_an_empty_app() {
        let mut a = app_with(1);
        a.close_tab(0);
        assert!(a.is_empty());
        assert!(
            a.active_tab().is_none(),
            "taking the active tab of an empty container must not panic"
        );
    }

    #[test]
    fn closing_an_out_of_range_tab_is_a_noop() {
        let mut a = app_with(2);
        assert!(!a.close_tab(99));
        assert_eq!(a.len(), 2);
    }

    #[test]
    fn tab_cycling_wraps_around() {
        let mut a = app_with(3);
        a.switch_to(0);
        a.prev_tab();
        assert_eq!(
            a.active_index(),
            2,
            "going back from the first should wrap to the last"
        );
        a.next_tab();
        assert_eq!(
            a.active_index(),
            0,
            "going forward from the last should wrap to the first"
        );
    }

    #[test]
    fn cycling_an_empty_app_does_not_panic() {
        let mut a = App::new();
        a.next_tab();
        a.prev_tab();
        assert!(a.is_empty());
    }

    #[test]
    fn indexes_tabs_by_session() {
        let a = app_with(3);
        assert_eq!(a.index_of(2), Some(1));
        assert_eq!(a.index_of(999), None);
    }

    #[test]
    fn routes_events_to_the_right_pane_by_session() {
        // Modu events carry a session id, panes are stored per tab —
        // this mapping is the core of event routing
        let mut a = app_with(3);
        a.pane_for(2).unwrap().push_text("for the second session");
        a.pane_for(3).unwrap().push_text("for the third session");

        assert_eq!(a.tabs()[1].pane().current_line(), "for the second session");
        assert_eq!(a.tabs()[2].pane().current_line(), "for the third session");
        assert_eq!(a.tabs()[0].pane().current_line(), "");
    }

    #[test]
    fn routing_to_an_unknown_session_is_none_not_panic() {
        let mut a = app_with(1);
        assert!(a.pane_for(999).is_none());
    }

    #[test]
    fn tracks_per_tab_state() {
        let mut a = app_with(2);
        a.set_state(1, TabState::Streaming);
        assert_eq!(a.state_of(1), Some(TabState::Streaming));
        assert_eq!(a.state_of(2), Some(TabState::Idle));
        assert!(a.any_streaming());

        a.set_state(1, TabState::Idle);
        assert!(!a.any_streaming());
    }

    #[test]
    fn tab_state_icons_are_distinct() {
        let icons = [
            TabState::Idle.icon(),
            TabState::Streaming.icon(),
            TabState::Error.icon(),
        ];
        let unique: std::collections::HashSet<_> = icons.iter().collect();
        assert_eq!(
            unique.len(),
            3,
            "status icons must be distinct or the tab bar cannot be read"
        );
    }

    #[test]
    fn buffer_budget_is_enforced_across_many_tabs() {
        // Core memory guarantee: when tab count far exceeds the budget, the
        // number of buffered tabs is still capped
        let mut a = App::new();
        for i in 0..50 {
            let idx = a.open_tab(i as SessionId + 1, format!("t{i}"));
            a.tabs[idx].pane.push_line("content".repeat(10));
        }
        assert_eq!(a.len(), 50);
        assert!(
            a.buffered_tabs() <= MAX_BUFFERED_TABS,
            "buffered tab count {} exceeds cap {MAX_BUFFERED_TABS}",
            a.buffered_tabs()
        );
    }

    #[test]
    fn frozen_tabs_keep_their_input_draft() {
        // Freezing only clears the line buffer — half-typed input must not be lost
        let mut a = App::new();
        let first = a.open_tab(1, "first");
        a.tabs[first].pane.insert_str("uncommitted draft");
        a.tabs[first].pane.push_line("old content");

        // Open enough tabs to push it out of the budget
        for i in 1..MAX_BUFFERED_TABS + 5 {
            let idx = a.open_tab(i as SessionId + 1, format!("t{i}"));
            a.tabs[idx].pane.push_line("fill");
        }

        assert!(
            !a.tabs[first].is_buffered(),
            "the least-recently used tab should be frozen"
        );
        assert_eq!(a.tabs[first].pane().input(), "uncommitted draft");
        assert_eq!(
            a.tabs[first].pane().visible_count(),
            0,
            "line buffer should be cleared"
        );
    }

    #[test]
    fn the_active_tab_is_never_frozen() {
        // What the user is looking at must not vanish
        let mut a = App::new();
        let first = a.open_tab(1, "first");
        a.tabs[first].pane.push_line("looking at this");
        a.switch_to(first);

        for i in 1..MAX_BUFFERED_TABS + 5 {
            let idx = a.open_tab(i as SessionId + 1, format!("t{i}"));
            a.tabs[idx].pane.push_line("fill");
            a.switch_to(idx);
        }
        // Switch back to the first (it becomes active), then open more tabs
        a.switch_to(first);
        for i in 0..MAX_BUFFERED_TABS + 5 {
            let idx = a.open_tab((100 + i) as SessionId, format!("x{i}"));
            a.tabs[idx].pane.push_line("fill");
        }

        assert!(a.tabs[first].is_buffered() || a.active_index() != first);
        // The active tab always has a buffer
        assert!(a.tabs[a.active_index()].is_buffered());
    }

    #[test]
    fn frozen_tabs_can_be_marked_buffered_again() {
        let mut a = App::new();
        let first = a.open_tab(1, "first");
        a.tabs[first].pane.push_line("old content");
        for i in 1..MAX_BUFFERED_TABS + 3 {
            let idx = a.open_tab(i as SessionId + 1, format!("t{i}"));
            a.tabs[idx].pane.push_line("fill");
        }
        assert!(!a.tabs[first].is_buffered());

        a.mark_buffered(first);
        assert!(a.tabs[first].is_buffered());
    }

    #[test]
    fn total_buffered_lines_stays_bounded() {
        // Direct expression of the TUI memory upper bound
        let mut a = App::new();
        for i in 0..30 {
            let idx = a.open_tab(i as SessionId + 1, format!("t{i}"));
            for j in 0..crate::pane::MAX_PANE_LINES + 100 {
                a.tabs[idx].pane.push_line(format!("line {j}"));
            }
        }
        let bound = MAX_BUFFERED_TABS * crate::pane::MAX_PANE_LINES;
        assert!(
            a.total_buffered_lines() <= bound + crate::pane::MAX_PANE_LINES,
            "total buffered lines {} exceeds upper bound {bound}",
            a.total_buffered_lines()
        );
    }

    #[test]
    fn a_finished_list_is_cleared_by_the_next_message_and_an_unfinished_one_is_not() {
        // 全部完成 → 下一条消息发出时条带收走；没做完 → 留着（那是还在用的计划）。
        let plan = |done: bool| {
            let status = if done { "[x]" } else { "[▶]" };
            format!("Todo list (1/2 done)\n  1. [x] 读代码\n  2. {status} 改渲染\n")
        };

        let mut a = App::new();
        a.open_tab(1, "session 1");
        // Completion comes from the authoritative PlanState after the backend review, not
        // from parsing an arbitrary streamed sentence.
        a.set_plan(
            1,
            vec![
                ("甲".into(), TodoStatus::Completed),
                ("乙".into(), TodoStatus::Completed),
            ],
        );
        assert_eq!(a.todos(1).map(Vec::len), Some(2));
        a.begin_user_message(1);
        assert_eq!(a.todos(1), None, "全部完成的清单不该再占着条带");

        let mut b = App::new();
        b.open_tab(1, "session 1");
        b.ingest_delta(1, &plan(false));
        b.begin_user_message(1);
        assert_eq!(b.todos(1).map(Vec::len), Some(2), "没做完的清单要留着");
    }

    #[test]
    fn a_finished_list_stays_until_a_message_is_actually_sent() {
        // 收走的时机是"发消息"，不是"标记完成"——完成那一刻用户还在看它。
        let mut a = App::new();
        a.open_tab(1, "session 1");
        a.set_plan(1, vec![("唯一一步".into(), TodoStatus::Completed)]);
        assert_eq!(a.todos(1).map(Vec::len), Some(1));
        assert!(!a.has_running_todo());
    }

    #[test]
    fn streaming_tabs_are_kept_alive_in_the_budget() {
        // A session running in the background must not be frozen — otherwise
        // switching back would not show its output
        let mut a = App::new();
        let busy = a.open_tab(1, "busy");
        a.set_state(1, TabState::Streaming);
        for i in 1..MAX_BUFFERED_TABS + 5 {
            let idx = a.open_tab(i as SessionId + 1, format!("t{i}"));
            a.tabs[idx].pane.push_line("fill");
        }
        assert!(
            a.tabs[busy].is_buffered(),
            "a streaming tab must not be frozen"
        );
    }

    #[test]
    fn connection_state_is_tracked() {
        let mut a = App::new();
        assert!(a.is_connected());
        a.set_connected(false);
        assert!(!a.is_connected());
    }

    #[test]
    fn a_plan_block_split_across_deltas_still_lands() {
        // 一次工具结果可能被切成几个 delta 送到。只看当前这一片会解析失败，于是
        // "保持上一版清单"——条带就永远停在旧版本上（用户报的"列表不刷新"）。
        let mut a = App::new();
        a.open_tab(1, "s");
        a.ingest_delta(1, "Todo list (0/2 done)\n  1. [▶] 第");
        assert!(a.todos(1).is_none(), "半块不该被当成清单");
        a.ingest_delta(1, "1轮\n  2. [ ] 第2轮\n");
        let items = a.todos(1).expect("拼起来之后必须认得出来");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].step, "第1轮");
        assert_eq!(items[0].status, TodoStatus::InProgress);
    }

    #[test]
    fn a_later_unfinished_plan_block_wins_over_an_earlier_one() {
        // 尾巴里同时留着新旧两块时，要取**最新**那一块（解析器按"新表头开始新块"处理）。
        // 完成块例外：它必须等后端 PlanState，避免文本中偶然出现清单就宣布成功。
        let mut a = App::new();
        a.open_tab(1, "s");
        a.ingest_delta(
            1,
            "Todo list (0/2 done)\n  1. [▶] 旧的\n  2. [ ] 旧的第二步\n",
        );
        a.ingest_delta(1, "Todo list (0/1 done)\n  1. [▶] 新的\n");
        let items = a.todos(1).expect("plan");
        assert_eq!(items.len(), 1, "取最后一块，不是把两块拼起来：{items:?}");
        assert_eq!(items[0].step, "新的");
        assert_eq!(items[0].status, TodoStatus::InProgress);

        a.ingest_delta(1, "Todo list (1/1 done)\n  1. [x] 已完成但未复核\n");
        assert_eq!(
            a.todos(1).unwrap()[0].step,
            "新的",
            "未复核的完成文本不能覆盖当前计划"
        );
        a.set_plan(1, vec![("已完成但未复核".into(), TodoStatus::Completed)]);
        assert!(crate::todo::all_done(a.todos(1).unwrap()));
    }

    #[test]
    fn ingest_delta_tracks_a_running_subagent_and_strips_the_wire() {
        let mut a = App::new();
        a.open_tab(1, "s");
        let wire = "[subagent #9 started | 核对缓存前缀]\n\u{1e}SA9\u{1f}hello from child";
        let display = a.ingest_delta(1, wire);
        assert!(display.contains("[subagent #9 started | 核对缓存前缀]"));
        assert!(!display.contains('\u{1e}'));
        assert_eq!(a.subagents().len(), 1);
        assert_eq!(a.subagents()[0].id, 9);
        // 屏幕上显示的是**树上的位置**，不是全局编号：主会话派的第一个就是 `#1`
        assert_eq!(a.subagent_tree()[0].name(), "agent #1");
        assert_eq!(a.subagents()[0].topic, "核对缓存前缀");
        assert!(a.subagents()[0].transcript.contains("hello from child"));
        a.ingest_delta(1, "[subagent #9 finished | 12 tokens this turn]\n");
        assert_eq!(
            a.subagents()[0].status,
            crate::subagent::SubagentStatus::Done
        );
        assert_eq!(a.subagents()[0].tokens, 12);
        // finished 行不带主题，不能把它抹掉
        assert_eq!(a.subagents()[0].topic, "核对缓存前缀");
    }

    #[test]
    fn a_started_line_without_a_topic_leaves_the_agent_named_but_bare() {
        let mut a = App::new();
        a.open_tab(1, "s");
        a.ingest_delta(1, "[subagent #4 started]\n");
        assert_eq!(a.subagent_tree()[0].headline(), "agent #1");
    }

    #[test]
    fn reused_subagent_clock_tracks_the_new_run_after_completion_or_failure() {
        use std::time::{Duration, Instant};
        for outcome in ["finished", "failed"] {
            let mut a = App::new();
            a.open_tab(1, "s");
            a.ingest_delta(1, "[subagent #9 started d2 p4 | 原任务]\n");
            a.ingest_delta(1, "\u{1e}SA9\u{1f}previous evidence\n");
            a.ingest_delta(
                1,
                &format!("[subagent #9 {outcome} | 12 tokens this turn]\n"),
            );
            let now = Instant::now();
            let child = a.subagent_mut(9).unwrap();
            child.started = now - Duration::from_secs(10_000);
            child.finished = Some(now - Duration::from_secs(1_000));
            assert_eq!(child.elapsed_label(), "2h");

            let before = Instant::now();
            a.ingest_delta(1, "[subagent #9 started d2 p4 | 续算任务]\n");
            let child = a.subagent_mut(9).unwrap();
            assert_eq!(child.status, crate::subagent::SubagentStatus::Running);
            assert!(child.finished.is_none(), "新运行不能被旧结束时间冻结");
            assert!(child.started >= before, "计时从本轮开始");
            assert_eq!(child.topic, "续算任务");
            assert_eq!(child.parent, Some(4));
            assert_eq!(child.depth, 2);
            assert!(child.transcript.contains("previous evidence"));
            child.started = Instant::now() - Duration::from_secs(90);
            assert_eq!(child.elapsed_label(), "1m", "运行时继续计时");
            assert_eq!(a.subagents().len(), 1, "复用不生成重复行");
        }
    }

    #[test]
    fn restarted_interrupted_subagent_clock_and_running_marker_replay() {
        use std::time::{Duration, Instant};
        let mut a = App::new();
        a.open_tab(1, "s");
        a.ingest_delta(1, "[subagent #4 started | 原任务]\n");
        a.stop_subagents(1);
        a.subagent_mut(4).unwrap().started = Instant::now() - Duration::from_secs(8_000);
        let before = Instant::now();
        a.ingest_delta(1, "[subagent #4 started | 续算任务]\n");
        let child = a.subagent_mut(4).unwrap();
        assert!(child.finished.is_none());
        assert!(child.started >= before);
        child.started = Instant::now() - Duration::from_secs(90);
        let started = child.started;
        a.ingest_delta(1, "[subagent #4 started]\n");
        let child = a.subagent_mut(4).unwrap();
        assert_eq!(child.started, started, "运行中的重复标记不能重置计时");
        assert_eq!(child.topic, "续算任务");
        assert!(child.finished.is_none());
    }

    #[test]
    fn orphan_subagent_usage_event_never_creates_phantom_running_entry() {
        let mut a = App::new();
        a.open_tab(1, "t");
        a.apply_subagent(
            1,
            modu_protocol::SubagentUpdate::Usage {
                id: 1,
                tokens: 368_000,
            },
        );
        a.ingest_delta(1, "[subagent #2 usage | 12000 tokens]\n");
        assert!(
            a.subagents().is_empty(),
            "Usage ticks for unknown subagent ids must not conjure ghost running entries"
        );
    }
}
