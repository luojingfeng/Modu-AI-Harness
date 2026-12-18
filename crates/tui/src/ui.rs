//! TUI chrome: welcome, scrollback, composer, shortcuts, command palette,
//! slash menu, pickers, tasks pane, framed subagent.

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph};

use crate::app::{App, TabState};
use crate::composer;
use crate::pool_setup::PoolSetupForm;
use crate::settings::{TranscriptMode, ViewPrefs};
use crate::setup::SetupForm;
use crate::subagent::SubagentStatus;
use crate::theme::Theme;
use crate::transcript::{self, LineKind, Row, ScrollAnchor, ToolStatus, strip_user_marker};
use modu_protocol::{ActivityState, Effort, ModelGroupView, ModelRowView};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Prompt,
    Scrollback,
    Tasks,
}

/// One row of a picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickItem {
    /// Left column: what the row is.
    pub label: String,
    /// Right column: a keybinding, a description, or what the backend will
    /// actually do. Empty draws nothing.
    pub hint: String,
    /// What committing this row means. Interpreted by [`PickAction`].
    pub id: String,
}

/// What committing a picker row does.
///
/// The four lists differ in what a row *means*, not in how it is driven, so
/// movement, filtering and committing are one implementation and only the
/// commit is a match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickAction {
    /// `id` is a [`PALETTE`] id.
    RunPalette,
    /// `id` is a slash command: put it in the composer and submit it.
    RunSlash,
    /// `id` is a **profile name**: the backend switches the live endpoint to it.
    SetModel,
    /// 取消优先的删除确认；会话在开确认时固定。
    DeleteModel(modu_protocol::SessionId),
    /// `/pool`: manage subscription failover pools.
    ManagePool,
    /// Confirmation picker for deleting a subscription pool.
    DeletePool(modu_protocol::SessionId),
    /// `id` is an [`Effort`] name.
    SetEffort,
    /// `id` is a subagent-quota setting name (`concurrency` / `depth`).
    SetSwarm,
    /// `id` is a number: the new per-level concurrency cap (单层最大数).
    SetSwarmConcurrency,
    SetSwarmRoot,
    /// `id` is a number: the new process-wide sub-agent total (整体最大数).
    SetSwarmTotal,
    /// `id` is a number: the new nesting depth.
    SetSwarmDepth,
    EditQueued,
    ResumeSession,
    /// `id` is a file path: restore it to how it looked before the agent touched it.
    UndoFile,
    /// `/mcp`: `id` is a server name; Enter opens its actions.
    McpList,
    /// One server's actions: `id` is `toggle:<name>`, `reconnect:<name>`, …
    McpAction,
    /// A read-only list of a server's tools or prompts; Enter goes back.
    McpItems,
    /// `/theme`: select built-in colour palette with live screen preview.
    SetTheme,
}

/// A list the user chooses from.
///
/// One type for the command palette, the slash menu, the model picker and
/// effort. They used to be three near-identical copies of "move, highlight,
/// Enter" — and they had drifted: the palette carried its own duplicate of the
/// filter predicate, and none of them clamped `sel`, so `Down` past the end
/// left no row highlighted and Enter did something different in each
/// (palette: silently nothing; slash: **sent the raw text to the model**).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picker {
    pub title: String,
    pub items: Vec<PickItem>,
    /// Highlighted row. Always a valid index into the *filtered* list.
    pub sel: usize,
    /// Narrowing text. Empty shows everything.
    pub query: String,
}

impl Picker {
    pub fn new(title: impl Into<String>, items: Vec<PickItem>, query: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            items,
            sel: 0,
            query: query.into(),
        }
    }

    /// Rows matching the query, with their indices in the unfiltered list.
    pub fn visible(&self) -> Vec<usize> {
        (0..self.items.len())
            .filter(|i| pick_matches(&self.items[*i], &self.query))
            .collect()
    }

    /// Move the highlight, clamped.
    ///
    /// Clamped rather than wrapping: a list that jumps from the last row to the
    /// first on one more keypress makes the end of the list unfindable.
    pub fn move_by(&mut self, delta: isize) {
        let n = self.visible().len();
        if n == 0 {
            self.sel = 0;
            return;
        }
        self.sel = (self.sel as isize + delta).clamp(0, n as isize - 1) as usize;
    }

    /// Re-clamp after the query changed, which can shrink the list under the
    /// highlight without any key handler running.
    pub fn reclamp(&mut self) {
        self.move_by(0);
    }

    /// The highlighted row's id, or `None` when nothing matches.
    pub fn selected(&self) -> Option<&str> {
        let vis = self.visible();
        vis.get(self.sel).map(|i| self.items[*i].id.as_str())
    }
}

/// The command a slash-menu input is completing.
///
/// The **first token only**: `/effort off` completes on `/effort`, and matching
/// the arguments too empties the list, leaving the menu looking broken on a
/// command the user typed correctly.
///
/// Derived from the composer every time it is needed rather than cached in the
/// picker: the composer is what the user actually edits, and a paste or a
/// programmatic insert does not pass through the picker's key handler, so a
/// stored copy goes stale and silently filters against text that is no longer
/// there.
pub fn slash_query(input: &str) -> String {
    input.split_whitespace().next().unwrap_or("").to_string()
}

/// Whether a row matches a picker's query.
///
/// **One** predicate. The palette had a second copy of this inside its draw
/// function, which is how the highlighted row and the row Enter picked stop
/// agreeing.
pub fn pick_matches(item: &PickItem, query: &str) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    // A leading `/` is how the slash menu is *opened*, not part of the name.
    let q = q.trim_start_matches('/').to_string();
    let label = item.label.to_ascii_lowercase();
    let mut chars = label.chars();
    let fuzzy = q.chars().all(|c| chars.by_ref().any(|next| next == c));
    label.contains(&q) || item.hint.to_ascii_lowercase().contains(&q) || fuzzy
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    None,
    Pick {
        picker: Picker,
        action: PickAction,
    },
    Number {
        title: String,
        value: String,
        action: PickAction,
        replace: bool,
        error: Option<String>,
    },
    Help,
    /// 模型设置表单（`/model setup`）。七格、可编辑，回车提交给后端。
    Setup(Box<SetupForm>),
    /// 订阅池设置表单（`/pool setup`）。
    PoolSetup(Box<PoolSetupForm>),
}

/// 状态行上那一行的写法：`"name  model"`。
///
/// 模型清单本身不再有本地类型了：它就是协议里的 [`ModelRowView`]，由**后端**给
/// （凭据在后端，`modu-tui` 连的还可能是另一台机器）。这里只负责怎么显示。
pub fn model_label(row: &ModelRowView) -> String {
    format!("{}  {}", row.name, row.model)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkHit {
    pub start: u16,
    pub end: u16,
    pub row: u16,
    pub target: String,
}

pub struct Chrome {
    pub focus: Focus,
    pub overlay: Overlay,
    pub tasks_open: bool,
    pub todos_collapsed: bool,
    pub agents_collapsed: bool,
    // 由实际绘制结果记录点击范围，避免鼠标命中与动态布局漂移。
    pub todo_area: Rect,
    pub agent_area: Rect,
    /// Only links actually drawn in the current transcript viewport.
    pub link_hits: Vec<LinkHit>,
    pub viewing: Option<u64>,
    /// Which subagent the tasks pane has highlighted.
    ///
    /// `Option`, not a `usize` sentinel: this used to be `usize::MAX` and was
    /// *also* read as an absolute transcript row, so it never matched a row and
    /// `min(len - 1)` always resolved to the last child — Enter opened the wrong
    /// subagent every time. A row cursor is a separate concern and, done
    /// properly, needs a content anchor that the display-row scroll model
    /// provides; nothing rendered it anyway, so it is removed rather than
    /// half-built.
    pub subagent_sel: Option<usize>,
    pub vim: bool,
    pub startup_yolo: bool,
    pub escape_armed: Option<std::time::Instant>,
    pub toast: Option<(String, std::time::Instant)>,
    pub model_label: String,
    pub cwd: String,
    /// 后端手上的档 + 预设（`Op::ListModels` 的回答）。
    ///
    /// 由后端给，不读本机文件：`modu-tui` 连的是**另一台机器上的** server 时，本机那份
    /// `models.json` 根本不是它在用的。
    pub models: Vec<ModelRowView>,
    /// 后端已保存的订阅组合（`Op::ListModelGroups` 的回答）。
    pub groups: Vec<ModelGroupView>,
    pub history_session: Option<u64>,
    pub effort: Effort,
    pub raw_markdown: bool,
    /// How much of each turn the transcript shows.
    pub transcript: TranscriptMode,
    /// How transcript items are drawn (`ui.json` → `transcript`).
    pub view: ViewPrefs,
    /// MCP prompts for the slash menu: `(/mcp__server__prompt, description)`.
    pub mcp_prompts: Vec<(String, String)>,
    // 启动时显式绑定读写路径；纯内存 Chrome（包括测试）不触碰用户配置。
    pub(crate) settings_path: Option<std::path::PathBuf>,
    /// Model id sent with `Op::ResetSession` when a session is reset. Empty means
    /// the server default.
    ///
    /// 它必须跟着 `Event::ModelInUse` 走：后端在 model 与当前不同时会拿**现在**的端点套
    /// 这个 model，停在旧值就等于下一次 `/new` 把新端点配上旧模型 id。
    pub next_model: String,
    /// Scroll offset, in display rows, of the framed subagent transcript.
    ///
    /// Its own offset rather than the pane's: the pane behind the frame is not
    /// what the keys are pointed at.
    pub viewing_scroll: usize,
    /// Set while a **user-requested** new session is in flight.
    ///
    /// Distinguishes "the user asked for a tab and nothing happened" from the
    /// duplicate `SessionCreated` that follows every `Subscribe` — the
    /// in-process backend answers both with the same event, so the event alone
    /// cannot tell them apart and the second one would toast on every startup.
    pub expecting_session: bool,
    /// Transcript height in display rows, written by the renderer each frame.
    ///
    /// Page keys need it, and only the frame knows it — recomputing the layout
    /// arithmetic in the key handler is what put scrolling and drawing on
    /// different units in the first place.
    pub page_rows: usize,
    /// What the backend will do with **each** rung, in `Effort::ALL` order.
    ///
    /// `None` until the server answers `Op::SetEffort` — and it stays `None`
    /// against a server too old to send that event. The picker then shows no
    /// annotation rather than guessing; see `modu_core::EffortMapping`.
    pub effort_ladder: Option<Vec<Effort>>,
    /// 自动压缩上限（`/autocompact 500K`）**后端回答的那一档**。
    ///
    /// `None` = 这个会话还没被问过（或对面太旧、没有这条 op）。不用默认值猜：
    /// 后端可能靠 `MODU_COMPACT_SOFT_TOKENS` 启了自动压缩，前端说"已关"就是假的。
    pub auto_compact: Option<modu_protocol::AutoCompactLimit>,
    /// 用户选的子代理配额（存进 `ui.json`，开新会话时发给后端）。
    ///
    /// 和 `effort` 一样是"客户端偏好"：真正生效的数以后端的 `SwarmLimits` 事件为准，
    /// 这两个只是下次开会话时要报上去的值。
    pub swarm_concurrency: Option<u32>,
    pub swarm_total: Option<u32>,
    pub swarm_depth: Option<u32>,
    pub swarm_root_limit: Option<u32>,
    /// Active built-in theme name (`night`, `tokyo-night`, `catppuccin`, `nord`, `daylight`).
    pub theme: String,
    /// Restart after the active turn has completed, so the latest rendered
    /// transcript can be recovered from the persistent session log.
    pub reboot_pending: Option<String>,
}

impl Chrome {
    pub fn new(cwd: String, model: String) -> Self {
        Self {
            focus: Focus::Prompt,
            overlay: Overlay::None,
            tasks_open: false,
            todos_collapsed: false,
            agents_collapsed: false,
            todo_area: Rect::default(),
            agent_area: Rect::default(),
            link_hits: Vec::new(),
            viewing: None,
            subagent_sel: None,
            vim: false,
            startup_yolo: false,
            escape_armed: None,
            toast: None,
            model_label: if model.is_empty() {
                "not configured".into()
            } else {
                model
            },
            cwd,
            models: Vec::new(),
            groups: Vec::new(),
            history_session: None,
            effort: Effort::default(),
            raw_markdown: false,
            transcript: TranscriptMode::default(),
            view: ViewPrefs::default(),
            mcp_prompts: Vec::new(),
            settings_path: None,
            next_model: String::new(),
            viewing_scroll: 0,
            expecting_session: false,
            page_rows: 1,
            effort_ladder: None,
            auto_compact: None,
            swarm_concurrency: None,
            swarm_total: None,
            swarm_depth: None,
            swarm_root_limit: None,
            theme: "night".to_string(),
            reboot_pending: None,
        }
    }

    pub fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), std::time::Instant::now()));
    }

    pub fn link_at(&self, column: u16, row: u16) -> Option<&str> {
        self.link_hits
            .iter()
            .find(|hit| hit.row == row && column >= hit.start && column < hit.end)
            .map(|hit| hit.target.as_str())
    }
}

pub const SLASH: &[(&str, &str)] = &[
    ("/new", "start a fresh conversation"),
    ("/clear", "clear display; keep conversation context"),
    ("/model", "open the model picker"),
    (
        "/model setup",
        "add or edit a profile — API key or Codex login",
    ),
    (
        "/pool",
        "subscription failover pools — auto-switch API & model combos on limit",
    ),
    (
        "/pool setup",
        "create or edit a subscription API & model failover pool",
    ),
    ("/session", "choose a saved conversation"),
    ("/resume", "alias for /session"),
    ("/compact", "automatic; see /session-info"),
    (
        "/autocompact",
        "auto-compact once the context passes a token count — `/autocompact 500K`",
    ),
    ("/ultracode", "orchestration — REPL only"),
    ("/session-info", "context usage and timing"),
    ("/cache", "reported cache hits, misses and totals"),
    (
        "/transcript",
        "default view: replies kept, tool calls folded",
    ),
    (
        "/verbose",
        "every tool call with its result (ctrl+o toggles)",
    ),
    (
        "/collapse",
        "minimal view: prompts, final replies and a caption",
    ),
    ("/yolo", "toggle all permission approvals"),
    ("/queue", "edit or cancel queued messages"),
    (
        "/todo",
        "toggle todo strip or show status (/todo clear | prune)",
    ),
    ("/todo clear", "clear the current todo list (memory & disk)"),
    ("/todo prune", "remove completed items from the todo list"),
    ("/always-approve", "alias for /yolo"),
    ("/vim-mode", "toggle vim scrollback keys"),
    ("/theme", "choose color theme (live preview)"),
    ("/help", "keyboard shortcuts"),
    ("/effort", "reasoning intensity (or shift+tab)"),
    (
        "/undo",
        "restore a file the agent changed — pick from the list",
    ),
    ("/skills", "skills this session discovered"),
    ("/agents", "sub-agent types — built-in and definition files"),
    ("/mcp", "MCP servers — status, enable / disable, log in"),
    (
        "/subagent",
        "subagents — per-level cap, total cap, nesting depth",
    ),
    (
        "/goal",
        "run until the goal is met — execute, then independent review",
    ),
    (
        "/goal resume",
        "carry on an unfinished goal from where it stopped",
    ),
    (
        "/goal restart",
        "start a goal from scratch, dropping its saved progress",
    ),
    ("/goal discard", "drop the unfinished goal's saved progress"),
    (
        "/research",
        "research loop: sources required, runs to completion",
    ),
    ("/dashboard", "session roster (tabs)"),
    (
        "/reboot",
        "restart the latest agent binary; resume newest session",
    ),
    ("/quit", "quit the TUI"),
];

/// Menu commands this TUI does **not** implement, and the reason to print.
///
/// Every name in [`SLASH`] is either handled by `submit` or listed here. The
/// failure this prevents was live and silent: an unhandled name fell through to
/// `Op::SendMessage`, so `/compact` went to the model as a chat message and came
/// back as a confident paragraph *about* compaction. Nothing errored, so
/// reading the reply was the only way to notice it had not run.
///
/// These are not stubs waiting to be filled in — each needs state this side of
/// the wire does not have (the REPL's orchestrate flag, the in-process cache
/// ledger) or a protocol op that does not exist.
///
/// `/model setup` used to sit on this list, and that was the wrong answer. It
/// printed "run `/model setup` in the REPL" — the same command, one入口 over,
/// and adding a key meant quitting the TUI first. The credentials *are* on the
/// backend side, but that never meant "impossible": three new ops (list / save
/// / use) let the TUI ask the backend to write the file. It has a branch now.
///
/// `run.rs::no_menu_command_is_sent_to_the_model_as_chat` fails if someone adds
/// a [`SLASH`] entry and gives it neither a branch nor an entry here.
pub const NOT_IN_TUI: &[(&str, &str)] = &[
    (
        "/compact",
        "compaction runs automatically when the context fills — `/session-info` shows the level",
    ),
    (
        "/ultracode",
        "orchestration is a REPL setting and is not carried on the session protocol",
    ),
];

/// `/autocompact` 的一行摘要：`off` / `auto` / `500K tokens`。
///
/// 给 `/autocompact`（不带参数）和 `/session-info` 共用，两处不能对同一档说出两种话。
pub fn auto_compact_label(limit: Option<modu_protocol::AutoCompactLimit>) -> String {
    use modu_protocol::AutoCompactLimit;
    match limit {
        None => "backend default".to_string(),
        Some(AutoCompactLimit::Off) => "off — only when the window fills".to_string(),
        Some(AutoCompactLimit::Auto) => {
            "auto — a quarter of the window, kept between 128k and 256k".to_string()
        }
        Some(AutoCompactLimit::Tokens(n)) => {
            format!("{} tokens", crate::pane::format_tokens(n))
        }
    }
}

/// Why the TUI cannot run `cmd`, or `None` when it can.
///
/// 先整条比，再按**第一个词**比：`/ultracode` 不能跑，`/ultracode on` 同样不能跑——
/// 后者原先落到"未知命令"兜底，于是同一个开关，不带参数给出解释、带参数说"这命令不
/// 存在"，自相矛盾。按词比也顺手覆盖了 `/compact`、`/model setup` 的各种写法。
///
/// 只会命中表里那三个：其余命令的首词要么不在表里（`/effort`、`/goal`），要么本来就
/// 有分支抢在兜底之前。
pub fn not_in_tui(cmd: &str) -> Option<&'static str> {
    let head = cmd.split(' ').next().unwrap_or(cmd);
    NOT_IN_TUI
        .iter()
        .find(|(c, _)| *c == cmd || *c == head)
        .map(|(_, why)| *why)
}

pub const PALETTE: &[(&str, &str, &str)] = &[
    ("Command palette", "Ctrl+P", "palette"),
    ("Model picker", "Ctrl+B / Ctrl+M", "model"),
    ("Tasks pane (subagents)", "Ctrl+G", "tasks"),
    ("Reset session", "Ctrl+N twice", "new"),
    ("Send all queued together", "Ctrl+Enter", "send-queued"),
    ("Interject draft", "Shift+Enter", "interject"),
    ("Shortcuts", "Ctrl+X", "help"),
    ("Always-approve", "/yolo", "yolo"),
    (
        "Expand / collapse tool output",
        "Ctrl+O",
        "toggle-transcript",
    ),
    ("Focus prompt", "Tab", "prompt"),
    ("Quit", "Ctrl+Q", "quit"),
];

/// 圆角边框。输入框与两条面板（todo / 子代理）共用同一套框，
/// 所以这里是 `pub(crate)` 而不是 ui 私有。
pub(crate) fn rounded() -> ratatui::symbols::border::Set {
    border::ROUNDED
}

/// Passive information strips share one quiet frame. The prompt and dialogs
/// keep their rounded focus frame; TODO and subagents are supporting context,
/// so a straight neutral border gives the transcript the visual priority.
pub(crate) fn compact_panel_block(title: Span<'static>, th: Theme) -> Block<'static> {
    Block::default()
        .borders(Borders::LEFT | Borders::TOP | Borders::BOTTOM | Borders::RIGHT)
        .border_set(border::PLAIN)
        .border_style(Style::default().fg(th.border).bg(th.bg))
        .title(title)
        .style(th.text())
}

/// Inner content for a compact panel: one column for the coloured rail, one
/// breathing-space column, and the panel's right border.
pub(crate) fn compact_panel_inner(area: Rect) -> Rect {
    Rect {
        x: area.x.saturating_add(2),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(3),
        height: area.height.saturating_sub(2),
    }
}

/// Draw the shared accent rail used by TODO and subagent strips.
pub(crate) fn draw_compact_panel_rail(frame: &mut ratatui::Frame, area: Rect, color: Color) {
    let height = area.height.saturating_sub(2);
    if area.width == 0 || height == 0 {
        return;
    }
    let rail = Rect::new(area.x, area.y + 1, 1, height);
    let lines = (0..height)
        .map(|_| {
            Line::from(Span::styled(
                "┃",
                Style::default().fg(color).bg(Theme::NIGHT.bg),
            ))
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), rail);
}

/// Draw a frame.
///
/// Takes `&mut` because the renderer is also the only place that knows the
/// transcript's height: it writes back the **clamped** scroll offset and the
/// page size. Splitting that into a separate pass would mean recomputing the
/// layout arithmetic somewhere else, which is how scrolling and drawing ended
/// up measuring different things.
pub fn draw(f: &mut ratatui::Frame, app: &mut App, chrome: &mut Chrome) {
    chrome.link_hits.clear();
    // Live theme preview while browsing `/theme` picker; otherwise use active theme.
    let active_theme_name = match &chrome.overlay {
        Overlay::Pick {
            picker,
            action: PickAction::SetTheme,
        } => picker.selected().unwrap_or(chrome.theme.as_str()),
        _ => chrome.theme.as_str(),
    };
    let th = Theme::by_name(active_theme_name);
    f.render_widget(
        Block::default().style(Style::default().bg(th.bg).fg(th.text)),
        f.area(),
    );

    // 输入框下面原来还有一行快捷键提示，现在没有了：状态行就是最下面那一行。
    // 需要按键的那几个界面（选择器、审批框、提问框）各自在自己的框里写了键位，
    // 这一行只是在空闲时反复念同一套键，念久了就成了背景噪音。欢迎页与 `/help`
    // 仍然列着它们。
    let status_h = 1u16;
    // 三处留白：
    //
    // 1. 信息块（标识 + 名称/模型/目录）之后：由每个消息块自己那行空行保证，
    //    见 `layout_block_with_links` 末尾的 spacer；
    // 2. `✻ Working…` 那行状态自己占一条带：上、下各留一行，和正文、框线都不相接；
    //    空闲时这行不画，留下来的就是正文与框线之间的那条空行；
    // 3. 输入框下沿与底部状态行之间留一行，`⏵⏵ yolo on` 这类运行时事实不和框线相接。
    //
    // 空白各只花一行，换来的是"框线不亲吻文字"。屏幕矮到放不下时由下面的
    // `.min(...)` 与 `Min(1)` 让正文先让位，不会把输入框挤出去。
    let (above_gap, below_gap) = (CHROME_GAP, CHROME_GAP);
    let activity_h = activity_height(app);
    // 状态行只在跑回合时存在，它那半条留白也就只在这时占格。
    let activity_gap = if activity_h > 0 { CHROME_GAP } else { 0 };
    // 排队条占**输入框下面**那一格：它是用户刚敲进去、还没发出去的话，所以紧贴输入框，
    // 和状态行之间隔着一行空白。行数先定下来，输入框能长多高才不会被它顶出屏幕。
    let queue_h = crate::queue::height(app, crate::queue::MAX_ROWS as u16);
    let chrome_h = queue_h + activity_h + activity_gap + status_h + above_gap + below_gap;
    let composer_h = composer_block_height(app, chrome, f.area().width)
        .min(f.area().height.saturating_sub(chrome_h + 1));
    // 清单和子代理占用运行状态行上方的空间，折叠只把空间归还正文。
    // 运行状态行始终跟着输入框走（中间隔一行留白），不随两块面板的展开高度移动。
    let strip_budget = f.area().height.saturating_sub(composer_h + chrome_h + 3);
    // 两个面板各自是一个框，中间还留一行空行把它们分开。空行只在**两个框都画得出来**
    // 时才占格，而"画不画得出来"又取决于扣掉空行之后还剩多少预算——先探一遍再定，
    // 免得为一个不存在的分隔去挤正文。
    let want_agents = crate::agent_strip::panel_height(app, strip_budget, chrome.agents_collapsed);
    let want_todos = crate::todo::panel_height(
        app,
        strip_budget.saturating_sub(want_agents),
        chrome.todos_collapsed,
    );
    let strip_sep = u16::from(want_todos > 0 && want_agents > 0);
    let agents_h = crate::agent_strip::panel_height(
        app,
        strip_budget.saturating_sub(strip_sep),
        chrome.agents_collapsed,
    );
    let todos_h = crate::todo::panel_height(
        app,
        strip_budget.saturating_sub(strip_sep + agents_h),
        chrome.todos_collapsed,
    );
    let chunks = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(todos_h),
        Constraint::Length(strip_sep),
        Constraint::Length(agents_h),
        Constraint::Length(activity_gap),
        Constraint::Length(activity_h),
        Constraint::Length(above_gap),
        Constraint::Length(composer_h),
        Constraint::Length(queue_h),
        Constraint::Length(below_gap),
        Constraint::Length(status_h),
    ])
    .split(f.area());
    let (transcript, activity, todos, agents, composer, queue, status) = (
        chunks[0], chunks[5], chunks[1], chunks[3], chunks[7], chunks[8], chunks[10],
    );

    chrome.todo_area = todos;
    chrome.agent_area = agents;

    let main = if chrome.tasks_open && chrome.viewing.is_none() {
        let cols =
            Layout::horizontal([Constraint::Min(20), Constraint::Length(32)]).split(transcript);
        draw_scrollback(
            f,
            app,
            chrome,
            th,
            cols[0],
            todos.height > 0,
            agents.height > 0,
        );
        draw_tasks(f, app, chrome, th, cols[1]);
        cols[0]
    } else {
        draw_scrollback(
            f,
            app,
            chrome,
            th,
            transcript,
            todos.height > 0,
            agents.height > 0,
        );
        transcript
    };

    // One column of margin, so `✻` stands in the column of the `●` bullets
    // and the `›` prompt.
    let activity_row = Rect {
        x: activity.x.saturating_add(1).min(activity.right()),
        width: activity.width.saturating_sub(1),
        ..activity
    };
    draw_activity(f, app, chrome, th, activity_row, spinner_frame());
    crate::todo::draw_panel_themed(f, todos, app, chrome.todos_collapsed, th);
    crate::agent_strip::draw_panel(f, agents, app, chrome.agents_collapsed);
    crate::queue::draw(f, queue, app);

    if let Some(rows) = approval_box_rows(app, f.area().width) {
        if rows > 0 {
            draw_approval(f, app, th, composer);
        } else {
            draw_composer(f, app, chrome, th, composer);
        }
    } else if chrome.viewing.is_none() {
        draw_composer(f, app, chrome, th, composer);
    } else {
        f.render_widget(
            Paragraph::new("  observational view — q / Esc closes  ·  composer hidden")
                .style(th.muted()),
            composer,
        );
    }
    draw_status(f, app, chrome, th, status);

    if let Some((msg, at)) = &chrome.toast
        && at.elapsed().as_secs() < 3
    {
        // **一行字，不是框。** 提示就是紧贴输入框上方、靠右的一行：框线会把一句旁白变成一块面板，占三行、
        // 加一圈圆角，读起来比它说的那件事还重。这里只用那一行。
        //
        // 位置：输入框正上方那条留白行（有计划/子代理/状态行时让开它们），
        // 右侧留一列空隙；底色跟着正文，不留一条被清空过的色带。
        const NOTICE_H: u16 = 1;
        let ceiling = [todos, agents, activity]
            .iter()
            .find(|block| block.height > 0)
            .map_or(composer.y, |block| block.y);
        let width = unicode_width::UnicodeWidthStr::width(msg.as_str())
            .saturating_add(2)
            .min(composer.width.saturating_sub(2) as usize) as u16;
        let area = Rect {
            x: composer.right().saturating_sub(width + 1).max(composer.x),
            y: ceiling.saturating_sub(NOTICE_H).max(main.y),
            width,
            height: NOTICE_H,
        };
        chrome.link_hits.retain(|hit| {
            hit.row < area.y
                || hit.row >= area.bottom()
                || hit.end <= area.x
                || hit.start >= area.right()
        });
        f.render_widget(Clear, area);
        f.render_widget(
            Paragraph::new(format!(" {msg} ")).style(th.accent_bold().bg(th.bg)),
            area,
        );
    } else if chrome.viewing.is_none()
        && matches!(chrome.overlay, Overlay::None)
        && app
            .active_tab()
            .is_some_and(|tab| tab.state() == TabState::Streaming && !tab.pane().is_following())
    {
        // Subtle centered unread pill on the gap row when the user scrolled up
        // during an active streaming turn.
        let pill = " ↓ streaming below · ctrl+end ";
        let pill_w = unicode_width::UnicodeWidthStr::width(pill) as u16;
        let ceiling = [todos, agents, activity]
            .iter()
            .find(|block| block.height > 0)
            .map_or(composer.y, |block| block.y);
        if pill_w + 2 <= composer.width && ceiling > main.y {
            let y = ceiling.saturating_sub(1);
            let x = composer.x + composer.width.saturating_sub(pill_w) / 2;
            let area = Rect {
                x,
                y,
                width: pill_w,
                height: 1,
            };
            chrome.link_hits.retain(|hit| {
                hit.row < area.y
                    || hit.row >= area.bottom()
                    || hit.end <= area.x
                    || hit.start >= area.right()
            });
            f.render_widget(Clear, area);
            f.render_widget(Paragraph::new(pill).style(th.accent_bold().bg(th.bg)), area);
        }
    }

    if app.active_pending_approval().is_none()
        && let Some(tab) = app.active_tab_mut()
        && let Some(dialog) = tab.questions.front_mut()
    {
        dialog.draw(f, f.area(), composer);
        return;
    }
    if app.active_pending_approval().is_some() {
        return;
    }
    match &chrome.overlay {
        Overlay::None => {}
        Overlay::Pick { picker, action } => {
            // The slash menu completes the composer, so its list is derived
            // from the composer *now* — not from whatever the query was when a
            // key last went through the handler.
            let mut picker = picker.clone();
            if *action == PickAction::RunSlash {
                picker.query = slash_query(
                    app.active_tab()
                        .map(|t| t.pane().input())
                        .unwrap_or_default(),
                );
            }
            draw_picker(f, th, &picker, *action, composer);
        }
        Overlay::Number {
            title,
            value,
            error,
            ..
        } => {
            let r = modal(f, th, title, 76, 9);
            let text = vec![
                Line::from(Span::styled(format!("  {value}▏"), th.accent_bold())),
                Line::from(""),
                Line::from(error.clone().unwrap_or_else(|| {
                    "Type a whole number · first digit replaces current value".into()
                })),
                Line::from("Enter save · Ctrl+U clear · Esc back"),
            ];
            f.render_widget(
                Paragraph::new(text).style(th.text()),
                Rect {
                    x: r.x + 2,
                    y: r.y + 2,
                    width: r.width.saturating_sub(4),
                    height: r.height.saturating_sub(3),
                },
            );
        }
        Overlay::Help => draw_help(f, th),
        Overlay::Setup(form) => draw_setup(f, th, form),
        Overlay::PoolSetup(form) => draw_pool_setup(f, th, form),
    }
}

/// `/model setup` 的表单。
///
/// API-key 模式正文是七格；Codex 订阅模式收窄为档名、认证渠道和登录动作。两种正文都由
/// [`SetupForm::lines`] 输出，这里只管外框与尺寸——那一半没有终端也能断言。
fn draw_setup(f: &mut ratatui::Frame, th: Theme, form: &SetupForm) {
    let title = if form.saving {
        "model setup · saving"
    } else {
        "model setup"
    };
    let r = modal(f, th, title, 94, form.modal_height());
    let inner = Rect {
        x: r.x + 2,
        y: r.y + 1,
        width: r.width.saturating_sub(4),
        height: r.height.saturating_sub(2),
    };
    let lines = form.lines(inner.width as usize);
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_pool_setup(f: &mut ratatui::Frame, th: Theme, form: &PoolSetupForm) {
    let title = if form.saving {
        "subscription pool setup · saving"
    } else {
        "subscription pool setup"
    };
    let r = modal(f, th, title, 96, form.modal_height());
    let inner = Rect {
        x: r.x + 2,
        y: r.y + 1,
        width: r.width.saturating_sub(4),
        height: r.height.saturating_sub(2),
    };
    let lines = form.lines(inner.width as usize);
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_scrollback(
    f: &mut ratatui::Frame,
    app: &mut App,
    chrome: &mut Chrome,
    th: Theme,
    area: Rect,
    hide_todo_source: bool,
    hide_subagent_source: bool,
) {
    if let Some(id) = chrome.viewing {
        draw_subagent_frame(f, app, chrome, th, area, id);
        return;
    }
    let Some(tab) = app.active_tab() else {
        draw_welcome(f, chrome, th, area);
        return;
    };
    let pane = tab.pane();
    let empty = pane.visible_count() == 0;
    if empty {
        draw_welcome(f, chrome, th, area);
        return;
    }
    // 横幅还在缓冲区开头：短对话贴着顶端长（见下方 target 的选择）。
    let top_anchored = pane
        .rows()
        .front()
        .is_some_and(|r| r.kind == LineKind::Banner);
    let request = pane.scroll_request();
    let anchor = pane.anchor();

    // No frame by default: the transcript is bare text, and the frame
    // cost two columns and a row. `frame: true` in ui.json brings it back.
    let inner = if chrome.view.frame {
        let title = format!(
            " Modu AI Harness {}{} ",
            VERSION,
            if pane.is_following() {
                ""
            } else {
                "  · scrolled"
            }
        );
        let block = Block::default()
            .borders(Borders::LEFT.union(Borders::RIGHT).union(Borders::TOP))
            .border_set(rounded())
            .border_style(Style::default().fg(th.border))
            .title(Span::styled(title, Style::default().fg(th.assistant_bar)))
            .style(th.text());
        let inner = block.inner(area);
        f.render_widget(block, area);
        inner
    } else {
        // One column of margin on each side keeps text off the window edge.
        Rect {
            x: area.x.saturating_add(1).min(area.right()),
            width: area.width.saturating_sub(2),
            ..area
        }
    };

    let height = inner.height as usize;
    let width = inner.width.max(8) as usize;
    let streaming = tab.state() == TabState::Streaming;

    let mode = chrome.transcript;
    // The streaming line is not committed yet; classifying it on demand keeps it
    // looking the way it will once it lands in the buffer. Borrowed, not copied:
    // the renderer walks this list, and cloning the buffer every frame is the
    // cost the "±1 screen" budget exists to avoid.
    let pending = pane.pending().filter(|row| shown_in(mode, row.kind));
    // Minimal collapses into owned rows (a caption is not in the buffer); the
    // other two views borrow the buffer and own only the turn footers.
    let collapsed: Vec<Row> = if mode.is_minimal() {
        transcript::collapse(pane.rows(), pane.turns(), pane.open_turn(), &turn_caption)
    } else {
        Vec::new()
    };
    let footers: Vec<Row> = if !mode.is_minimal() && chrome.view.turn_footer {
        turn_footers(pane.turns(), pane.open_turn())
    } else {
        Vec::new()
    };
    let all_visible: Vec<&Row> = if mode.is_minimal() {
        collapsed.iter().chain(pending.as_ref()).collect()
    } else {
        with_footers(
            pane.rows().iter().filter(|r| shown_in(mode, r.kind)),
            &footers,
        )
        .into_iter()
        .chain(pending.as_ref())
        .collect()
    };
    let visible = if hide_todo_source {
        without_todo_source(all_visible)
    } else {
        all_visible
    };
    let visible = if hide_subagent_source {
        without_subagent_source(visible)
    } else {
        visible
    };
    let opts = ViewOptions {
        streaming,
        raw: chrome.raw_markdown,
        mode,
        prefs: chrome.view,
    };
    // The request is in display rows and the answer is a place in the buffer,
    // so the conversion happens here, where display rows exist. Keys never
    // touch the anchor directly.
    let start = if request.top {
        Start::At(ScrollAnchor::TOP)
    } else if request.by != 0 {
        match anchor {
            // Ask for more than is left and the walk runs off the newest line:
            // that is arriving at the bottom, and following is what it means.
            Some(a) => match walk_anchor(th, &visible, a, request.by, width, &opts) {
                Some(next) => Start::At(next),
                None => Start::FromEnd(0),
            },
            // No resolved anchor yet, so there is no place to move from. The
            // pane cannot have been scrolled (the first frame resolves it), so
            // this is a move counted from the bottom.
            None => Start::FromEnd(usize::try_from(request.by.max(0)).unwrap_or(usize::MAX)),
        }
    } else if pane.is_following() {
        Start::FromEnd(0)
    } else {
        Start::At(anchor.unwrap_or(ScrollAnchor::TOP))
    };

    let visible_len = visible.len();
    let laid = viewport_rows(th, &visible, width, height, start, &opts);
    // Where the viewport ended up goes back to the pane, so the next frame
    // starts from a place rather than counting back from the end again — and
    // output arriving in between cannot move it.
    if let Some(tab) = app.active_tab_mut() {
        tab.pane_mut().apply_scroll(laid.follow, laid.anchor);
    }
    chrome.page_rows = height;

    // Short transcripts sit on the bottom edge, with the blank above them.
    //
    // The end rule says "nothing below this", so it may not float: parked at
    // the top of a tall empty pane it would be contradicted by every row under
    // it. Bottom alignment is also how a conversation is supposed to grow. It
    // costs nothing here — the rows below the rule simply are not drawn, and no
    // blank ones are ever allocated.
    //
    // **Except while the welcome banner is in the buffer.** The banner is
    // printed into the scrollback, so a short conversation grows downward
    // from the top edge with the banner above the first prompt — exactly the
    // screen the user asked this to match. Once the banner scrolls out of the
    // buffer the usual bottom edge takes over, and by then the transcript is
    // taller than the pane anyway.
    let rows_h = laid.rows.len() as u16;
    let target = if rows_h < inner.height && !top_anchored {
        Rect {
            y: inner.y + inner.height - rows_h,
            height: rows_h,
            ..inner
        }
    } else {
        inner
    };
    chrome.link_hits = laid
        .links
        .into_iter()
        .filter_map(|link| {
            let row = target.y.checked_add(u16::try_from(link.row).ok()?)?;
            let start = target.x.checked_add(u16::try_from(link.start).ok()?)?;
            let end = target.x.checked_add(u16::try_from(link.end).ok()?)?;
            (row < target.bottom() && start < end && end <= target.right()).then_some(LinkHit {
                start,
                end,
                row,
                target: link.target,
            })
        })
        .collect();
    f.render_widget(Paragraph::new(laid.rows), target);

    // Subtle 1-column scrollbar thumb on the reserved right margin when
    // content overflows the viewport. No background track, keeping the
    // terminal-blending aesthetic intact.
    if let Some(pos) = laid.scroll_ratio
        && !chrome.view.frame
        && area.width >= 10
        && inner.height >= 4
    {
        let h = inner.height as usize;
        let total_rows = visible_len.max(h + 1);
        let thumb_h = ((h * h) / total_rows).clamp(2, (h / 2).max(2)).min(h);
        let thumb_top = ((h.saturating_sub(thumb_h)) as f64 * pos.clamp(0.0, 1.0)).round() as usize;
        let thumb_color = if laid.follow { th.border } else { th.accent };
        let thumb_style = Style::default().fg(thumb_color).bg(th.bg);
        let col = area.right().saturating_sub(1);
        let buf = f.buffer_mut();
        for dy in 0..thumb_h {
            let y = inner.y + (thumb_top + dy) as u16;
            if y < inner.bottom() {
                buf[(col, y)].set_symbol("┃").set_style(thumb_style);
            }
        }
    }
}

/// Whether a row of this kind is part of the compact / expanded view.
///
/// Compact keeps every reply, every prompt and every call (folded), and drops
/// bookkeeping (`[context …]`, retries) and the child-agent lifecycle that the
/// SUBAGENTS strip already shows. Expanded keeps everything.
fn shown_in(mode: TranscriptMode, kind: LineKind) -> bool {
    match mode {
        TranscriptMode::Expanded => true,
        TranscriptMode::Compact => !matches!(kind, LineKind::System | LineKind::Subagent),
        TranscriptMode::Minimal => matches!(
            kind,
            LineKind::User
                | LineKind::Assistant
                | LineKind::Notice
                | LineKind::Error
                | LineKind::Banner
        ),
    }
}

/// 整轮平均输出速度：输出 tokens ÷ **模型实际运行**秒数。
///
/// 分母用 `model_ms`，不是墙上耗时：Bash 等本地工具/脚本执行的时间和
/// 排队等待都已经从模型耗时里扣除。重放历史没有模型耗时、没有输出或
/// 耗时不足 1ms 时返回 `None`，不伪造 `0.0 TPS`，也不拿 0 做除数。
fn average_tps(stat: &transcript::TurnStat) -> Option<f64> {
    let ms = stat.model_ms.filter(|ms| *ms > 0)?;
    (stat.completion > 0).then(|| stat.completion as f64 * 1000.0 / f64::from(ms))
}

/// `5.0 TPS` / `0.35 TPS`：≥1 保留一位小数，低于 1 保留两位，
/// 免得慢任务的速度被四舍五入成 `0.0`。
fn format_tps(tps: f64) -> String {
    if tps < 1.0 {
        format!("{tps:.2} TPS")
    } else {
        format!("{tps:.1} TPS")
    }
}

/// `✻ Worked for 30s · done 3:50 PM · ↓ 1.2k tokens · 28.6 TPS` for every finished, timed turn.
fn turn_footers(turns: &transcript::Turns, open: Option<u32>) -> Vec<Row> {
    let mut out = Vec::new();
    let mut id = 0u32;
    while let Some(stat) = turns.next_after(id) {
        id = stat.id;
        if open == Some(stat.id) || !stat.closed {
            continue;
        }
        let Some(ms) = stat.ms else { continue };
        let mut text = format!(
            "✻ Worked for {}",
            crate::pane::format_duration(std::time::Duration::from_millis(ms as u64))
        );
        // 完成时刻与用时并列显示：用时回答“花了多久”，时钟回答“何时结束”。
        // 重放历史没有原始完成时间，此时只留用时，不补造一个当前时间。
        if let Some(finished_at) = stat.finished_at_ms {
            text.push_str(&format!(" · done {}", format_done_time(finished_at)));
        }
        if stat.completion > 0 {
            text.push_str(&format!(
                " · ↓ {} tokens",
                crate::pane::format_tokens(stat.completion as u64)
            ));
        }
        if let Some(tps) = average_tps(stat) {
            text.push_str(&format!(" · {}", format_tps(tps)));
        }
        out.push(Row::new(text, LineKind::Summary, stat.id));
    }
    out
}

/// Rows with each turn's footer placed after that turn's last row.
fn with_footers<'a>(rows: impl Iterator<Item = &'a Row>, footers: &'a [Row]) -> Vec<&'a Row> {
    let mut out: Vec<&'a Row> = Vec::new();
    let mut pending = footers.iter().peekable();
    for row in rows {
        while let Some(f) = pending.peek() {
            if f.turn < row.turn {
                out.push(pending.next().expect("peeked"));
            } else {
                break;
            }
        }
        out.push(row);
    }
    // Footers of turns whose rows were all filtered out are dropped with them;
    // the newest turn's footer goes last.
    if let Some(last) = out.last().map(|r| r.turn) {
        out.extend(pending.filter(|f| f.turn == last));
    }
    out
}

/// Remove the textual UpdatePlan block when its structured Todo strip is on
/// screen. The source block is still useful as the backing data, but showing it
/// beside the strip makes every item appear twice and pushes the actual reply
/// farther down the viewport.
fn without_todo_source(rows: Vec<&Row>) -> Vec<&Row> {
    let mut in_todo = false;
    rows.into_iter()
        .filter(|row| {
            let text = row.text.trim_start();
            if transcript::is_todo_summary(&row.text) {
                in_todo = false;
                return false;
            }
            if transcript::is_todo_header(text) {
                in_todo = true;
                return false;
            }
            if in_todo {
                if text.trim().is_empty() || transcript::is_todo_item(text) {
                    return false;
                }
                in_todo = false;
            }
            true
        })
        .collect()
}

/// The structured SUBAGENTS strip is the compact view of the lifecycle rows.
/// Once it has a real row on screen, keeping those marker rows in the transcript
/// produces a long second list of starts and token updates. Report bodies keep
/// their content: the strip shows status, not the child agent's answer.
fn without_subagent_source<'a>(rows: Vec<&'a Row>) -> Vec<&'a Row> {
    let filtered: Vec<&'a Row> = rows
        .into_iter()
        .filter(|row| !(row.kind == LineKind::Subagent && is_subagent_lifecycle(&row.text)))
        .collect();

    // Blank lines inherit the previous classifier state. After lifecycle rows
    // are removed, that can leave a block made only of an empty Subagent row;
    // rendering it produces the stray `● subagent` label and a second dot.
    // Keep blank lines inside a real report block, but drop an empty block.
    transcript::blocks(&filtered)
        .into_iter()
        .filter(|block| {
            block.kind != LineKind::Subagent
                || filtered[block.start..block.end]
                    .iter()
                    .any(|row| !row.text.trim().is_empty())
        })
        .flat_map(|block| filtered[block.start..block.end].iter().copied())
        .collect()
}

fn is_subagent_lifecycle(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with("[subagent #")
        || text.starts_with("Subagent ")
        || text.starts_with("<subagent #")
        || text.starts_with("</subagent #")
}

fn pad_to(s: &str, width: usize) -> String {
    let w = unicode_width::UnicodeWidthStr::width(s);
    if w >= width {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(width - w))
    }
}

// ── Transcript items ──
//
// The transcript layout:
//
// - a prompt is a full-width grey band starting with `›`;
// - a reply starts with `●` and hangs two columns;
// - tool calls between two replies fold into one muted line
//   (`Read 2 files, ran 1 shell command · 1 failed`) in the compact view, and
//   are drawn one by one — `● Name(args)` / `⎿ result` — in the expanded view;
// - an `Edit` / `Write` with a diff is always its own item, with the diff;
// - a command's answer, an interruption, a notice hangs under `⎿`.
//
// Presentation only — what a line *is* belongs to [`crate::transcript`].

/// The bullet and its hanging indent.
const BULLET: &str = "● ";
const HANG: &str = "  ";
/// `  ⎿  ` — the connector a result hangs from, and the indent under it.
const ELBOW: &str = "  ⎿  ";
const UNDER_ELBOW: &str = "     ";

/// Display width of a string, in terminal cells.
fn cells(s: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(s)
}

/// Spans padded with `bg` to exactly `width` cells (never more: the spans are
/// already wrapped to fit).
fn padded(mut spans: Vec<Span<'static>>, width: usize, bg: Color) -> Line<'static> {
    let used: usize = spans.iter().map(|s| cells(s.content.as_ref())).sum();
    if used < width {
        spans.push(Span::styled(
            " ".repeat(width - used),
            Style::default().bg(bg),
        ));
    }
    Line::from(spans)
}

/// Prefix + wrapped text, the prefix on the first row and `hang` on the rest.
fn hanging(
    first: &str,
    hang: &str,
    text: &str,
    width: usize,
    prefix_style: Style,
    text_style: Style,
    bg: Color,
) -> Vec<Line<'static>> {
    let body_w = width.saturating_sub(cells(first).max(cells(hang))).max(1);
    transcript::wrap_body(text, body_w)
        .into_iter()
        .enumerate()
        .map(|(i, part)| {
            let lead = if i == 0 { first } else { hang };
            padded(
                vec![
                    Span::styled(lead.to_string(), prefix_style),
                    Span::styled(part, text_style),
                ],
                width,
                bg,
            )
        })
        .collect()
}

/// Put `stamp` at the right edge of `line` when it fits in the padding.
fn stamp_right(
    line: Line<'static>,
    stamp: Option<&str>,
    width: usize,
    style: Style,
) -> Line<'static> {
    let Some(stamp) = stamp else {
        return line;
    };
    let mut spans = line.spans;
    // Drop trailing pure padding, then re-pad around the stamp.
    let bg = spans.last().and_then(|s| s.style.bg);
    while spans
        .last()
        .is_some_and(|s| s.content.chars().all(|c| c == ' '))
    {
        spans.pop();
    }
    let used: usize = spans.iter().map(|s| cells(s.content.as_ref())).sum();
    let need = cells(stamp) + 1;
    if used + need > width {
        return padded(spans, width, bg.unwrap_or(Color::Reset));
    }
    let fill = Style::default().bg(bg.unwrap_or(Color::Reset));
    spans.push(Span::styled(" ".repeat(width - used - need + 1), fill));
    spans.push(Span::styled(
        stamp.to_string(),
        style.bg(bg.unwrap_or(Color::Reset)),
    ));
    Line::from(spans)
}

/// Drop leading/trailing blanks and collapse runs of blanks to one.
fn tidy_body<'a>(rows: &[&'a Row], strip: impl Fn(&'a str) -> &'a str) -> Vec<(&'a str, bool)> {
    let mut out: Vec<(&str, bool)> = Vec::new();
    let mut pending_blank = false;
    for r in rows {
        let t = strip(r.text.trim_end());
        if t.trim().is_empty() && !r.frame {
            pending_blank = !out.is_empty();
            continue;
        }
        if pending_blank {
            out.push(("", false));
            pending_blank = false;
        }
        out.push((t, r.frame));
    }
    out
}

fn neutral_spacer(th: Theme, width: usize) -> Line<'static> {
    Line::from(Span::styled(pad_to("", width), Style::default().bg(th.bg)))
}

/// `[/compact — …]` → `/compact — …`: the brackets mark the row as the
/// harness's own; under `⎿` the connector already says that.
fn unbracket(t: &str) -> &str {
    let t = t.trim();
    match t.strip_prefix('[') {
        Some(inner) => inner.strip_suffix(']').unwrap_or(inner),
        None => t,
    }
}

/// Upper-case the first character (`interrupted` → `Interrupted`).
fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

// ── Tool calls ──

/// One call as the layout sees it, whether it came from a structured event or
/// was parsed from the text stream of an older server.
struct Call<'a> {
    name: &'a str,
    headline: &'a str,
    status: ToolStatus,
    preview: Vec<&'a str>,
    diff: Option<&'a modu_protocol::FileDiffView>,
}

impl Call<'_> {
    /// The argument summary inside `Name(…)`.
    fn args(&self) -> &str {
        self.headline
            .strip_prefix(self.name)
            .and_then(|r| r.strip_prefix('('))
            .and_then(|r| r.strip_suffix(')'))
            .unwrap_or("")
    }

    /// Preview lines without the `… N lines total` footer, and that total.
    fn output(&self) -> (&[&str], Option<usize>) {
        match self.preview.split_last() {
            Some((last, rest)) => match preview_total(last) {
                Some(total) => (rest, Some(total)),
                None => (&self.preview, None),
            },
            None => (&[], None),
        }
    }
}

/// `… 40 lines total` → 40. That footer comes from
/// `modu_tools::display::preview_output_lines`; only it knows how long the raw
/// output was.
fn preview_total(line: &str) -> Option<usize> {
    let rest = line.trim().strip_prefix('…')?.trim_start();
    let digits = rest.split_whitespace().next()?;
    let total = digits.parse::<usize>().ok()?;
    rest.trim_end().ends_with("lines total").then_some(total)
}

fn calls_of<'a>(rows: &[&'a Row]) -> Vec<Call<'a>> {
    let mut calls: Vec<Call<'a>> = Vec::new();
    for r in rows {
        if let Some(info) = r.tool.as_deref() {
            calls.push(Call {
                name: &info.name,
                headline: &info.headline,
                status: info.status,
                preview: info.preview.iter().map(String::as_str).collect(),
                diff: info.diff.as_ref(),
            });
            continue;
        }
        let t = r.text.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(headline) = t.strip_prefix('⚙') {
            let headline = headline.trim();
            calls.push(Call {
                name: headline.split('(').next().unwrap_or(headline).trim(),
                headline,
                status: ToolStatus::Unknown,
                preview: Vec::new(),
                diff: None,
            });
            continue;
        }
        let line = transcript::strip_preview_rail(&r.text);
        match calls.last_mut() {
            Some(call) => call.preview.push(line),
            None => calls.push(Call {
                name: "",
                headline: "",
                status: ToolStatus::Unknown,
                preview: vec![line],
                diff: None,
            }),
        }
    }
    calls
}

/// How a run of calls is counted in the folded line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verb {
    Read,
    Search,
    Shell,
    Edit,
    Write,
    Fetch,
    WebSearch,
    Agent,
    Skill,
    Plan,
    Mcp,
    Other,
}

fn verb_of(name: &str) -> Verb {
    if name.starts_with("mcp__") {
        return Verb::Mcp;
    }
    match name {
        "Read" | "ReadMany" => Verb::Read,
        "Search" | "Glob" | "CodeIntel" => Verb::Search,
        "Bash" | "Verify" | "Process" => Verb::Shell,
        "Edit" => Verb::Edit,
        "Write" => Verb::Write,
        "WebFetch" => Verb::Fetch,
        "WebSearch" => Verb::WebSearch,
        "Task" => Verb::Agent,
        "Skill" => Verb::Skill,
        "UpdatePlan" => Verb::Plan,
        _ => Verb::Other,
    }
}

/// `read 2 files` / `reading 2 files`.
fn verb_phrase(verb: Verb, n: usize, doing: bool) -> String {
    let s = |one: &str, many: &str| {
        if n == 1 {
            one.to_string()
        } else {
            many.to_string()
        }
    };
    let (done, ing, noun) = match verb {
        Verb::Read => ("read", "reading", s("file", "files")),
        Verb::Search => ("searched for", "searching for", s("pattern", "patterns")),
        Verb::Shell => ("ran", "running", s("shell command", "shell commands")),
        Verb::Edit => ("edited", "editing", s("file", "files")),
        Verb::Write => ("wrote", "writing", s("file", "files")),
        Verb::Fetch => ("fetched", "fetching", s("URL", "URLs")),
        Verb::WebSearch => ("ran", "running", s("web search", "web searches")),
        Verb::Agent => ("ran", "running", s("agent", "agents")),
        Verb::Skill => ("loaded", "loading", s("skill", "skills")),
        Verb::Plan => {
            return match (doing, n) {
                (true, _) => "updating the plan".into(),
                (false, 1) => "updated the plan".into(),
                (false, n) => format!("updated the plan {n} times"),
            };
        }
        Verb::Mcp => ("called", "calling", s("MCP tool", "MCP tools")),
        Verb::Other => ("called", "calling", s("tool", "tools")),
    };
    format!("{} {n} {noun}", if doing { ing } else { done })
}

/// `Read 2 files, ran 1 shell command` (or the `-ing` form while running).
fn fold_summary(calls: &[&Call<'_>], doing: bool) -> String {
    let mut order: Vec<(Verb, usize)> = Vec::new();
    for c in calls {
        let v = verb_of(c.name);
        match order.iter_mut().find(|(o, _)| *o == v) {
            Some((_, n)) => *n += 1,
            None => order.push((v, 1)),
        }
    }
    let joined = order
        .into_iter()
        .map(|(v, n)| verb_phrase(v, n, doing))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = capitalize(&joined);
    if doing {
        out.push('…');
    }
    out
}

/// What a running call is doing, for the line under the folded summary.
fn running_detail(call: &Call<'_>) -> String {
    match verb_of(call.name) {
        Verb::Shell if !call.args().is_empty() => format!("$ {}", call.args()),
        _ => call.headline.to_string(),
    }
}

fn status_color(th: Theme, status: ToolStatus, frame: usize) -> Color {
    match status {
        ToolStatus::Ok => th.diff_add,
        ToolStatus::Failed => th.err,
        // Blinks: the only thing on screen that says "this is still going".
        ToolStatus::Running => {
            if frame % 8 < 4 {
                th.muted
            } else {
                crate::theme::mix(Color::Rgb(0, 0, 0), th.muted, 0.35)
            }
        }
        ToolStatus::Unknown => th.muted,
    }
}

/// Compact right-aligned badge for a finished tool call (diff counts only).
///
/// Per-call elapsed time is neither measured nor shown: Bash, WebFetch and the
/// rest only need their outcome on the row (the bullet already carries the
/// status colour). Edit/Write keep their `+added -removed` summary.
fn call_badge(th: Theme, call: &Call<'_>) -> Vec<Span<'static>> {
    let Some(d) = call.diff else {
        return Vec::new();
    };
    if d.added == 0 && d.removed == 0 {
        return Vec::new();
    }
    let (mark, mark_color) = match call.status {
        ToolStatus::Ok => ("✓", th.ok),
        ToolStatus::Failed => ("✗", th.err),
        ToolStatus::Running | ToolStatus::Unknown => return Vec::new(),
    };
    let mut parts = vec![Span::styled(
        mark.to_string(),
        Style::default().fg(mark_color).bg(th.bg),
    )];
    if d.added > 0 {
        parts.push(Span::styled(
            format!(" +{}", d.added),
            Style::default().fg(th.ok).bg(th.bg),
        ));
    }
    if d.removed > 0 {
        parts.push(Span::styled(
            format!(" -{}", d.removed),
            Style::default().fg(th.err).bg(th.bg),
        ));
    }
    parts
}

/// `● Name(args)` with optional right-aligned diff badge.
fn call_heading(th: Theme, call: &Call<'_>, width: usize, frame: usize) -> Vec<Line<'static>> {
    let bullet = Style::default()
        .fg(status_color(th, call.status, frame))
        .bg(th.bg);
    if call.name.is_empty() {
        return Vec::new();
    }
    // `mcp__github__search` reads as `github - search (MCP)`.
    let display_name;
    let display_headline;
    let (name, headline) = match call
        .name
        .strip_prefix("mcp__")
        .and_then(|r| r.split_once("__"))
    {
        Some((server, tool)) => {
            display_name = format!("{server} - {tool} (MCP)");
            display_headline = format!(
                "{display_name}{}",
                &call.headline[call.name.len().min(call.headline.len())..]
            );
            (display_name.as_str(), display_headline.as_str())
        }
        None => (call.name, call.headline),
    };
    let body_w = width.saturating_sub(2).max(1);
    let badge = call_badge(th, call);
    let badge_w: usize = badge.iter().map(Span::width).sum();
    // Wrap the whole headline, then re-style the name on the first row.
    let mut out = Vec::new();
    for (i, part) in transcript::wrap_body(headline, body_w)
        .into_iter()
        .enumerate()
    {
        let mut spans = vec![Span::styled(
            if i == 0 { BULLET } else { HANG }.to_string(),
            bullet,
        )];
        if i == 0 && part.starts_with(name) {
            spans.push(Span::styled(
                name.to_string(),
                Style::default()
                    .fg(th.text)
                    .bg(th.bg)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(part[name.len()..].to_string(), th.text()));
        } else {
            spans.push(Span::styled(part, th.text()));
        }
        if i == 0 && badge_w > 0 {
            let left_w: usize = spans.iter().map(Span::width).sum();
            if left_w + 2 + badge_w <= width {
                let gap = width - left_w - badge_w;
                spans.push(Span::styled(" ".repeat(gap), Style::default().bg(th.bg)));
                spans.extend(badge.clone());
            }
        }
        out.push(padded(spans, width, th.bg));
    }
    out
}

/// `  ⎿  first` / `     next` for a list of result lines.
fn elbow_lines(lines: &[String], width: usize, style: Style, bg: Color) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        out.extend(hanging(
            if i == 0 { ELBOW } else { UNDER_ELBOW },
            UNDER_ELBOW,
            line,
            width,
            style,
            style,
            bg,
        ));
    }
    out
}

/// Comment marker for a file, by extension.
fn comment_marker(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("");
    match ext {
        "py" | "sh" | "bash" | "zsh" | "toml" | "yaml" | "yml" | "rb" | "conf" | "ini" | "r" => "#",
        "sql" | "lua" => "--",
        _ => "//",
    }
}

const KEYWORDS: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "const",
    "continue",
    "crate",
    "dyn",
    "else",
    "enum",
    "extern",
    "false",
    "fn",
    "for",
    "if",
    "impl",
    "in",
    "let",
    "loop",
    "match",
    "mod",
    "move",
    "mut",
    "pub",
    "ref",
    "return",
    "self",
    "Self",
    "static",
    "struct",
    "super",
    "trait",
    "true",
    "type",
    "unsafe",
    "use",
    "where",
    "while",
    "def",
    "class",
    "import",
    "from",
    "lambda",
    "yield",
    "with",
    "try",
    "except",
    "finally",
    "raise",
    "pass",
    "None",
    "and",
    "or",
    "not",
    "is",
    "var",
    "function",
    "this",
    "null",
    "undefined",
    "export",
    "default",
    "extends",
    "interface",
    "package",
    "func",
    "go",
    "defer",
    "chan",
    "select",
    "range",
    "nil",
    "elif",
    "switch",
    "case",
    "new",
    "throw",
    "catch",
    "void",
    "int",
    "bool",
    "string",
];

/// Light syntax colouring for one diff line: keywords, calls, strings,
/// numbers, comments. Not a parser; it only has to read like a code review.
fn highlight(th: Theme, line: &str, comment: &str, bg: Color) -> Vec<Span<'static>> {
    let base = Style::default().fg(th.text).bg(bg);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let mut plain = String::new();
    let flush = |plain: &mut String, spans: &mut Vec<Span<'static>>| {
        if !plain.is_empty() {
            spans.push(Span::styled(std::mem::take(plain), base));
        }
    };
    let comment_chars: Vec<char> = comment.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if chars[i..].starts_with(&comment_chars) {
            flush(&mut plain, &mut spans);
            spans.push(Span::styled(
                chars[i..].iter().collect::<String>(),
                Style::default().fg(th.muted).bg(bg),
            ));
            return spans;
        }
        if c == '"' || c == '`' || (c == '\'' && chars.get(i + 2) == Some(&'\'')) {
            flush(&mut plain, &mut spans);
            let mut j = i + 1;
            while j < chars.len() && chars[j] != c {
                if chars[j] == '\\' {
                    j += 1;
                }
                j += 1;
            }
            let end = (j + 1).min(chars.len());
            spans.push(Span::styled(
                chars[i..end].iter().collect::<String>(),
                Style::default().fg(th.syn_string).bg(bg),
            ));
            i = end;
            continue;
        }
        if c.is_ascii_digit()
            && !chars
                .get(i.wrapping_sub(1))
                .is_some_and(|p| p.is_alphanumeric() || *p == '_')
        {
            flush(&mut plain, &mut spans);
            let mut j = i;
            while j < chars.len()
                && (chars[j].is_ascii_alphanumeric() || chars[j] == '_' || chars[j] == '.')
            {
                j += 1;
            }
            spans.push(Span::styled(
                chars[i..j].iter().collect::<String>(),
                Style::default().fg(th.syn_number).bg(bg),
            ));
            i = j;
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let mut j = i;
            while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            let word: String = chars[i..j].iter().collect();
            let next = chars[j..].iter().find(|c| !c.is_whitespace()).copied();
            let color = if next == Some('(') || next == Some('!') {
                Some(th.syn_function)
            } else if KEYWORDS.contains(&word.as_str()) {
                Some(th.syn_keyword)
            } else {
                None
            };
            match color {
                Some(fg) => {
                    flush(&mut plain, &mut spans);
                    spans.push(Span::styled(word, Style::default().fg(fg).bg(bg)));
                }
                None => plain.push_str(&word),
            }
            i = j;
            continue;
        }
        plain.push(c);
        i += 1;
    }
    flush(&mut plain, &mut spans);
    spans
}

/// Split styled spans into rows of at most `width` cells.
fn wrap_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Vec<Span<'static>>> {
    let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut used = 0usize;
    for span in spans {
        let style = span.style;
        let mut cur = String::new();
        for ch in span.content.chars() {
            let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
            if used + w > width && used > 0 {
                if !cur.is_empty() {
                    rows.last_mut()
                        .expect("row")
                        .push(Span::styled(std::mem::take(&mut cur), style));
                }
                rows.push(Vec::new());
                used = 0;
            }
            cur.push(ch);
            used += w;
        }
        if !cur.is_empty() {
            rows.last_mut().expect("row").push(Span::styled(cur, style));
        }
    }
    rows
}

/// Compute the changed character range `[prefix..len-suffix]` for a paired
/// removed/added line so inline word/character changes stand out inside diffs.
type DiffSpan = Option<(usize, usize)>;

fn inline_diff_spans(a: &str, b: &str) -> (DiffSpan, DiffSpan) {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let mut prefix = 0usize;
    while prefix < ac.len() && prefix < bc.len() && ac[prefix] == bc[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < ac.len() - prefix
        && suffix < bc.len() - prefix
        && ac[ac.len() - 1 - suffix] == bc[bc.len() - 1 - suffix]
    {
        suffix += 1;
    }
    if prefix == 0 && suffix == 0 {
        return (None, None);
    }
    let a_end = ac.len() - suffix;
    let b_end = bc.len() - suffix;
    let a_range = (a_end > prefix).then_some((prefix, a_end));
    let b_range = (b_end > prefix).then_some((prefix, b_end));
    (a_range, b_range)
}

/// Overlay a stronger emphasis background onto character range `[start..end)`
/// within syntax-highlighted spans.
fn apply_inline_emphasis(
    spans: Vec<Span<'static>>,
    range: (usize, usize),
    emph_bg: Color,
) -> Vec<Span<'static>> {
    let (r_start, r_end) = range;
    let mut out = Vec::with_capacity(spans.len() + 2);
    let mut pos = 0usize;
    for span in spans {
        let chars: Vec<char> = span.content.chars().collect();
        let len = chars.len();
        let s_end = pos + len;
        if s_end <= r_start || pos >= r_end {
            out.push(span);
        } else {
            let cut1 = r_start.saturating_sub(pos);
            let cut2 = r_end.min(s_end) - pos;
            if cut1 > 0 {
                out.push(Span::styled(
                    chars[..cut1].iter().collect::<String>(),
                    span.style,
                ));
            }
            if cut2 > cut1 {
                out.push(Span::styled(
                    chars[cut1..cut2].iter().collect::<String>(),
                    span.style.bg(emph_bg).add_modifier(Modifier::BOLD),
                ));
            }
            if cut2 < len {
                out.push(Span::styled(
                    chars[cut2..].iter().collect::<String>(),
                    span.style,
                ));
            }
        }
        pos = s_end;
    }
    out
}

/// The diff under an `Edit` / `Write`: numbered, signed, green/red bands with
/// inline character-level change emphasis on paired removed/added lines.
fn diff_lines(
    th: Theme,
    diff: &modu_protocol::FileDiffView,
    path: &str,
    width: usize,
    cap: usize,
) -> Vec<Line<'static>> {
    use modu_protocol::DiffTag;
    let num_w = diff
        .lines
        .iter()
        .map(|l| l.line.to_string().len())
        .max()
        .unwrap_or(1);
    let comment = comment_marker(path);
    let mut out = Vec::new();
    let shown = diff.lines.len().min(cap);
    let slice = &diff.lines[..shown];

    // Precompute paired Removed/Added inline-change ranges for 1-to-1 / contiguous hunks.
    let mut emph_ranges: Vec<Option<(usize, usize)>> = vec![None; shown];
    let mut idx = 0usize;
    while idx < shown {
        if slice[idx].tag == DiffTag::Removed {
            let rem_start = idx;
            while idx < shown && slice[idx].tag == DiffTag::Removed {
                idx += 1;
            }
            let add_start = idx;
            while idx < shown && slice[idx].tag == DiffTag::Added {
                idx += 1;
            }
            let pairs = (add_start - rem_start).min(idx - add_start);
            for k in 0..pairs {
                let (ra, rb) =
                    inline_diff_spans(&slice[rem_start + k].text, &slice[add_start + k].text);
                emph_ranges[rem_start + k] = ra;
                emph_ranges[add_start + k] = rb;
            }
        } else {
            idx += 1;
        }
    }

    for (line_idx, l) in slice.iter().enumerate() {
        if l.tag == DiffTag::Gap {
            out.push(padded(
                vec![Span::styled(format!("{UNDER_ELBOW}..."), th.muted())],
                width,
                th.bg,
            ));
            continue;
        }
        let (bg, emph_bg, mark_fg, sign) = match l.tag {
            DiffTag::Added => (th.diff_add_bg, th.diff_add_emph, th.diff_add, '+'),
            DiffTag::Removed => (th.diff_del_bg, th.diff_del_emph, th.diff_del, '-'),
            _ => (th.bg, th.bg, th.muted, ' '),
        };
        let gutter = format!("{:>num_w$} {sign} ", l.line);
        let gutter_w = gutter.chars().count();
        let code_w = width.saturating_sub(UNDER_ELBOW.len() + gutter_w).max(8);
        let mut code = highlight(th, &l.text, comment, bg);
        if let Some(range) = emph_ranges[line_idx] {
            code = apply_inline_emphasis(code, range, emph_bg);
        }
        for (i, part) in wrap_spans(code, code_w).into_iter().enumerate() {
            let mut spans = vec![Span::styled(UNDER_ELBOW.to_string(), th.text())];
            spans.push(Span::styled(
                if i == 0 {
                    gutter.clone()
                } else {
                    " ".repeat(gutter_w)
                },
                Style::default().fg(mark_fg).bg(bg),
            ));
            spans.extend(part);
            out.push(padded(spans, width, bg));
        }
    }
    let hidden = diff.lines.len() - shown + diff.omitted as usize;
    if hidden > 0 {
        out.push(padded(
            vec![Span::styled(
                format!("{UNDER_ELBOW}… +{hidden} lines (ctrl+o to expand)"),
                th.muted(),
            )],
            width,
            th.bg,
        ));
    }
    out
}

/// One call as its own item: heading, then its result or diff.
fn call_item(
    th: Theme,
    call: &Call<'_>,
    width: usize,
    opts: &ViewOptions,
    frame: usize,
) -> Vec<Line<'static>> {
    let mut out = call_heading(th, call, width, frame);
    let muted = th.muted();
    let expanded = opts.mode.is_expanded();
    if let Some(diff) = call.diff {
        let path = call.args();
        let summary = if diff.created {
            format!(
                "Wrote {} line{} to {path}",
                diff.added,
                if diff.added == 1 { "" } else { "s" }
            )
        } else {
            format!(
                "Updated {path} with {} addition{} and {} removal{}",
                diff.added,
                if diff.added == 1 { "" } else { "s" },
                diff.removed,
                if diff.removed == 1 { "" } else { "s" }
            )
        };
        out.extend(elbow_lines(&[summary], width, muted, th.bg));
        let cap = if expanded {
            usize::MAX
        } else {
            opts.prefs.diff_lines
        };
        out.extend(diff_lines(th, diff, path, width, cap));
        return out;
    }
    let (lines, total) = call.output();
    if call.status == ToolStatus::Running {
        out.extend(elbow_lines(&["Running…".to_string()], width, muted, th.bg));
        return out;
    }
    if lines.is_empty() {
        if call.status != ToolStatus::Unknown {
            out.extend(elbow_lines(
                &["(No content)".to_string()],
                width,
                muted,
                th.bg,
            ));
        }
        return out;
    }
    let failed = call.status == ToolStatus::Failed;
    if verb_of(call.name) == Verb::Read && !failed {
        let n = total.unwrap_or(lines.len());
        out.extend(elbow_lines(
            &[format!("Read {n} line{}", if n == 1 { "" } else { "s" })],
            width,
            muted,
            th.bg,
        ));
        return out;
    }
    let keep = lines.len().min(opts.prefs.tool_output_lines.max(1));
    let shown: Vec<String> = lines[..keep].iter().map(|s| s.to_string()).collect();
    let style = if failed {
        Style::default().fg(th.err).bg(th.bg)
    } else {
        muted
    };
    out.extend(elbow_lines(&shown, width, style, th.bg));
    let hidden = total.unwrap_or(lines.len()).saturating_sub(keep);
    if hidden > 0 {
        out.push(padded(
            vec![Span::styled(
                format!(
                    "{UNDER_ELBOW}… +{hidden} lines (ctrl+o to {})",
                    if expanded { "collapse" } else { "expand" }
                ),
                muted,
            )],
            width,
            th.bg,
        ));
    }
    out
}

/// Consecutive calls folded into one line, plus what is running now.
fn folded_calls(
    th: Theme,
    calls: &[&Call<'_>],
    width: usize,
    live: bool,
    frame: usize,
) -> Vec<Line<'static>> {
    let running: Vec<&&Call<'_>> = calls
        .iter()
        .filter(|c| c.status == ToolStatus::Running || (live && c.status == ToolStatus::Unknown))
        .collect();
    let failed = calls
        .iter()
        .filter(|c| c.status == ToolStatus::Failed)
        .count();
    let doing = !running.is_empty();
    let summary = fold_summary(calls, doing);
    let mut out = Vec::new();
    let (lead, lead_style, text_style) = if doing {
        (
            BULLET,
            Style::default()
                .fg(status_color(th, ToolStatus::Running, frame))
                .bg(th.bg),
            th.text(),
        )
    } else {
        (HANG, th.muted(), th.muted())
    };
    let mut first = hanging(lead, HANG, &summary, width, lead_style, text_style, th.bg);
    if failed > 0 {
        // Append `· N failed` in red to the summary's last row when it fits.
        let tail = format!(" · {failed} failed");
        if let Some(last) = first.pop() {
            let mut spans = last.spans;
            while spans
                .last()
                .is_some_and(|s| s.content.chars().all(|c| c == ' '))
            {
                spans.pop();
            }
            let used: usize = spans.iter().map(|s| cells(s.content.as_ref())).sum();
            if used + cells(&tail) <= width {
                spans.push(Span::styled(" · ".to_string(), th.muted()));
                spans.push(Span::styled(
                    format!("{failed} failed"),
                    Style::default().fg(th.err).bg(th.bg),
                ));
                first.push(padded(spans, width, th.bg));
            } else {
                first.push(padded(spans, width, th.bg));
                first.push(padded(
                    vec![
                        Span::styled(HANG.to_string(), th.muted()),
                        Span::styled(
                            format!("{failed} failed"),
                            Style::default().fg(th.err).bg(th.bg),
                        ),
                    ],
                    width,
                    th.bg,
                ));
            }
        }
    }
    out.extend(first);
    if let Some(now) = running.last() {
        out.extend(elbow_lines(
            &[running_detail(now)],
            width,
            th.muted(),
            th.bg,
        ));
    }
    out
}

/// A tool block: folded in the compact view, item by item in the expanded one.
/// Diffs are items in both.
fn tool_block(
    th: Theme,
    rows: &[&Row],
    width: usize,
    live: bool,
    opts: &ViewOptions,
) -> Vec<Line<'static>> {
    let frame = spinner_frame();
    let calls = calls_of(rows);
    let mut out: Vec<Line<'static>> = Vec::new();
    let gap = |out: &mut Vec<Line<'static>>| {
        if !out.is_empty() {
            out.push(neutral_spacer(th, width));
        }
    };
    if opts.mode.is_expanded() {
        for call in &calls {
            gap(&mut out);
            if call.name.is_empty() {
                let lines: Vec<String> = call.preview.iter().map(|s| s.to_string()).collect();
                out.extend(elbow_lines(&lines, width, th.muted(), th.bg));
            } else {
                out.extend(call_item(th, call, width, opts, frame));
            }
        }
        return out;
    }
    let mut run: Vec<&Call<'_>> = Vec::new();
    for call in &calls {
        if call.diff.is_some() {
            if !run.is_empty() {
                gap(&mut out);
                out.extend(folded_calls(th, &run, width, false, frame));
                run.clear();
            }
            gap(&mut out);
            out.extend(call_item(th, call, width, opts, frame));
        } else if !call.name.is_empty() {
            run.push(call);
        }
    }
    if !run.is_empty() {
        gap(&mut out);
        out.extend(folded_calls(th, &run, width, live, frame));
    }
    out
}

/// Draw one block: the only place transcript display rows are produced.
///
/// Everything that needs to know how tall something is asks this, so there is
/// no second estimator to drift out of step — the mistake [`crate::composer`]
/// already recorded as *"Deriving it twice is how the two drift apart"*.
#[derive(Debug, Clone)]
pub(crate) struct LinkRegion {
    pub row: usize,
    pub start: usize,
    pub end: usize,
    pub target: String,
}

struct BlockLayout {
    rows: Vec<Line<'static>>,
    links: Vec<LinkRegion>,
}

impl BlockLayout {
    fn len(&self) -> usize {
        self.rows.len()
    }
}

#[cfg(test)]
fn layout_block(
    th: Theme,
    rows: &[&Row],
    kind: LineKind,
    width: usize,
    end: bool,
    timestamp: Option<&str>,
    opts: &ViewOptions,
) -> Vec<Line<'static>> {
    layout_block_with_links(th, rows, kind, width, end, false, timestamp, opts).rows
}

#[allow(clippy::too_many_arguments)]
fn layout_block_with_links(
    th: Theme,
    rows: &[&Row],
    kind: LineKind,
    width: usize,
    _end: bool,
    live: bool,
    timestamp: Option<&str>,
    opts: &ViewOptions,
) -> BlockLayout {
    let stamp = timestamp.filter(|_| opts.prefs.timestamps);
    let stamp_style = Style::default().fg(th.muted);
    let mut links = Vec::new();
    let mut out: Vec<Line<'static>> = match kind {
        LineKind::Banner => {
            // 行里存的是模型、档位、目录三个事实，排版仍由欢迎页这一处决定。
            let text = rows.first().map(|r| r.text.as_str()).unwrap_or("");
            let mut parts = text.split('\n');
            let model = parts.next().unwrap_or("");
            let effort = parts.next().unwrap_or("");
            let cwd = parts.next().unwrap_or("");
            welcome_lines(th, cwd, model, effort, width, true)
        }
        LineKind::User => {
            let band = if opts.prefs.user_band {
                th.user_band
            } else {
                th.bg
            };
            let body = tidy_body(rows, strip_user_marker);
            let text = Style::default().fg(th.text).bg(band);
            let marker = Style::default().fg(th.muted).bg(band);
            // 附件说明行（`└ [Image #1]`）不占消息底色：它画成
            // 正文下面的灰色脚注，而不是消息的一部分。
            let note = Style::default().fg(th.muted).bg(th.bg);
            let note_marker = Style::default().fg(th.muted).bg(th.bg);
            let mut lines = Vec::new();
            for (t, framed) in &body {
                let first = lines.is_empty();
                let (bg, marker_style, text_style) = if *framed {
                    (th.bg, note_marker, note)
                } else {
                    (band, marker, text)
                };
                lines.extend(hanging(
                    if first && !*framed { "› " } else { HANG },
                    HANG,
                    t,
                    width,
                    marker_style,
                    text_style,
                    bg,
                ));
            }
            if lines.is_empty() {
                lines.push(padded(vec![Span::styled("› ", marker)], width, band));
            }
            if let Some(first) = lines.first_mut() {
                *first = stamp_right(first.clone(), stamp, width, stamp_style);
            }
            lines
        }
        LineKind::Assistant => {
            let body = tidy_body(rows, |t| t);
            if body.is_empty() {
                return BlockLayout {
                    rows: Vec::new(),
                    links,
                };
            }
            let body_w = width.saturating_sub(2).max(1);
            let src = body.iter().map(|(t, _)| *t).collect::<Vec<_>>().join("\n");
            let bullet = Style::default().fg(th.text).bg(th.bg);
            let mut lines = Vec::new();
            let rendered: Vec<(Vec<Span<'static>>, Vec<crate::markdown::LinkRange>)> = if opts.raw {
                transcript::wrap_body(&src, body_w)
                    .into_iter()
                    .map(|l| (vec![Span::styled(l, th.text())], Vec::new()))
                    .collect()
            } else {
                let md = crate::markdown::MdStyle::new(th, th.text, th.bg, th.assistant_bar);
                crate::markdown::render_with_links(&src, body_w, md)
                    .into_iter()
                    .map(|r| (r.spans, r.links))
                    .collect()
            };
            for (i, (spans, row_links)) in rendered.into_iter().enumerate() {
                let row_index = lines.len();
                links.extend(row_links.into_iter().map(|link| LinkRegion {
                    row: row_index,
                    start: link.start + 2,
                    end: link.end + 2,
                    target: link.target,
                }));
                let mut all = vec![Span::styled(
                    if i == 0 { BULLET } else { HANG }.to_string(),
                    if i == 0 { bullet } else { th.text() },
                )];
                all.extend(spans);
                lines.push(padded(all, width, th.bg));
            }
            if let Some(first) = lines.first_mut() {
                *first = stamp_right(first.clone(), stamp, width, stamp_style);
            }
            lines
        }
        LineKind::Tool => tool_block(th, rows, width, live, opts),
        LineKind::Notice => {
            let body = tidy_body(rows, |t| t);
            let mut lines = Vec::new();
            for (i, (t, _)) in body.iter().enumerate() {
                if t.is_empty() {
                    continue;
                }
                let text = if i == 0 {
                    capitalize(unbracket(t))
                } else {
                    unbracket(t).to_string()
                };
                lines.extend(hanging(
                    if lines.is_empty() { ELBOW } else { UNDER_ELBOW },
                    UNDER_ELBOW,
                    &text,
                    width,
                    th.muted(),
                    th.muted(),
                    th.bg,
                ));
            }
            lines
        }
        LineKind::Error => {
            let body = tidy_body(rows, |t| {
                t.trim_start()
                    .strip_prefix('✗')
                    .or_else(|| t.trim_start().strip_prefix('⚠'))
                    .map(str::trim_start)
                    .unwrap_or(t)
            });
            let err = Style::default().fg(th.err).bg(th.bg);
            let mut lines = Vec::new();
            for (t, _) in &body {
                let first = lines.is_empty();
                lines.extend(hanging(
                    if first { BULLET } else { HANG },
                    HANG,
                    t,
                    width,
                    err,
                    err,
                    th.bg,
                ));
            }
            lines
        }
        LineKind::Subagent => {
            let body = tidy_body(rows, |t| t);
            let mut lines = Vec::new();
            for (t, _) in &body {
                let first = lines.is_empty();
                lines.extend(hanging(
                    if first { BULLET } else { HANG },
                    HANG,
                    t,
                    width,
                    Style::default().fg(th.accent).bg(th.bg),
                    th.muted(),
                    th.bg,
                ));
            }
            lines
        }
        LineKind::System => {
            let body = tidy_body(rows, |t| t);
            let mut lines = Vec::new();
            for (t, _) in &body {
                lines.extend(hanging(HANG, HANG, t, width, th.muted(), th.muted(), th.bg));
            }
            lines
        }
        LineKind::Summary => {
            let raw = rows.first().map(|r| r.text.as_str()).unwrap_or("");
            let text = raw.trim_start_matches('│').trim_start();
            let text = if text
                .get(.."todo list updated:".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("todo list updated:"))
            {
                format!("UpdatePlan · {}", text["todo list updated:".len()..].trim())
            } else {
                text.to_string()
            };
            // 完成提示是元信息，不是正文：首行顶到最左边（`✻ Worked for …`
            // 就是齐左的），续行才用两格悬挂。
            hanging("", HANG, &text, width, th.muted(), th.muted(), th.bg)
        }
    };
    if out.is_empty() {
        return BlockLayout { rows: out, links };
    }
    // One blank row after every item, the breathing room between messages.
    out.push(neutral_spacer(th, width));
    BlockLayout { rows: out, links }
}

/// The two lines of the activity bar, or `None` when nothing is running.
///
/// Pure, so "what does it say while a turn is running / while it waits for an
/// approval / once it is done" is testable without a terminal. The bar is the
/// only place the collapsed view says what is happening, so it carries the whole
/// weight of "the process is hidden but not lost".
///
/// The clock is the point: a turn that has been silent for a minute and one that
/// started a second ago look identical without it.
/// 固定字形，仅改变亮度：不同 Unicode 星形的字体墨迹中心并不相同。
fn activity_mark_color(state: ActivityState, th: Theme, frame: usize) -> Color {
    crate::theme::mix(
        Color::Rgb(0, 0, 0),
        activity_color(state, th),
        SPINNER[frame % SPINNER.len()],
    )
}

/// One frame of the status line above the prompt.
///
/// A struct rather than a formatted `String`, so the tests assert on what it
/// says rather than on how it is spaced — the shape is fixed, and the
/// point of the shape is which facts are on it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Activity {
    /// 各帧共用的单列星号，避免字体回退和字形度量引起的视觉漂移。
    mark: char,
    /// `Working` — what the turn is doing at the top level.
    verb: &'static str,
    /// `3.4s · ↓ 1.5k tokens · 2 tools · Bash(ls)`
    stats: String,
}

/// The status line, or `None` when nothing is running.
///
/// Layout: spinner, verb, and the run's numbers in
/// parentheses. It used to be two ragged columns — a state sentence above a
/// counter line — which read as two unrelated facts rather than one status, and
/// put the numbers where the eye never went.
///
/// Pure, so "what does it say while a turn runs / while it waits for an
/// approval" is testable without a terminal.
fn activity_lines(
    state: TabState,
    activity: ActivityState,
    tool: Option<&str>,
    tool_calls: usize,
    elapsed: std::time::Duration,
    completion: u64,
) -> Option<Activity> {
    let (verb, doing) = match state {
        TabState::AwaitingApproval => ("Waiting", "approval".to_string()),
        TabState::Streaming => match activity {
            ActivityState::Thinking => ("Thinking", "thinking".to_string()),
            ActivityState::Working => (
                "Working",
                tool.map(|t| t.trim().trim_start_matches('⚙').trim().to_string())
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "working".to_string()),
            ),
            ActivityState::Checking => ("Checking", "checking".to_string()),
            ActivityState::Searching => ("Searching", "searching".to_string()),
            ActivityState::Planning => ("Planning", "planning".to_string()),
        },
        // Idle says nothing — an empty bar would be a permanent two-row tax on
        // a screen whose whole purpose is to stay readable.
        TabState::Idle | TabState::Error => return None,
    };

    // Shape: `(42s · ↓ 1.2k tokens · esc to interrupt)`. The
    // running call is in the transcript now (its `●` blinks there), so the
    // status line no longer repeats it.
    let _ = (tool, tool_calls);
    let mut stats = vec![crate::pane::format_duration(elapsed)];
    if completion > 0 {
        // `↓` for output arriving, the way a download is marked: it is the
        // only number here that is still moving.
        stats.push(format!(
            "↓ {} tokens",
            crate::pane::format_tokens(completion)
        ));
    }
    stats.push(if state == TabState::AwaitingApproval {
        doing
    } else {
        "ctrl+c to interrupt".to_string()
    });

    Some(Activity {
        mark: '✻',
        verb,
        stats: stats.join(" · "),
    })
}

fn activity_color(state: ActivityState, th: Theme) -> Color {
    match state {
        ActivityState::Thinking => th.accent,
        ActivityState::Working => th.ok,
        ActivityState::Checking => th.warn,
        ActivityState::Searching => th.info,
        ActivityState::Planning => th.plan,
    }
}

/// Activity bar height in rows: one while a turn is running, none otherwise.
fn activity_height(app: &App) -> u16 {
    match app.active_tab() {
        Some(tab)
            if matches!(
                tab.state(),
                TabState::Streaming | TabState::AwaitingApproval
            ) =>
        {
            1
        }
        _ => 0,
    }
}

/// Render an active status verb (`Thinking…`, `Working…`) with a subtle
/// traveling shimmer wave driven by `frame`.
fn shimmer_spans(
    text: &str,
    base: Color,
    crest: Color,
    bg: Color,
    frame: usize,
) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    if n == 0 {
        return Vec::new();
    }
    // Keep the leading capital letter anchored in `base` (so the activity hue is
    // immediately legible) and sweep a subtle luminous crest across the rest.
    let cycle = n + 8;
    let pos = frame % cycle;
    let soft_crest = crate::theme::mix(base, crest, 0.55);
    chars
        .into_iter()
        .enumerate()
        .map(|(i, ch)| {
            let dist = i.abs_diff(pos);
            let style = if i == 0 {
                Style::default().fg(base).bg(bg)
            } else if dist == 0 {
                Style::default()
                    .fg(crest)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD)
            } else if dist == 1 {
                Style::default().fg(soft_crest).bg(bg)
            } else {
                Style::default().fg(base).bg(bg)
            };
            Span::styled(ch.to_string(), style)
        })
        .collect()
}

fn draw_activity(
    f: &mut ratatui::Frame,
    app: &App,
    chrome: &Chrome,
    th: Theme,
    area: Rect,
    frame: usize,
) {
    if area.height == 0 || chrome.viewing.is_some() {
        return;
    }
    let Some(tab) = app.active_tab() else {
        return;
    };
    let pane = tab.pane();
    let Some(a) = activity_lines(
        tab.state(),
        tab.activity(),
        pane.current_tool(),
        pane.current_tool_calls(),
        pane.status().turn_elapsed(),
        pane.status().completion_tokens,
    ) else {
        return;
    };
    // The activity line owns the live state; no second hint row competes with
    // the transcript or steals height from the prompt.
    let mut spans = vec![Span::styled(
        format!("{} ", a.mark),
        Style::default()
            .fg(activity_mark_color(tab.activity(), th, frame))
            .bg(th.bg),
    )];
    let verb = format!("{}…", a.verb);
    if tab.state() == TabState::Streaming {
        spans.extend(shimmer_spans(
            &verb,
            activity_color(tab.activity(), th),
            th.text,
            th.bg,
            frame,
        ));
    } else {
        spans.push(Span::styled(
            verb,
            Style::default()
                .fg(activity_color(tab.activity(), th))
                .bg(th.bg),
        ));
    }
    spans.push(Span::styled(format!(" ({})", a.stats), th.muted()));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Caption standing in for a collapsed turn.
///
/// Reports only what is known. A turn replayed from a window fetch carries no
/// timing, and printing "0.0s" for it would be a claim rather than a gap.
fn turn_caption(stat: Option<&transcript::TurnStat>, tools: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    if tools > 0 {
        parts.push(format!(
            "{tools} tool call{}",
            if tools == 1 { "" } else { "s" }
        ));
    }
    if let Some(ms) = stat.and_then(|s| s.ms) {
        parts.push(crate::pane::format_duration(
            std::time::Duration::from_millis(ms as u64),
        ));
    }
    if let Some(finished_at) = stat.and_then(|s| s.finished_at_ms) {
        parts.push(format!("done {}", format_done_time(finished_at)));
    }
    if let Some(t) = stat.filter(|s| s.completion > 0) {
        parts.push(format!(
            "{} tokens out",
            crate::pane::format_tokens(t.completion as u64)
        ));
        if let Some(tps) = average_tps(t) {
            parts.push(format_tps(tps));
        }
    }
    // Empty means **no caption row at all**. "no output" over the top of a
    // reply that *is* the output is the noise this view exists to remove, and
    // a turn the harness answered itself (a slash command) has no process to
    // report in the first place.
    parts.join(" · ")
}

/// Milliseconds since the epoch for the activity spinner.
///
/// Wall time rather than a stored `Instant`, because none of the three is
/// state. Decoration that something has to remember to advance is decoration
/// that freezes the day that something is missed, and a frozen spinner reads as
/// a hung interface rather than a still one.
fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// Format the local completion time of a finished turn.
///
/// Completion is reported as `done 3:50 PM`: 12-hour clock, minutes
/// only. The turn's duration already carries the precision; the wall clock is
/// there to answer **when**, not how long. Replayed history has no completion
/// timestamp, and callers omit the label rather than inventing one.
fn format_done_time(ms: u64) -> String {
    #[cfg(unix)]
    {
        let seconds = (ms / 1000) as libc::time_t;
        let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
        let result = unsafe { libc::localtime_r(&seconds, local.as_mut_ptr()) };
        if !result.is_null() {
            let local = unsafe { local.assume_init() };
            let hour = if local.tm_hour % 12 == 0 {
                12
            } else {
                local.tm_hour % 12
            };
            let suffix = if local.tm_hour < 12 { "AM" } else { "PM" };
            return format!("{}:{:02} {}", hour, local.tm_min, suffix);
        }
    }
    // 无本地时区信息时退回 UTC，保持同一显示形状。
    let seconds = ms / 1000;
    let hour24 = (seconds / 3600) % 24;
    let hour = if hour24.is_multiple_of(12) {
        12
    } else {
        hour24 % 12
    };
    let suffix = if hour24 < 12 { "AM" } else { "PM" };
    format!("{}:{:02} {}", hour, (seconds / 60) % 60, suffix)
}

/// Format the local receipt time of a live output block.
/// Restored history without original event times leaves the label absent.
fn format_clock(ms: u64) -> String {
    #[cfg(unix)]
    {
        let seconds = (ms / 1000) as libc::time_t;
        let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
        let result = unsafe { libc::localtime_r(&seconds, local.as_mut_ptr()) };
        if !result.is_null() {
            let local = unsafe { local.assume_init() };
            return format!(
                "{:02}:{:02}:{:02}",
                local.tm_hour, local.tm_min, local.tm_sec
            );
        }
    }
    let seconds = ms / 1000;
    format!(
        "{:02}:{:02}:{:02}",
        (seconds / 3600) % 24,
        (seconds / 60) % 60,
        seconds % 60
    )
}

/// 星号始终使用相同字形；六帧只做亮度变化，最低亮度仍保持可见。
const SPINNER: [f32; 6] = [1.0, 0.94, 0.81, 0.75, 0.81, 0.94];

/// Milliseconds per spinner frame. Fast enough to read as motion; slow enough
/// not to pull the eye off the text being written above it.
const SPINNER_MS: u128 = 110;

fn spinner_frame() -> usize {
    (now_ms() / SPINNER_MS) as usize
}

/// How to lay the transcript out.
pub(crate) struct ViewOptions {
    /// A reply is still arriving.
    pub streaming: bool,
    /// Show markdown as its source text.
    pub raw: bool,
    /// Which items the transcript shows (compact folds tool calls).
    pub mode: TranscriptMode,
    /// How items are drawn.
    pub prefs: ViewPrefs,
}

/// Where the window's top edge comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Start {
    /// The newest output, `back` display rows above the very end. `0` is
    /// following; anything else is the first scroll request on a pane whose
    /// anchor the renderer has not resolved yet.
    FromEnd(usize),
    /// A resolved position in the buffer.
    At(ScrollAnchor),
}

/// Whether the viewport is pinned to the newest output, and where its top edge
/// landed. Both are written back to the pane — the renderer is the only thing
/// that can measure display rows, so it, and not the key handler, is the
/// authority on where the view actually is.
pub(crate) struct Viewport {
    /// Exactly the rows to draw — never more than `height` of them.
    pub rows: Vec<Line<'static>>,
    pub links: Vec<LinkRegion>,
    pub follow: bool,
    pub anchor: Option<ScrollAnchor>,
    /// `Some(0.0..=1.0)` when the transcript overflows the viewport; `None`
    /// when all rows fit on one screen.
    pub scroll_ratio: Option<f64>,
}

fn estimate_scroll_ratio(
    blocks: &[transcript::Block],
    visible_len: usize,
    bi: usize,
    skip: usize,
    block_display_len: usize,
    height: usize,
) -> f64 {
    let b = &blocks[bi];
    let block_span = b.end.saturating_sub(b.start) as f64;
    let frac = (skip as f64 / block_display_len.max(1) as f64).clamp(0.0, 1.0);
    let approx_top = b.start as f64 + block_span * frac;
    let approx_vis = (height as f64).min(visible_len as f64 * 0.6);
    let denom = (visible_len as f64 - approx_vis).max(1.0);
    (approx_top / denom).clamp(0.0, 1.0)
}

/// One block's display rows, under the rules the viewport lays out with.
///
/// The **only** place a block is laid out. Everything that needs to know how
/// tall something is asks this, so there is no second estimator to drift out of
/// step — the mistake [`crate::composer`] already recorded as *"Deriving it
/// twice is how the two drift apart"*, and the one that produced the scrolling
/// bug this module's docs describe.
///
/// Which block is last is part of the layout: it keeps the final spacer in the
/// right place when a summary caption is the last visible block.
fn block_rows(
    th: Theme,
    visible: &[&Row],
    blocks: &[transcript::Block],
    idx: usize,
    width: usize,
    opts: &ViewOptions,
) -> BlockLayout {
    let b = &blocks[idx];
    // The rule closes the conversation, so it belongs to whatever is last —
    // and it is **not** drawn while a reply is still arriving, or it would
    // claim the answer had finished several times a second.
    let end = !opts.streaming && idx + 1 == blocks.len();
    // The newest block of a turn still streaming: an older server reports no
    // tool status, so "is this call still running" is answered by position.
    let live = opts.streaming && idx + 1 == blocks.len();
    let timestamp = visible[b.start].received_at_ms.map(format_clock);
    layout_block_with_links(
        th,
        &visible[b.start..b.end],
        b.kind,
        width,
        end,
        live,
        timestamp.as_deref(),
        opts,
    )
}

/// Rows to draw for a viewport of `height` display rows, starting at `start`.
///
/// # Why this exists
///
/// The scroll position used to be an offset counted back from the end of the
/// buffer while the viewport was filled with display rows — two units, one
/// number. Slicing by the wrong one meant ratatui's `Paragraph`, which draws
/// from the top and stops at `area.height`, silently discarded the overflow —
/// and the overflow is at the *bottom*, i.e. the newest output. In follow mode
/// the latest line was routinely off screen.
///
/// Nothing is estimated and nothing is discarded: [`Viewport::rows`] is at most
/// `height` long, which makes the truncation path unreachable rather than
/// merely unlikely.
///
/// # Cost
///
/// Following walks back from the newest block until it has `height` rows.
/// Parked, it walks **forward from the anchor** — so nothing above the viewport
/// is laid out at all, and being parked at the top of a full buffer costs the
/// same as being parked at the bottom, which is the "±1 screen render cache" in
/// `docs/designs/tui-design.md` §3.
pub(crate) fn viewport_rows(
    th: Theme,
    visible: &[&Row],
    width: usize,
    height: usize,
    start: Start,
    opts: &ViewOptions,
) -> Viewport {
    let blocks = transcript::blocks(visible);
    if let Start::At(a) = start
        && let Some(v) = forward(th, visible, &blocks, a, width, height, opts)
    {
        return v;
    }
    let back = match start {
        Start::FromEnd(n) => n,
        // The forward walk found nothing at or below the anchor, which is what
        // scrolling down past the newest line means. Following is what happens
        // next; the caller writes that back.
        Start::At(_) => 0,
    };
    backward(th, visible, &blocks, width, height, back, opts)
}

/// Lay out downward from `a`.
///
/// `None` when the buffer has nothing at or below the anchor — the position has
/// scrolled off the newest end.
fn forward(
    th: Theme,
    visible: &[&Row],
    blocks: &[transcript::Block],
    a: ScrollAnchor,
    width: usize,
    height: usize,
    opts: &ViewOptions,
) -> Option<Viewport> {
    let bi = blocks.iter().position(|b| b.start == a.row)?;
    let mut rows: Vec<Line<'static>> = Vec::with_capacity(height);
    let mut links = Vec::new();
    let mut skip = a.skip;
    // Whether anything is left below the window. Reaching the newest line is
    // what re-engages following — without this, a page-down that lands exactly
    // on the last screen would leave the view parked there, and the next reply
    // would push it off the top instead of scrolling it.
    let mut more = false;
    let mut first_block_len = 1usize;
    'outer: for idx in bi..blocks.len() {
        let block = block_rows(th, visible, blocks, idx, width, opts);
        if idx == bi {
            first_block_len = block.rows.len().max(1);
        }
        let mut block_links = block.links.into_iter().peekable();
        for (block_row, line) in block.rows.into_iter().enumerate() {
            while block_links.peek().is_some_and(|link| link.row < block_row) {
                block_links.next();
            }
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if rows.len() == height {
                more = true;
                break 'outer;
            }
            while block_links.peek().is_some_and(|link| link.row == block_row) {
                let mut link = block_links.next().expect("peeked link");
                link.row = rows.len();
                links.push(link);
            }
            rows.push(line);
        }
    }
    if rows.is_empty() {
        // Everything at and below the anchor was skipped, so the position is at
        // — or past — the newest line. That is where following takes over, and
        // it is also how scrolling down off the end arrives at the bottom.
        return None;
    }
    // **Clamp at the bottom.** Running out of rows before the viewport is full
    // means the top edge has walked past the last position that can fill a
    // screen, and everything below it is blank. Dragging down at the newest
    // reply did exactly that: the visible content shrank row by row — 7, 6, 4,
    // 3, 1, then an entirely blank screen — and only then snapped back to the
    // bottom. That blank frame is the flash.
    //
    // `None` means "at the newest line", and the caller pins to the bottom from
    // there. The exception is content shorter than the viewport, which is not
    // an overshoot: the position is the buffer's first row and there is nothing
    // above it to scroll back to.
    if rows.len() < height && !(bi == 0 && a.skip == 0) {
        return None;
    }
    let scroll_ratio = if !more && bi == 0 && a.skip == 0 {
        None
    } else if !more {
        Some(1.0)
    } else {
        Some(estimate_scroll_ratio(
            blocks,
            visible.len(),
            bi,
            a.skip,
            first_block_len,
            height,
        ))
    };
    Some(Viewport {
        rows,
        links,
        follow: !more,
        anchor: Some(a),
        scroll_ratio,
    })
}

/// Lay out `back` display rows up from the newest one.
fn backward(
    th: Theme,
    visible: &[&Row],
    blocks: &[transcript::Block],
    width: usize,
    height: usize,
    back: usize,
    opts: &ViewOptions,
) -> Viewport {
    let want = back.saturating_add(height);
    let mut chunks: Vec<(usize, BlockLayout)> = Vec::new();
    let mut total = 0usize;
    let mut next = blocks.len();
    let mut exhausted = true;
    while next > 0 {
        next -= 1;
        let chunk = block_rows(th, visible, blocks, next, width, opts);
        total += chunk.len();
        chunks.push((next, chunk));
        if total >= want {
            exhausted = false;
            break;
        }
    }
    chunks.reverse();

    if !exhausted && total >= want {
        let start = total - want;
        let end = total - back;
        // Where the window's top edge lands, so the next frame can start there
        // instead of counting back from the end again. This is the only place
        // it can be derived: `start` is an index into the accumulated display
        // rows, and blocks are the only thing that know how source rows map
        // onto them.
        let mut seen = 0usize;
        let mut anchor = None;
        let mut anchor_meta = None;
        for (bi, chunk) in &chunks {
            if start < seen + chunk.len() {
                let skip = start - seen;
                anchor = Some(ScrollAnchor {
                    row: blocks[*bi].start,
                    skip,
                });
                anchor_meta = Some((*bi, skip, chunk.len().max(1)));
                break;
            }
            seen += chunk.len();
        }
        let (acc, links) = flatten_blocks(chunks);
        let rows = acc[start..end].to_vec();
        let links = visible_links(links, start, end);
        debug_assert!(
            rows.len() <= height,
            "viewport must never exceed its height"
        );
        let overflows = total > height || next > 0;
        let scroll_ratio = if !overflows {
            None
        } else if back == 0 {
            Some(1.0)
        } else if let Some((bi, skip, len)) = anchor_meta {
            Some(estimate_scroll_ratio(
                blocks,
                visible.len(),
                bi,
                skip,
                len,
                height,
            ))
        } else {
            Some(0.0)
        };
        Viewport {
            rows,
            links,
            follow: back == 0,
            anchor,
            scroll_ratio,
        }
    } else {
        // Fewer display rows exist than the viewport can hold. The rows come
        // back unpadded and the **renderer** decides where to put them — see
        // the bottom alignment in `draw_scrollback`. Padding them here would
        // mean materialising one `Line` per blank row, and the unbounded-height
        // caller (`paint_transcript`, which lands every row at once) passes
        // `usize::MAX` for a height and would ask for one per address in the
        // process.
        let (acc, links) = flatten_blocks(chunks);
        let end = acc.len().min(height);
        Viewport {
            rows: acc[..end].to_vec(),
            links: visible_links(links, 0, end),
            follow: back == 0,
            anchor: Some(ScrollAnchor::TOP),
            scroll_ratio: None,
        }
    }
}

fn flatten_blocks(chunks: Vec<(usize, BlockLayout)>) -> (Vec<Line<'static>>, Vec<LinkRegion>) {
    let mut rows = Vec::new();
    let mut links = Vec::new();
    for (_, block) in chunks {
        let offset = rows.len();
        links.extend(block.links.into_iter().map(|mut link| {
            link.row += offset;
            link
        }));
        rows.extend(block.rows);
    }
    (rows, links)
}

fn visible_links(links: Vec<LinkRegion>, start: usize, end: usize) -> Vec<LinkRegion> {
    links
        .into_iter()
        .filter_map(|mut link| {
            (link.row >= start && link.row < end).then(|| {
                link.row -= start;
                link
            })
        })
        .collect()
}

/// The anchor `rows` display rows away from `from`; positive is older content.
///
/// `None` means the move ran off the newest end, which is what re-engages
/// following. Lays out only the blocks it crosses plus one: the cost is the
/// distance moved, never the height of the buffer.
pub(crate) fn walk_anchor(
    th: Theme,
    visible: &[&Row],
    from: ScrollAnchor,
    rows: isize,
    width: usize,
    opts: &ViewOptions,
) -> Option<ScrollAnchor> {
    if rows == 0 {
        return Some(from);
    }
    let blocks = transcript::blocks(visible);
    let bi = blocks.iter().position(|b| b.start == from.row)?;
    if rows < 0 {
        // Toward the newest line: consume the rest of this block, then whole
        // blocks after it.
        let mut left = from.skip as isize + rows.saturating_neg();
        for idx in bi..blocks.len() {
            let n = block_rows(th, visible, &blocks, idx, width, opts).len() as isize;
            if left < n {
                return Some(ScrollAnchor {
                    row: blocks[idx].start,
                    skip: left.max(0) as usize,
                });
            }
            left -= n;
        }
        None
    } else {
        // Toward older content — a *smaller* display offset, which is why this
        // branch subtracts where the other adds. `skip` is measured from the
        // block start, so it counts down through the anchor's own block and
        // then through the blocks before it.
        let mut need = rows as usize;
        if from.skip >= need {
            return Some(ScrollAnchor {
                row: from.row,
                skip: from.skip - need,
            });
        }
        need -= from.skip;
        for idx in (0..bi).rev() {
            let n = block_rows(th, visible, &blocks, idx, width, opts).len();
            if n >= need {
                return Some(ScrollAnchor {
                    row: blocks[idx].start,
                    skip: n - need,
                });
            }
            need -= n;
        }
        // Ran out of buffer above: the top is all there is left to show.
        Some(ScrollAnchor::TOP)
    }
}

/// Lay out every row, ignoring the viewport.
///
/// Thin wrapper over [`viewport_rows`] with an unbounded height, so the tests
/// that assert on labels and wrapping exercise the same code path the TUI does
/// rather than a lookalike.
#[cfg(test)]
fn paint_transcript(
    th: Theme,
    window: &[&Row],
    width: usize,
    streaming: bool,
    raw: bool,
) -> Vec<Line<'static>> {
    let opts = ViewOptions {
        streaming,
        raw,
        mode: TranscriptMode::Expanded,
        prefs: ViewPrefs::default(),
    };
    viewport_rows(th, window, width, usize::MAX, Start::FromEnd(0), &opts).rows
}

/// The version the welcome screen reports.
///
/// `env!`, not a literal: a number typed into a `&str` here is a number nobody
/// remembers to bump, and a version that never moves is worse than no version —
/// it makes two different builds look identical, which is the one thing a
/// version exists to prevent.
///
/// Workspace-inherited (`[workspace.package] version`, every crate says
/// `version.workspace = true`), so this is the project's version and not just
/// this crate's. That matters because the plain `modu` binary is built from
/// `modu-cli` and only *links* this crate — a per-crate number would report the
/// wrong one the first time the two were bumped apart.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 输入框上下各留的那一行空白（见 [`draw`] 的布局）。
///
/// 三处留白里占两处：正文与状态行之间、输入框下沿与底部状态行之间。
/// 框线、颜色块和文字直接相接是"拥挤"的来源，一行空白就够；提到模块级是因为
/// 测试要按它算"输入框以上还剩几行"，写死的数字在改一次布局后就会说谎。
pub(crate) const CHROME_GAP: u16 = 1;

/// `~` for the home directory.
///
/// The welcome lockup is the one place the directory is shown in full; the
/// status bar already prints only the folder name. A 40-character
/// `/Users/…` prefix on that line is noise, and `~/projects` is the same fact.
fn shorten_home(cwd: &str, home: Option<&str>) -> String {
    let Some(home) = home.filter(|h| !h.is_empty()) else {
        return cwd.to_string();
    };
    if cwd == home {
        return "~".to_string();
    }
    match cwd
        .strip_prefix(home)
        .and_then(|rest| rest.strip_prefix('/'))
    {
        Some(rest) => format!("~/{rest}"),
        None => cwd.to_string(),
    }
}

fn display_cwd(cwd: &str) -> String {
    shorten_home(cwd, std::env::var("HOME").ok().as_deref())
}

/// The 4-row editorial text head — name/version, hairline divider, model/effort,
/// directory — aligned flush with the 4-row architectural half-block logo.
fn welcome_head(th: Theme, cwd: &str, model: &str, effort: &str) -> Vec<Line<'static>> {
    let title = format!("  Modu AI Harness  v{VERSION}");
    let rule_len = unicode_width::UnicodeWidthStr::width(title.as_str())
        .saturating_sub(2)
        .max(16);
    vec![
        Line::from(vec![
            Span::styled(
                "  Modu AI Harness",
                Style::default()
                    .fg(th.text)
                    .bg(th.bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("  v{VERSION}"), th.accent()),
        ]),
        Line::from(Span::styled(
            format!("  {}", "─".repeat(rule_len)),
            Style::default().fg(th.border).bg(th.bg),
        )),
        Line::from(vec![
            Span::styled(format!("  {model}"), th.text()),
            Span::styled(" with ", th.muted()),
            Span::styled(effort.to_string(), th.accent()),
            Span::styled(" effort", th.muted()),
        ]),
        Line::from(Span::styled(format!("  {}", display_cwd(cwd)), th.muted())),
    ]
}

/// Width in cells of a head line (CJK counts two).
fn line_cells(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
        .sum()
}

/// Welcome lockup: the logo beside the head, stacked when the
/// column cannot hold the head uncovered.
///
/// One function for both places it appears — the empty screen and the banner
/// that stays in the transcript after the first prompt — so the two cannot
/// drift apart as the copy changes.
fn welcome_lines(
    th: Theme,
    cwd: &str,
    model: &str,
    effort: &str,
    width: usize,
    with_logo: bool,
) -> Vec<Line<'static>> {
    let head = welcome_head(th, cwd, model, effort);
    let mut body: Vec<Line<'static>> = vec![Line::from("")];
    // 空间不足时保留文字欢迎页，避免裁掉标识或挤占输入区。
    if with_logo && width >= crate::logo::WIDTH as usize + 4 {
        // Indent (2) + logo + gutter (3) is where the text column starts.
        let text_col = width.saturating_sub(2 + crate::logo::WIDTH as usize + 3);
        let head_w = head.iter().map(line_cells).max().unwrap_or(0);
        // Beside the logo only when the column can hold every head line
        // unwrapped; narrower than that, stacking hands the text the full
        // width instead of squeezing the model line.
        let beside = text_col >= head_w;
        // 标识 4 行、文字块 4 行：两者等高，中间以细竖线 `│` 留白分割。
        for (row, logo) in crate::logo::lines(th).into_iter().enumerate() {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(logo.spans);
            if beside && let Some(line) = head.get(row) {
                spans.push(Span::raw("  "));
                spans.push(Span::styled("│", Style::default().fg(th.border).bg(th.bg)));
                spans.extend(line.spans.iter().cloned());
            }
            body.push(Line::from(spans));
        }
        if !beside {
            body.push(Line::from(""));
            body.extend(head);
        }
    } else {
        body.extend(head);
    }
    body
}

fn draw_welcome(f: &mut ratatui::Frame, chrome: &Chrome, th: Theme, area: Rect) {
    // The transcript keeps one column of margin on each side; the welcome page
    // takes the same inset so the logo and head stay in the same columns when
    // the first prompt turns this page into the transcript banner.
    let inner = Rect {
        x: area.x.saturating_add(1).min(area.right()),
        width: area.width.saturating_sub(2),
        ..area
    };
    // Height 10: one blank, the four-row logo, one blank and the four-line
    // head — the stacked layout is the tallest one. Below that the text head
    // is the whole welcome screen.
    let body = welcome_lines(
        th,
        &chrome.cwd,
        &chrome.model_label,
        chrome.effort.as_str(),
        inner.width as usize,
        area.height >= 10,
    );
    f.render_widget(Paragraph::new(body).style(th.text()), inner);
}

/// Rows of draft the composer grows to before it stops and scrolls instead.
///
/// It has to grow — a prompt whose tail the user cannot see while typing is the
/// bug this replaced — but it must not eat the transcript either, and a pasted
/// block would otherwise leave no transcript at all.
const MAX_COMPOSER_ROWS: usize = 8;

/// Height of the one-line notice shown in the composer's place while an
/// observational view is open.
const VIEWING_NOTICE_ROWS: u16 = 1;

/// Terminal columns the draft is wrapped against: the width minus a margin
/// column each side and the `› ` prompt prefix.
fn composer_text_width(area_width: u16) -> usize {
    area_width.saturating_sub(4).max(1) as usize
}

/// Height of the composer block in rows, borders included.
///
/// Decided from the frame's width rather than stored, because **wrapping and
/// drawing have to agree**: measure at one width and draw at another and the
/// caret lands on a row that is not the one the text was wrapped onto.
fn composer_block_height(app: &App, chrome: &Chrome, area_width: u16) -> u16 {
    // A pending approval must remain visible even inside a child transcript.
    if approval_box_rows(app, area_width).is_some_and(|r| r > 0) {
        return approval_box_rows(app, area_width).unwrap_or(0);
    }
    if chrome.viewing.is_some() {
        return VIEWING_NOTICE_ROWS;
    }
    let rows = match app.active_tab() {
        Some(tab) => composer::view(
            tab.pane().input(),
            tab.pane().cursor(),
            composer_text_width(area_width),
        )
        .lines
        .len(),
        None => 1,
    };
    rows.clamp(1, MAX_COMPOSER_ROWS) as u16 + 2 // the rules above and below
}

/// Rows the approval box wants, or `None` when nothing is waiting.
///
/// **A box in the composer's place, not lines in the transcript.** The prompt
/// used to be four `push_line` calls into the pane, which failed two ways at
/// once: the markdown renderer joins consecutive non-blank lines into one
/// paragraph, so the preview, the reason and the key list arrived as a single
/// run-on sentence — and any output that landed afterwards scrolled the whole
/// thing away. A session blocked on a decision cannot have that decision drift
/// off the screen.
fn approval_box_rows(app: &App, area_width: u16) -> Option<u16> {
    let (_, preview) = app.active_pending_approval()?;
    let body_w = area_width.saturating_sub(4) as usize;
    let lines = approval_body(&preview, body_w);
    Some((lines.len() as u16).min(6) + 6) // preview + three choices + keys + borders
}

/// The box's inner lines, without the keys — the keys are one fixed line.
fn approval_body(preview: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for line in preview.lines() {
        let wrapped = transcript::wrap_body(line, width.max(8));
        out.extend(wrapped.into_iter().map(|w| w.trim_end().to_string()));
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn draw_approval(f: &mut ratatui::Frame, app: &App, th: Theme, area: Rect) {
    let Some((_, preview)) = app.active_pending_approval() else {
        return;
    };
    let body_w = area.width.saturating_sub(4) as usize;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(th.warn))
        .title(Span::styled(
            " ⚠ approval needed ",
            Style::default().fg(th.warn).add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(th.surface));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let body = approval_body(&preview, body_w);
    let tab = app.active_tab().unwrap();
    let preview_h = inner.height.saturating_sub(4) as usize;
    let start = tab
        .approval_scroll
        .min(body.len().saturating_sub(preview_h));
    let mut lines: Vec<Line> = body
        .iter()
        .skip(start)
        .take(preview_h)
        .map(|l| Line::from(Span::styled(l.clone(), th.text())))
        .collect();
    for (i, label) in [
        "1 · Allow once",
        "2 · Allow this permission scope",
        "3 · Deny",
    ]
    .iter()
    .enumerate()
    {
        lines.push(Line::from(Span::styled(
            format!(
                "{} {label}",
                if tab.approval_selected == i {
                    "▸"
                } else {
                    " "
                }
            ),
            if tab.approval_selected == i {
                th.accent_bold()
            } else {
                th.text()
            },
        )));
    }
    lines.push(styled_footer_line(
        "↑↓ select · Enter · y/a/n · esc deny · PgDn scroll",
        th,
    ));
    f.render_widget(Paragraph::new(lines), inner);
}

/// Highlight inline attachment tokens (`[Image #1]`, `[main.rs]`, etc.)
/// inside composer text without changing character widths.
fn composer_line_spans(text: &str, th: Theme) -> Vec<Span<'static>> {
    let chip_style = Style::default()
        .fg(th.info)
        .bg(th.bg)
        .add_modifier(Modifier::BOLD);
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        if let Some(rel_close) = rest[open + 1..].find(']') {
            let close = open + 1 + rel_close;
            let inner = &rest[open + 1..close];
            let is_chip = !inner.is_empty()
                && (inner.starts_with("Image #")
                    || (!inner.contains(' ') && (inner.contains('.') || inner.contains('/'))));
            if is_chip {
                if open > 0 {
                    out.push(Span::styled(rest[..open].to_string(), th.text()));
                }
                out.push(Span::styled(rest[open..=close].to_string(), chip_style));
                rest = &rest[close + 1..];
                continue;
            }
        }
        out.push(Span::styled(rest[..open + 1].to_string(), th.text()));
        rest = &rest[open + 1..];
    }
    if !rest.is_empty() || out.is_empty() {
        out.push(Span::styled(rest.to_string(), th.text()));
    }
    out
}

fn draw_composer(f: &mut ratatui::Frame, app: &App, chrome: &Chrome, th: Theme, area: Rect) {
    let focused = chrome.focus == Focus::Prompt
        && matches!(
            chrome.overlay,
            Overlay::None
                | Overlay::Pick {
                    action: PickAction::RunSlash,
                    ..
                }
        )
        && chrome.viewing.is_none();
    let (input, cursor, yolo) = match app.active_tab() {
        Some(tab) => (tab.pane().input(), tab.pane().cursor(), tab.yolo),
        None => ("", 0, false),
    };
    let border_style = if !focused {
        Style::default().fg(th.border).add_modifier(Modifier::DIM)
    } else if yolo {
        Style::default().fg(th.warn)
    } else {
        Style::default().fg(th.border)
    };
    // The prompt: a full-width rule above and below, no side
    // borders and no title. Always-approve, which used to sit in the title,
    // is on the status line (`⏵⏵ yolo on`).
    let block = Block::default()
        .borders(Borders::TOP.union(Borders::BOTTOM))
        .border_set(border::PLAIN)
        .border_style(border_style)
        .style(th.text());
    let ruled = block.inner(area);
    f.render_widget(block, area);
    // One column of margin each side, matching the transcript, so `›` here
    // lines up with the `›` of the prompts above.
    let inner = Rect {
        x: ruled.x.saturating_add(1).min(ruled.right()),
        width: ruled.width.saturating_sub(2),
        ..ruled
    };

    // The same width `composer_block_height` measured with, so the caret's
    // row/column are the ones the wrap produced.
    let v = composer::view(input, cursor, composer_text_width(area.width));

    // Caret-following window: past `MAX_COMPOSER_ROWS` the draft scrolls inside
    // the box, so the visible slice has to follow the caret — otherwise typing
    // past the cap moves a caret nobody can see.
    let rows = inner.height as usize;
    let first = v.row.saturating_sub(rows.saturating_sub(1));

    let lead_style = if !focused {
        th.muted()
    } else if yolo {
        Style::default()
            .fg(th.warn)
            .bg(th.bg)
            .add_modifier(Modifier::BOLD)
    } else {
        th.accent_bold()
    };
    let mut lines: Vec<Line> = Vec::with_capacity(rows);
    for (i, text) in v.lines.iter().enumerate().skip(first).take(rows) {
        // The glyph marks where the draft starts; continuation rows hang under
        // it so the draft still reads as one block of text.
        let lead = if i == 0 {
            Span::styled("› ", lead_style)
        } else {
            Span::styled("  ", th.muted())
        };
        let mut spans = vec![lead];
        spans.extend(composer_line_spans(text, th));
        lines.push(Line::from(spans));
    }
    if input.is_empty() {
        // 空输入框只有提示符和光标；提示语属于 `/help`。
        lines = vec![Line::from(vec![Span::styled("› ", lead_style)])];
    }
    f.render_widget(Paragraph::new(lines), inner);

    if focused {
        // +2 for the `› ` prefix. `col` is always below the wrap width: at the
        // right edge the layout has already moved the caret to the next row.
        let x = inner.x + 2 + v.col as u16;
        let y = inner.y + (v.row - first) as u16;
        if x < inner.x + inner.width && y < inner.y + inner.height {
            f.set_cursor_position((x, y));
        }
    }
}

/// 6-cell context fill gauge (`■■■■■■`) sized to match font height (Geometric
/// Shape `U+25A0` instead of full-cell Block Elements `▓░` which overhang the
/// baseline/ascender in terminal renderers), color-graded by pressure.
fn context_gauge_spans(pct: f64, hot: bool, th: Theme) -> [Span<'static>; 2] {
    const CELLS: usize = 6;
    let clamped = pct.clamp(0.0, 100.0);
    let filled = if clamped <= 0.0 {
        0
    } else {
        ((clamped / 100.0) * CELLS as f64)
            .round()
            .clamp(1.0, CELLS as f64) as usize
    };
    let fill_color = if clamped >= 90.0 {
        th.err
    } else if hot || clamped >= 75.0 {
        th.warn
    } else if clamped >= 55.0 {
        th.accent
    } else {
        th.ok
    };
    [
        Span::styled(
            "■".repeat(filled),
            Style::default().fg(fill_color).bg(th.surface),
        ),
        Span::styled(
            "■".repeat(CELLS - filled),
            Style::default()
                .fg(th.border)
                .bg(th.surface)
                .add_modifier(Modifier::DIM),
        ),
    ]
}

fn draw_status(f: &mut ratatui::Frame, app: &App, chrome: &Chrome, th: Theme, area: Rect) {
    let sep = Span::styled(" │ ", Style::default().fg(th.muted).bg(th.surface));
    // 目录和模型名不再重复：欢迎页已经写过一次，挂在输入框下面只是噪音。
    // 状态行只留**运行时事实**——上下文用量、等待/错误、yolo、滚动、goal、断线。
    let mut spans: Vec<Span> = Vec::new();
    let add_sep = |spans: &mut Vec<Span<'static>>| {
        if !spans.is_empty() {
            spans.push(sep.clone());
        }
    };
    if app.len() > 1 {
        add_sep(&mut spans);
        spans.push(Span::styled(
            format!("tab {}/{} · alt+[/]", app.active_index() + 1, app.len()),
            Style::default().fg(th.accent).bg(th.surface),
        ));
    }
    if let Some(tab) = app.active_tab() {
        let s = tab.pane().status();
        if let Some(pct) = s.context_pct() {
            let hot = pct >= s.compact_threshold();
            add_sep(&mut spans);
            spans.push(Span::styled(
                format!(
                    "{:.0}% ctx  {}/{} ",
                    pct,
                    crate::pane::format_tokens(s.context_tokens),
                    crate::pane::format_tokens(s.context_window)
                ),
                Style::default()
                    .fg(if hot { th.warn } else { th.muted })
                    .bg(th.surface)
                    .add_modifier(if hot {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ));
            let [filled, empty] = context_gauge_spans(pct, hot, th);
            spans.push(filled);
            spans.push(empty);
        } else if s.context_tokens > 0 {
            add_sep(&mut spans);
            spans.push(Span::styled(
                format!("{} tok", crate::pane::format_tokens(s.context_tokens)),
                th.bar(),
            ));
        }
        match tab.state() {
            TabState::Streaming => {}
            TabState::AwaitingApproval => {
                add_sep(&mut spans);
                spans.push(Span::styled(
                    "awaiting",
                    Style::default().fg(th.warn).bg(th.surface),
                ));
            }
            TabState::Error => {
                add_sep(&mut spans);
                spans.push(Span::styled(
                    "error",
                    Style::default().fg(th.err).bg(th.surface),
                ));
            }
            TabState::Idle => {}
        }
        // Always-approve used to sit in the composer's title; the mode goes
        // on the line under the prompt.
        if tab.yolo {
            add_sep(&mut spans);
            spans.push(Span::styled(
                "⏵⏵ yolo on",
                Style::default().fg(th.warn).bg(th.surface),
            ));
        }
        // The frame's title used to say "scrolled"; without the frame the
        // status line says it, with the key that comes back down.
        if !tab.pane().is_following() && !chrome.view.frame {
            add_sep(&mut spans);
            spans.push(Span::styled(
                "scrolled · ctrl+end",
                Style::default().fg(th.warn).bg(th.surface),
            ));
        }
    }
    // goal 在跑：这是**长跑**，状态行上必须有它的位置——否则用户只看到一串
    // "● running"，分不清"在答这一句"和"在为一件大事跑第 7 轮"。轮次来自循环
    // 自己打的 `[Goal round N]`，目标本身在转录里（用户那句 `/goal …`）。
    if let Some(goal) = app.goal() {
        add_sep(&mut spans);
        spans.push(Span::styled(
            if goal.round > 0 {
                format!("◆ goal · round {}", goal.round)
            } else {
                "◆ goal".to_string()
            },
            Style::default().fg(th.accent).bg(th.surface),
        ));
    }
    if !app.is_connected() {
        add_sep(&mut spans);
        spans.push(Span::styled(
            "disconnected",
            Style::default().fg(th.err).bg(th.surface),
        ));
    }
    // 空状态行是一条完全的空白行；有内容时留一列左缘，和输入框对齐。
    if !spans.is_empty() {
        spans.insert(0, Span::styled(" ", th.bar()));
    }

    // Right-aligned runtime facts (cache hit rate, vim mode, non-default theme),
    // rendered only when there is clean breathing room without crowding left facts.
    let mut right: Vec<Span<'static>> = Vec::new();
    let add_rsep = |r: &mut Vec<Span<'static>>| {
        if !r.is_empty() {
            r.push(sep.clone());
        }
    };
    if let Some(tab) = app.active_tab() {
        let s = tab.pane().status();
        if s.cache_read > 0 && s.cache_hit_pct >= 1.0 {
            add_rsep(&mut right);
            right.push(Span::styled(
                format!("✦ cache {:.0}%", s.cache_hit_pct),
                Style::default().fg(th.ok).bg(th.surface),
            ));
        }
    }
    if chrome.vim {
        add_rsep(&mut right);
        right.push(Span::styled(
            "VIM",
            Style::default()
                .fg(th.accent)
                .bg(th.surface)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if !chrome.theme.is_empty() && chrome.theme != "night" {
        add_rsep(&mut right);
        right.push(Span::styled(
            format!("◈ {}", chrome.theme),
            Style::default().fg(th.muted).bg(th.surface),
        ));
    }
    if !right.is_empty() {
        right.push(Span::styled(" ", th.bar()));
        let left_w: usize = spans.iter().map(Span::width).sum();
        let right_w: usize = right.iter().map(Span::width).sum();
        let total_w = area.width as usize;
        if left_w + 2 + right_w <= total_w {
            spans.push(Span::styled(
                " ".repeat(total_w - left_w - right_w),
                th.bar(),
            ));
            spans.extend(right);
        }
    }

    f.render_widget(Paragraph::new(Line::from(spans)).style(th.bar()), area);
}

fn draw_tasks(f: &mut ratatui::Frame, app: &App, chrome: &Chrome, th: Theme, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(rounded())
        .border_style(if chrome.focus == Focus::Tasks {
            Style::default().fg(th.border_focus)
        } else {
            Style::default().fg(th.border)
        })
        .title(Span::styled(" subagents · ⏎ open · x stop ", th.accent()))
        .style(th.text());
    let inner = block.inner(area);
    f.render_widget(block, area);
    if !app
        .subagents()
        .iter()
        .any(|s| app.active_tab().is_some_and(|t| t.session == s.session))
    {
        f.render_widget(
            Paragraph::new("no subagents yet\n\nRunWorkflow / Task\nspawns children here")
                .style(th.muted()),
            inner,
        );
        return;
    }
    let items: Vec<ListItem> = app
        .subagent_tree()
        .iter()
        .map(|node| {
            let s = node.agent;
            // 面板与底部条带**同源**：顺序、编号、缩进全是同一份，两处才不会各说各话。
            let line = format!(
                "{} {}{}  {}  {}",
                s.status.bullet(),
                node.indent(),
                node.headline(),
                s.activity,
                s.elapsed_label()
            );
            ListItem::new(Span::styled(
                line,
                match s.status {
                    SubagentStatus::Running => th.accent(),
                    SubagentStatus::Done => th.ok(),
                    SubagentStatus::Failed => th.err(),
                },
            ))
        })
        .collect();
    let mut list_state = ratatui::widgets::ListState::default();
    if !items.is_empty() {
        let sel = chrome
            .subagent_sel
            .unwrap_or(0)
            .min(items.len().saturating_sub(1));
        list_state.select(Some(sel));
    }
    let list = List::new(items)
        .highlight_symbol("▸ ")
        .highlight_style(Style::default().bg(th.surface).add_modifier(Modifier::BOLD));
    f.render_stateful_widget(list, inner, &mut list_state);
}

fn draw_subagent_frame(
    f: &mut ratatui::Frame,
    app: &App,
    chrome: &Chrome,
    th: Theme,
    area: Rect,
    id: u64,
) {
    // 标题里的编号要和条带上那一行**一模一样**，所以走同一棵树：按 id 直接翻记录
    // 拿到的是全局编号，用户在这个框里看到的就会是另一个名字。
    let tree = app.subagent_tree();
    let sa = tree.iter().find(|node| node.agent.id == id);
    let title = match sa {
        Some(node) => {
            let s = node.agent;
            format!(
                " {}  {}  ·  {}  ·  {}  [✗] ",
                s.status.bullet(),
                node.headline(),
                s.activity,
                s.elapsed_label()
            )
        }
        None => " agent  [✗] ".into(),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(rounded())
        .border_style(Style::default().fg(th.border_focus))
        .title(Span::styled(title, th.accent_bold()))
        .style(th.text());
    let inner = block.inner(area);
    f.render_widget(block, area);
    // Structured children (protocol 10) have a pane of their own: draw it with
    // the transcript renderer, so tool calls are cards and edits show diffs,
    // exactly as in the main view. `viewing_scroll` counts display rows up
    // from the newest one.
    if let Some(node) = sa
        && node.agent.pane.visible_count() > 0
    {
        let pane = &node.agent.pane;
        let mode = chrome.transcript;
        let pending = pane.pending().filter(|row| shown_in(mode, row.kind));
        let visible: Vec<&Row> = pane
            .rows()
            .iter()
            .filter(|r| shown_in(mode, r.kind))
            .chain(pending.as_ref())
            .collect();
        let opts = ViewOptions {
            streaming: node.agent.status == SubagentStatus::Running,
            raw: chrome.raw_markdown,
            mode,
            prefs: chrome.view,
        };
        let width = inner.width.max(8) as usize;
        let laid = viewport_rows(
            th,
            &visible,
            width,
            inner.height as usize,
            Start::FromEnd(chrome.viewing_scroll),
            &opts,
        );
        f.render_widget(Paragraph::new(laid.rows), inner);
        return;
    }
    let body = sa
        .map(|node| node.agent.transcript.as_str())
        .unwrap_or("(no transcript yet)");
    // Wrapped and sliced by the same pure helper the transcript uses, with a
    // scroll offset of its own. It used to lean on `Paragraph`'s own wrapping
    // and have no offset at all, which is the transcript's bug again: the top of
    // the frame was drawn and everything past `area.height` was discarded, so a
    // long child report could not be read to the end.
    let rows = transcript::wrap_body(body, inner.width as usize);
    let height = inner.height as usize;
    let offset = chrome
        .viewing_scroll
        .min(rows.len().saturating_sub(height.min(rows.len())));
    let end = rows.len() - offset;
    let start = end.saturating_sub(height);
    let view: Vec<Line> = rows[start..end]
        .iter()
        .map(|r| Line::from(Span::styled(r.clone(), th.text())))
        .collect();
    f.render_widget(Paragraph::new(view), inner);
}

/// Render a `key action · key action` footer with bold keycaps and muted verbs.
fn styled_footer_line(footer: &str, th: Theme) -> Line<'static> {
    let key_style = Style::default()
        .fg(th.text)
        .bg(th.surface)
        .add_modifier(Modifier::BOLD);
    let muted = Style::default().fg(th.muted).bg(th.surface);
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (i, part) in footer.split(" · ").enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", muted));
        }
        if let Some((keys, verb)) = part.rsplit_once(' ') {
            spans.push(Span::styled(keys.to_string(), key_style));
            spans.push(Span::styled(format!(" {verb}"), muted));
        } else {
            spans.push(Span::styled(part.to_string(), key_style));
        }
    }
    Line::from(spans)
}

fn modal(f: &mut ratatui::Frame, th: Theme, title: &str, width: u16, height: u16) -> Rect {
    let area = f.area();
    let w = width.min(area.width.saturating_sub(4).max(area.width.min(10)));
    let h = height.min(area.height.saturating_sub(4).max(area.height.min(5)));
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    let r = Rect {
        x,
        y,
        width: w,
        height: h,
    };
    // Subtle dim scrim outside the modal for visual depth without painting an
    // opaque background over the user's terminal.
    let buf = f.buffer_mut();
    for row in area.top()..area.bottom() {
        for col in area.left()..area.right() {
            if col < r.left() || col >= r.right() || row < r.top() || row >= r.bottom() {
                let cell = &mut buf[(col, row)];
                cell.modifier.insert(Modifier::DIM);
            }
        }
    }
    f.render_widget(Clear, r);
    f.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_set(rounded())
            .border_style(Style::default().fg(th.border_focus))
            .title(Span::styled(format!(" {title} "), th.accent_bold()))
            .style(Style::default().bg(th.surface).fg(th.text)),
        r,
    );
    r
}

/// Rows to draw for a picker of `height` rows, centred on the highlight.
///
/// Returns `(first_index_in_visible, slice)`. Windowing is not cosmetic: the
/// slash menu drew 16 entries into 10 rows and simply stopped, so
/// `/always-approve`, `/effort` and `/quit` could be reached by typing but
/// **never by arrow key**, and the highlight could sit on a row that was not
/// on screen.
fn picker_window<'a>(
    items: &'a [PickItem],
    vis: &[usize],
    sel: usize,
    height: usize,
) -> (usize, Vec<&'a PickItem>) {
    if height == 0 {
        return (0, Vec::new());
    }
    let start = sel
        .saturating_sub(height / 2)
        .min(vis.len().saturating_sub(height));
    let rows = vis
        .iter()
        .skip(start)
        .take(height)
        .map(|i| &items[*i])
        .collect();
    (start, rows)
}

/// Draw a picker.
///
/// Two geometries, deliberately: the slash menu hangs directly above the
/// composer it is completing, everything else is a centred modal. That is a
/// difference in *where the list belongs*, not in how it behaves — moving,
/// filtering and committing are one implementation now.
fn draw_picker(
    f: &mut ratatui::Frame,
    th: Theme,
    picker: &Picker,
    action: PickAction,
    composer: Rect,
) {
    let vis = picker.visible();
    let anchored = action == PickAction::RunSlash;

    // The slash menu sizes to its list (it hangs over the transcript); a modal
    // has a fixed frame. Both then get the same windowing treatment.
    let (area, inner) = if anchored {
        let h = (vis.len().max(1) as u16 + 3).min(12).min(composer.y);
        let area = Rect {
            x: composer.x,
            y: composer.y.saturating_sub(h),
            width: composer.width.min(56),
            height: h,
        };
        f.render_widget(Clear, area);
        f.render_widget(
            Block::default()
                .borders(Borders::ALL)
                .border_set(rounded())
                .border_style(Style::default().fg(th.border_focus))
                .style(Style::default().bg(th.surface).fg(th.text)),
            area,
        );
        (
            area,
            Rect {
                x: area.x + 1,
                y: area.y + 1,
                width: area.width.saturating_sub(2),
                height: area.height.saturating_sub(2),
            },
        )
    } else {
        let (width, height) = if action == PickAction::ResumeSession {
            (96, (vis.len().max(1) as u16 * 2 + 4).min(20))
        } else {
            (90, 14)
        };
        let r = modal(f, th, &picker.title, width, height);
        (
            r,
            Rect {
                x: r.x + 2,
                y: r.y + 1,
                width: r.width.saturating_sub(4),
                height: r.height.saturating_sub(2),
            },
        )
    };

    let mut lines: Vec<Line> = Vec::new();
    // The query line only earns its row where the query is the picker's own
    // (a modal). The slash menu's query *is* the composer text, drawn in the
    // composer directly below — echoing it here would be a second copy that can
    // disagree with it.
    if action == PickAction::SetSwarm {
        lines.push(Line::from(Span::styled(
            "  Type or paste a number to edit the selected setting",
            th.muted(),
        )));
    } else if !anchored {
        let query_str = format!("  {}_", picker.query);
        let count_str = format!("{}/{}", vis.len(), picker.items.len());
        let left_w = unicode_width::UnicodeWidthStr::width(query_str.as_str());
        let right_w = count_str.len();
        let avail = inner.width as usize;
        if left_w + 2 + right_w <= avail {
            lines.push(Line::from(vec![
                Span::styled(query_str, th.accent()),
                Span::styled(
                    " ".repeat(avail - left_w - right_w),
                    Style::default().bg(th.surface),
                ),
                Span::styled(count_str, Style::default().fg(th.muted).bg(th.surface)),
            ]));
        } else {
            lines.push(Line::from(Span::styled(query_str, th.accent())));
        }
    }
    if vis.is_empty() {
        lines.push(Line::from(Span::styled("  nothing matches", th.muted())));
    }
    let footer = if action == PickAction::SetModel {
        "↑↓ select · Enter use · Ctrl+E edit · Ctrl+D delete · Esc close"
    } else if action == PickAction::ManagePool {
        "↑↓ select · Enter use · Ctrl+N new · Ctrl+E edit · Ctrl+R rotate · Ctrl+D delete · Esc close"
    } else if action == PickAction::SetSwarm {
        "↑↓ / Tab select · Enter edit · Esc close"
    } else if action == PickAction::EditQueued {
        "Enter edit · Del cancel · Ctrl+R resume · Esc close"
    } else if anchored {
        "Tab complete · ↑↓ select · Enter run · Esc close"
    } else {
        "↑↓ / Tab select · Enter confirm · Esc cancel"
    };
    let row_height = if action == PickAction::ResumeSession {
        2
    } else {
        1
    };
    let body_h = inner.height.saturating_sub(lines.len() as u16 + 1) as usize / row_height;
    let (_, rows) = picker_window(&picker.items, &vis, picker.sel, body_h);
    for (n, item) in rows.iter().enumerate() {
        let i = picker
            .sel
            .saturating_sub(body_h / 2)
            .min(vis.len().saturating_sub(body_h))
            + n;
        let on = i == picker.sel;
        let mark = if on { "▌ " } else { "  " };
        let st = if on { th.accent_bold() } else { th.text() };
        if action == PickAction::ResumeSession {
            lines.push(Line::from(vec![
                Span::styled(mark, th.accent()),
                Span::styled(item.label.clone(), st),
            ]));
            lines.push(Line::from(Span::styled(
                format!("  {}", item.hint),
                th.muted(),
            )));
            continue;
        }
        let text = if item.hint.is_empty() {
            format!("{:<26}", item.label)
        } else {
            format!("{:<26} {}", item.label, item.hint)
        };
        lines.push(Line::from(vec![
            Span::styled(mark, th.accent()),
            Span::styled(text, st),
        ]));
    }
    f.render_widget(Paragraph::new(lines), inner);
    if inner.height > 0 {
        f.render_widget(
            Paragraph::new(styled_footer_line(footer, th)),
            Rect {
                y: inner.bottom() - 1,
                height: 1,
                ..inner
            },
        );
    }
    let _ = area;
}

fn draw_help(f: &mut ratatui::Frame, th: Theme) {
    let r = modal(f, th, "shortcuts", 90, 27);
    let inner = Rect {
        x: r.x + 2,
        y: r.y + 1,
        width: r.width.saturating_sub(4),
        height: r.height.saturating_sub(2),
    };
    let body = "\
  enter            send (queue while running)
  tab              complete command / switch focus\n  ctrl+l           queued messages: edit / cancel
  /                slash command menu
  ctrl+p  /  ?     command palette
  ctrl+b / ctrl+m model picker
  ctrl+g           tasks pane (subagents)
  ctrl+t           new session (embedded: reset current)
  ctrl+n twice     reset session
  ctrl+w           close session
  ctrl+x / ctrl+.  shortcuts
  shift+tab        next effort level
  ctrl+enter      send all queued together
  shift+enter     interject draft or queue head
  ctrl+home        oldest transcript row
  ctrl+end         newest transcript row
  ctrl+v / cmd+v   paste
  model picker: ctrl+e edit · ctrl+d delete
  ctrl+o           expand / collapse tool output
  ctrl+c           cancel turn / clear draft
  ctrl+q           quit (press twice)
  esc esc          stop current task (within 1 second)
  enter on block   open subagent transcript
  q / esc          close subagent view
  click link       open website or local file
  r                toggle raw / formatted markdown";
    f.render_widget(Paragraph::new(body).style(th.text()), inner);
}

pub fn slash_matches(input: &str) -> Vec<(&'static str, &'static str)> {
    let q = input.to_ascii_lowercase();
    SLASH
        .iter()
        .copied()
        .filter(|(c, _)| q.is_empty() || c.starts_with(&q) || c.contains(q.trim_start_matches('/')))
        .collect()
}

pub fn palette_matches(filter: &str) -> Vec<(usize, &'static str, &'static str, &'static str)> {
    let q = filter.to_ascii_lowercase();
    PALETTE
        .iter()
        .enumerate()
        .filter(|(_, (name, _, _))| q.is_empty() || name.to_ascii_lowercase().contains(&q))
        .map(|(i, (n, k, id))| (i, *n, *k, *id))
        .collect()
}

#[cfg(test)]
mod tests {
    /// A row that is nothing but the composer's horizontal rule.
    fn is_rule(r: &str) -> bool {
        let t = r.trim();
        !t.is_empty() && t.chars().all(|c| c == '─')
    }

    /// Row of the composer's top rule: a full rule with the `›` prompt under
    /// it. The last such pair, since prompts in the transcript also start
    /// with `›` (but never sit under a rule).
    fn composer_top(rows: &[String]) -> Option<usize> {
        (0..rows.len().saturating_sub(1))
            .rev()
            .find(|&i| is_rule(&rows[i]) && rows[i + 1].trim_start().starts_with('›'))
    }

    use super::*;
    use crate::transcript::rows_of;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    /// 标识用到的象限/半块字符，用来在整屏文本里认出"这一格属于标识"。
    const LOGO_GLYPHS: &str = "▘▝▖▗▚▞▛▜▙▟▌▐▀▄█";

    #[test]
    fn slash_completion_keeps_a_visible_composer_caret() {
        let mut app = App::new();
        app.open_tab(1, "test");
        app.pane_for(1).unwrap().insert_str("/eff");
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        chrome.overlay = Overlay::Pick {
            picker: Picker::new("commands", vec![], "/eff"),
            action: PickAction::RunSlash,
        };
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| draw(f, &mut app, &mut chrome)).unwrap();
        assert_eq!(
            term.get_cursor_position().unwrap().x,
            7,
            "command caret must follow the draft"
        );
    }

    #[test]
    fn the_welcome_directory_shortens_the_home_prefix() {
        // 显示为 `~/projects`，不是整条 `/Users/…`。
        assert_eq!(
            shorten_home("/Users/a/projects", Some("/Users/a")),
            "~/projects"
        );
        assert_eq!(shorten_home("/Users/a", Some("/Users/a")), "~");
        assert_eq!(shorten_home("/opt/x", Some("/Users/a")), "/opt/x");
        assert_eq!(shorten_home("/Users/a/x", Some("")), "/Users/a/x");
        assert_eq!(shorten_home("/Users/a/x", None), "/Users/a/x");
    }

    #[test]
    fn welcome_shows_purple_logo_beside_title_and_leaves_composer_clear() {
        let mut app = App::new();
        app.open_tab(1, "welcome");
        let mut chrome = Chrome::new("/workspace/Modu".into(), "model".into());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app, &mut chrome)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut colors = std::collections::HashSet::new();
        // 标识列：1 列消息边距 + 2 列缩进，宽 9；3 行与右侧文字等高。
        let (logo_left, logo_right) = (3u16, 3 + crate::logo::WIDTH);
        for y in 1..1 + crate::logo::HEIGHT {
            assert!(
                (logo_left..logo_right).any(|x| LOGO_GLYPHS.contains(buffer[(x, y)].symbol())),
                "logo row {y}"
            );
            for x in logo_left..logo_right {
                let cell = &buffer[(x, y)];
                // 画了半块的格子，墨必须是真颜色。`Reset` 不算颜色——它在**前景**位置
                // 是终端的默认字色（浅色），拿它当"空"就会把每个台阶顶点亮一块。这条
                // 断言原来只挑 `Rgb` 看，于是 Reset 一路溜到了屏幕上。
                if cell.symbol() != " " {
                    assert!(
                        matches!(cell.fg, Color::Rgb(..)),
                        "({x},{y}) inked with {:?}",
                        cell.fg
                    );
                }
                // 空格子（缩进、鏤空）不参与配色判断：它们的 fg 是段落默认字色。
                if cell.symbol() != " " {
                    for color in [cell.fg, cell.bg] {
                        if let Color::Rgb(r, g, b) = color {
                            if color != Theme::NIGHT.bg {
                                assert!(
                                    r > g && b > g,
                                    "purple gradient at ({x},{y}) {:?}: {color:?}",
                                    cell.symbol()
                                );
                                colors.insert((r, g, b));
                            }
                        }
                    }
                }
            }
        }
        assert!(colors.len() > 10, "logo needs a gradient");
        // 锁排：名字/版本、模型/档位、目录，标识与文字并排。
        // 标语和快捷键清单一并去掉，`/help` 仍是键位的家。
        let rows = screen(&mut app, &mut chrome, 80, 24);
        assert!(
            rows[1..4].iter().any(|r| r.contains("Modu AI Harness")),
            "the title shares a row with the logo:\n{}",
            rows.join("\n")
        );
        let joined = rows.join("\n");
        for gone in [
            "Ultra-high performance",
            "A general-purpose foundation",
            "slash commands",
            "type a message to start",
        ] {
            assert!(
                !joined.contains(gone),
                "{gone:?} 不该再出现在欢迎页:\n{joined}"
            );
        }
        assert!(
            !joined.contains("ask anything"),
            "空输入框不写提示语:\n{joined}"
        );
        assert!(
            rows[19..]
                .iter()
                .all(|r| !r.chars().any(|c| LOGO_GLYPHS.contains(c)))
        );

        // 发消息后标识仍留在上方：`push_banner` 把它排进消息区，随对话滚走。
        let mut app = App::new();
        app.open_tab(1, "welcome");
        {
            let pane = app.active_tab_mut().unwrap().pane_mut();
            assert!(pane.push_banner("/workspace/Modu", "model", "high"));
            pane.begin_turn();
            pane.push_line("› hello from the conversation");
            pane.push_line("");
        }
        let rows = screen(&mut app, &mut chrome, 80, 24);
        assert!(
            rows.iter()
                .any(|r| r.chars().any(|c| LOGO_GLYPHS.contains(c))),
            "first prompt must keep the banner:\n{}",
            rows.join("\n")
        );
        assert!(
            rows[1..4].iter().any(|r| r.contains("Modu AI Harness")),
            "the banner sits at the top:\n{}",
            rows.join("\n")
        );
        let prompt_row = rows
            .iter()
            .position(|r| r.contains("hello from the conversation"))
            .expect("prompt");
        assert!(
            prompt_row < 16,
            "the first prompt grows down from the banner, not up from the composer: {prompt_row}\n{}",
            rows.join("\n")
        );
        assert!(
            rows.iter()
                .any(|r| r.contains("hello from the conversation"))
        );

        // 没有横幅的会话（例如恢复的历史）不凭空补一块标识。
        let mut app = App::new();
        app.open_tab(1, "welcome");
        app.active_tab_mut()
            .unwrap()
            .pane_mut()
            .push_line("hello from the conversation");
        let rows = screen(&mut app, &mut chrome, 80, 24);
        assert!(
            rows.iter()
                .all(|r| !r.chars().any(|c| LOGO_GLYPHS.contains(c))),
            "content alone must not bring the banner back:\n{}",
            rows.join("\n")
        );
    }

    #[test]
    fn welcome_stacks_logo_in_narrow_windows_and_falls_back_when_it_cannot_fit() {
        let mut app = App::new();
        app.open_tab(1, "welcome");
        let mut chrome = Chrome::new("/workspace/中文目录".into(), "model".into());
        let logo_end = 1 + crate::logo::HEIGHT as usize;
        let rows = screen(&mut app, &mut chrome, 38, 30);
        assert!(
            rows[1..logo_end]
                .iter()
                .all(|r| r.chars().any(|c| LOGO_GLYPHS.contains(c)))
        );
        // 38 列放得下标识（11 格 + 缩进）但放不下并排的文字块，于是堆叠：
        // 标识 4 行、空一行、文字块从第 6 行开始。
        assert!(
            rows[logo_end + 1].contains("Modu AI Harness"),
            "{:?}",
            rows[logo_end + 1]
        );
        for (width, height) in [(12, 30), (80, 10), (1, 1), (0, 0)] {
            let rows = screen(&mut app, &mut chrome, width, height);
            assert!(
                rows.iter()
                    .all(|r| !r.chars().any(|c| LOGO_GLYPHS.contains(c))),
                "{width}×{height} 放不下标识时不该画它:\n{}",
                rows.join("\n")
            );
            if width >= 24 && height >= 12 {
                assert!(rows.iter().any(|r| r.contains("Modu AI Harness")));
            }
        }
        // 24 列：标识（11 格 + 2 格缩进 + 边距）放得下，文字堆在下面。
        let rows = screen(&mut app, &mut chrome, 24, 30);
        assert!(
            rows[1..logo_end]
                .iter()
                .all(|r| r.chars().any(|c| LOGO_GLYPHS.contains(c)))
        );
    }

    #[test]
    fn the_welcome_screen_reports_the_build_version_in_every_layout() {
        // Three layouts, one version. Hand-written per layout, the stacked one
        // is exactly the copy nobody looks at — and the one still printing the
        // number it was written with while the other two moved on.
        let mut app = App::new();
        app.open_tab(1, "welcome");
        let mut chrome = Chrome::new("/w".into(), "model".into());
        let v = format!("v{VERSION}");

        for (width, height, layout) in [
            (120, 24, "logo beside"),
            (40, 30, "logo above"),
            (80, 10, "text only"),
        ] {
            let rows = screen(&mut app, &mut chrome, width, height);
            let screen = rows.join("\n");
            // **At the end of a line**, not merely somewhere on the screen: a
            // version followed by anything else reads as part of the wordmark
            // rather than as a fact about the build. In the beside layout that
            // line also carries the logo, which is why this asks about the end
            // of the row and not the whole of it.
            assert!(
                rows.iter().any(|r| r.trim_end().ends_with(&v)),
                "{layout} welcome must end a line with the version:\n{screen}"
            );
        }
    }

    #[test]
    fn the_lockup_stacks_rather_than_squeezing_the_model_line() {
        // 并排的门槛由**文字块本身**量出来：模型名加档位那一行放不下时，
        // 宁可把文字块堆到标识下面，也不把它挤成两句。
        let mut app = App::new();
        app.open_tab(1, "welcome");
        let mut chrome = Chrome::new("/w".into(), "test-model".into());
        let head = welcome_head(
            Theme::NIGHT,
            "/w",
            &chrome.model_label,
            chrome.effort.as_str(),
        );
        let head_w = head.iter().map(line_cells).max().unwrap_or(0);

        // 欢迎页和消息区都留一列外边距，所以"并排"的门槛比锁排本身宽 2 列。
        let fits = 2 + crate::logo::WIDTH as usize + 3 + head_w + 2;
        assert!(
            fits < u16::MAX as usize,
            "the lockup must be reachable at some width"
        );

        let logo_end = 1 + crate::logo::HEIGHT as usize;
        let rows = screen(&mut app, &mut chrome, fits as u16, 24);
        assert!(
            rows[1..logo_end]
                .iter()
                .any(|r| r.contains("Modu AI Harness")),
            "at exactly {fits} columns the title is still beside the logo:\n{}",
            rows.join("\n")
        );

        let rows = screen(&mut app, &mut chrome, (fits - 1) as u16, 24);
        let screen = rows.join("\n");
        assert!(
            rows[1..logo_end]
                .iter()
                .all(|r| !r.contains("Modu AI Harness")),
            "one column short, the title must leave the logo's rows:\n{screen}"
        );
        // …and the model line is whole under the logo, not re-wrapped.
        let model_line = format!("{} with {} effort", "test-model", "high");
        assert!(
            rows.iter().any(|r| r.contains(&model_line)),
            "locked line split: {model_line:?}\n{screen}"
        );
    }

    /// Render one frame and return the screen as text lines.
    ///
    /// `TestBackend` needs no feature or extra dependency — ratatui re-exports it
    /// unconditionally — so the whole transcript path is drivable without a
    /// terminal. Nothing did this before, which is how the scroll bug survived
    /// a full test suite.
    fn screen(app: &mut App, chrome: &mut Chrome, width: u16, height: u16) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        term.draw(|f| draw(f, app, chrome)).expect("draw");
        let buf = term.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buf.cell((x, y)).map_or(" ", |c| c.symbol()))
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn the_frame_leaves_the_windows_own_background_alone() {
        // 底座不许自己刷底色：只有"面板"（输入框、状态行、块）才允许自带底色，
        // 其余格子必须保持 Reset —— 那才是"用终端自带的背景色"。
        let mut app = App::new();
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        app.open_tab(1, "session 1");
        let (w, h) = (80u16, 24u16);
        let mut term = Terminal::new(TestBackend::new(w, h)).expect("test terminal");
        term.draw(|f| draw(f, &mut app, &mut chrome)).expect("draw");
        let buf = term.backend().buffer();
        let painted = (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .filter(|(x, y)| {
                buf.cell((*x, *y))
                    .is_some_and(|c| c.bg != ratatui::style::Color::Reset)
            })
            .count();
        let total = (w as usize) * (h as usize);
        assert!(
            painted * 2 < total,
            "{painted} of {total} cells carry a background of ours — the window is being painted, \
             not left to the terminal"
        );
    }

    #[test]
    fn the_todo_strip_shows_stable_marks_above_the_composer() {
        // 用户的三条要求合起来验一次：清单显示在输入框上方（子代理条带之上），
        // 待执行是空心圈、正在执行是实心点、已完成是 ✓，且条目文字跟在记号后面。
        let mut app = App::new();
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        app.open_tab(1, "session 1");
        app.ingest_delta(
            1,
            "Todo list (1/3 done)\n  1. [x] 读渲染路径\n  2. [▶] 改条带布局\n  3. [ ] 补测试\n",
        );
        app.ingest_delta(1, "[subagent #1 started | worker]\n");
        // 回合在跑：动态状态由 activity bar 表达，清单记号本身保持稳定。
        app.set_state(1, TabState::Streaming);
        assert_eq!(
            app.todos(1).map(Vec::len),
            Some(3),
            "the streamed plan must land in the strip's state"
        );

        let rows = screen(&mut app, &mut chrome, 100, 30);
        let joined = rows.join("\n");
        // TestBackend 里一个汉字占一格、后面跟一个空格格，所以按内容找行时要
        // 先把空格去掉，否则 `补测试` 会以 `补 测 试` 的样子存在。
        let flat = |s: &str| s.chars().filter(|c| *c != ' ').collect::<String>();
        let row_of = |needle: &str| {
            rows.iter()
                .find(|r| flat(r).contains(&flat(needle)))
                .unwrap_or_else(|| panic!("{needle}\n{joined}"))
                .clone()
        };
        // 记号列固定 3 格，清单左边是绿色 rail `┃`：先剥掉 rail 再看记号。
        let inner = |r: &str| r.trim_start_matches(['┃', ' ']).to_string();
        let pending = row_of("补测试");
        assert!(
            inner(&pending).starts_with('○'),
            "pending is a hollow circle: {pending}"
        );
        let done = row_of("读渲染路径");
        assert!(inner(&done).starts_with('✓'), "done is a tick: {done}");
        let running = row_of("改条带布局");
        assert!(
            inner(&running).starts_with('●'),
            "in progress is a stable dot: {running}"
        );
        // 按**字符**数列，不是字节列：所有固定记号都占一列，条目文字列必须一致。
        // 第 0 列是 rail，第 2 列是记号，第 3、4 列是间距。
        let step_col = |r: &str| r.chars().position(|c| !"●✓○┃ │".contains(c));
        for row in [&pending, &done, &running] {
            assert_eq!(
                step_col(row),
                Some(5),
                "every step starts at the same column: {row}"
            );
        }
        // 两个面板共用紧凑标题：只保留总完成数，避免层级计数挤压正文。
        assert!(
            rows.iter().any(|r| flat(r).contains(&flat("TODO · 1/3"))),
            "清单框的标题要写进度：\n{joined}"
        );
        assert!(
            rows.iter()
                .any(|r| flat(r).contains(&flat("SUBAGENTS · 0/1"))),
            "子代理框的标题要按层写进度：\n{joined}"
        );
        // 清单在子代理之上、输入框之上：行号顺序即可判定
        let y = |needle: &str| {
            rows.iter()
                .position(|r| flat(r).contains(&flat(needle)))
                .unwrap_or_else(|| panic!("{needle}\n{joined}"))
        };
        // 找输入框的外框而不是找 "prompt" 这个词：回合在跑时活动条的提示行里
        // 也有 "the prompt"（`Tip: …`），按词找会先撞上它。
        let composer = composer_top(&rows).expect("输入框上沿");
        let (todo, agent) = (y("读渲染路径"), y("agent #1"));
        assert!(
            todo < agent,
            "the plan sits above the agents: {todo} vs {agent}"
        );
        assert!(
            agent < composer,
            "both strips sit above the composer: todo={todo} agent={agent} composer={composer}\n{joined}"
        );
    }

    /// 造一个「清单 + 子代理」都在跑的屏，两个面板的用例共用。
    fn app_with_both_panels() -> (App, Chrome) {
        let mut app = App::new();
        let chrome = Chrome::new("/tmp".into(), "test".into());
        app.open_tab(1, "session 1");
        app.ingest_delta(
            1,
            "Todo list (1/2 done)\n  1. [x] 读渲染路径\n  2. [▶] 改条带布局\n",
        );
        app.ingest_delta(1, "[subagent #1 started | worker]\n");
        app.set_state(1, TabState::Streaming);
        (app, chrome)
    }

    #[test]
    fn exactly_one_blank_row_separates_the_two_panels() {
        // 用户要「TODO LIST 和 Subagents 更分开」：两个框各自完整，中间空一行。
        // **只空一行**——多空一行就是白占正文的地方。
        let (mut app, mut chrome) = app_with_both_panels();
        let rows = screen(&mut app, &mut chrome, 100, 30);
        let joined = rows.join("\n");
        let at = |needle: &str| {
            rows.iter()
                .position(|r| r.contains(needle))
                .unwrap_or_else(|| panic!("{needle}\n{joined}"))
        };
        let todo_top = at("┌ TODO ·");
        let todo_bottom = todo_top
            + 1
            + rows[todo_top + 1..]
                .iter()
                .position(|r| r.contains('└'))
                .expect("清单框有下边框");
        let agent_top = at("┌ SUBAGENTS ·");
        assert_eq!(
            agent_top,
            todo_bottom + 2,
            "两框之间恰有一行：todo 下框 {todo_bottom}、agent 上框 {agent_top}\n{joined}"
        );
        assert!(
            rows[todo_bottom + 1].trim().is_empty(),
            "夹在中间的那一行必须是空的：{:?}",
            rows[todo_bottom + 1]
        );
    }

    fn text_of(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn opts_for(mode: TranscriptMode) -> ViewOptions {
        ViewOptions {
            streaming: false,
            raw: false,
            mode,
            prefs: ViewPrefs::default(),
        }
    }

    fn tool_row(id: &str, headline: &str, status: transcript::ToolStatus, preview: &[&str]) -> Row {
        let mut info = transcript::ToolInfo::running(
            id.into(),
            headline.split('(').next().unwrap().into(),
            headline.into(),
        );
        info.status = status;
        info.preview = preview.iter().map(|s| s.to_string()).collect();
        let mut row = Row::new(format!("⚙ {headline}"), LineKind::Tool, 1);
        row.tool = Some(Box::new(info));
        row
    }

    #[test]
    fn a_prompt_is_a_full_width_grey_band_with_a_chevron() {
        let rows = rows_of(&["› 修复滚动闪烁 and make it fast"]);
        let opts = opts_for(TranscriptMode::Compact);
        let lines = layout_block(
            Theme::NIGHT,
            &refs(&rows),
            LineKind::User,
            30,
            false,
            None,
            &opts,
        );
        assert!(
            text_of(&lines[0]).starts_with("› 修复滚动闪烁"),
            "{:?}",
            text_of(&lines[0])
        );
        // Wraps with a two-column hang, still inside the band.
        assert!(text_of(&lines[1]).starts_with("  "));
        for line in &lines[..lines.len() - 1] {
            assert_eq!(cells(&text_of(line)), 30, "the band spans the width");
            assert!(
                line.spans
                    .iter()
                    .all(|s| s.style.bg == Some(Theme::NIGHT.user_band))
            );
        }
        // No `You` label row and no clock by default.
        assert!(!lines.iter().any(|l| text_of(l).contains("You")));
        assert!(
            text_of(lines.last().unwrap()).trim().is_empty(),
            "one spacer after the item"
        );
    }

    #[test]
    fn a_reply_starts_with_a_bullet_and_hangs_two_columns() {
        let rows = rows_of(&["first paragraph", "", "second paragraph"]);
        let opts = opts_for(TranscriptMode::Compact);
        let lines = layout_block(
            Theme::NIGHT,
            &refs(&rows),
            LineKind::Assistant,
            40,
            false,
            Some("12:00:01"),
            &opts,
        );
        assert!(text_of(&lines[0]).starts_with("● first paragraph"));
        assert!(
            !text_of(&lines[0]).contains("12:00:01"),
            "clocks are opt-in"
        );
        assert!(text_of(&lines[2]).starts_with("  second paragraph"));
        assert!(
            !lines.iter().any(|l| text_of(l).contains("Modu")),
            "no speaker label"
        );

        let mut with_clock = opts_for(TranscriptMode::Compact);
        with_clock.prefs.timestamps = true;
        let lines = layout_block(
            Theme::NIGHT,
            &refs(&rows),
            LineKind::Assistant,
            40,
            false,
            Some("12:00:01"),
            &with_clock,
        );
        assert!(text_of(&lines[0]).trim_end().ends_with("12:00:01"));
    }

    #[test]
    fn compact_folds_a_run_of_calls_into_one_line_and_counts_failures() {
        use transcript::ToolStatus::*;
        let rows = vec![
            tool_row("1", "Read(a.rs)", Ok, &["fn a()", "… 40 lines total"]),
            tool_row("2", "Read(b.rs)", Ok, &[]),
            tool_row("3", "Search(kind_style)", Ok, &["ui.rs:1"]),
            tool_row("4", "Bash(cargo test)", Failed, &["FAILED"]),
        ];
        let opts = opts_for(TranscriptMode::Compact);
        let lines = layout_block(
            Theme::NIGHT,
            &refs(&rows),
            LineKind::Tool,
            90,
            false,
            None,
            &opts,
        );
        let first = text_of(&lines[0]);
        assert_eq!(
            first.trim_end(),
            "  Read 2 files, searched for 1 pattern, ran 1 shell command · 1 failed"
        );
        let failed = lines[0]
            .spans
            .iter()
            .find(|s| s.content.contains("failed"))
            .unwrap();
        assert_eq!(failed.style.fg, Some(Theme::NIGHT.err));
        assert_eq!(
            lines.len(),
            2,
            "one line and a spacer: {:?}",
            lines.iter().map(text_of).collect::<Vec<_>>()
        );
    }

    #[test]
    fn expanded_draws_every_call_with_its_own_result_and_cap() {
        // 0.4.13 capped the whole tool block at five rows, so the second call of
        // a run — here the failing test — was hidden behind "… N more lines".
        use transcript::ToolStatus::*;
        let rows = vec![
            tool_row(
                "1",
                "Read(crates/tui/src/ui.rs)",
                Ok,
                &["//! a", "use b;", "… 5337 lines total"],
            ),
            tool_row(
                "2",
                "Bash(cargo test)",
                Failed,
                &[
                    "running 412 tests",
                    "x ... FAILED",
                    "result: FAILED",
                    "more",
                    "… 420 lines total",
                ],
            ),
        ];
        let opts = opts_for(TranscriptMode::Expanded);
        let lines: Vec<String> = layout_block(
            Theme::NIGHT,
            &refs(&rows),
            LineKind::Tool,
            80,
            false,
            None,
            &opts,
        )
        .iter()
        .map(text_of)
        .collect();
        let joined = lines.join("\n");
        assert!(joined.contains("● Read(crates/tui/src/ui.rs)"), "{joined}");
        assert!(joined.contains("  ⎿  Read 5337 lines"), "{joined}");
        assert!(joined.contains("● Bash(cargo test)"), "{joined}");
        assert!(joined.contains("  ⎿  running 412 tests"), "{joined}");
        assert!(joined.contains("     result: FAILED"), "{joined}");
        assert!(
            joined.contains("     … +417 lines (ctrl+o to collapse)"),
            "{joined}"
        );
        assert!(
            !joined.contains("     more"),
            "three result lines by default:\n{joined}"
        );
    }

    #[test]
    fn call_bullets_are_coloured_by_outcome() {
        use transcript::ToolStatus::*;
        let opts = opts_for(TranscriptMode::Expanded);
        for (status, want) in [(Ok, Theme::NIGHT.diff_add), (Failed, Theme::NIGHT.err)] {
            let rows = vec![tool_row("1", "Bash(ls)", status, &["a"])];
            let lines = layout_block(
                Theme::NIGHT,
                &refs(&rows),
                LineKind::Tool,
                40,
                false,
                None,
                &opts,
            );
            assert_eq!(lines[0].spans[0].content, "● ");
            assert_eq!(lines[0].spans[0].style.fg, Some(want));
            assert!(
                lines[0].spans[1]
                    .style
                    .add_modifier
                    .contains(Modifier::BOLD),
                "tool name is bold"
            );
        }
    }

    #[test]
    fn an_edit_is_its_own_item_with_a_numbered_banded_diff() {
        use modu_protocol::{DiffLineView, DiffTag, FileDiffView};
        use transcript::ToolStatus::*;
        let mut edit = tool_row("2", "Edit(src/lib.rs)", Ok, &["replaced 1 place"]);
        edit.tool.as_mut().unwrap().diff = Some(FileDiffView {
            added: 1,
            removed: 1,
            created: false,
            omitted: 0,
            lines: vec![
                DiffLineView {
                    tag: DiffTag::Context,
                    line: 9,
                    text: "fn a() {".into(),
                },
                DiffLineView {
                    tag: DiffTag::Removed,
                    line: 10,
                    text: "    old();".into(),
                },
                DiffLineView {
                    tag: DiffTag::Added,
                    line: 10,
                    text: "    new();".into(),
                },
                DiffLineView {
                    tag: DiffTag::Gap,
                    line: 0,
                    text: String::new(),
                },
                DiffLineView {
                    tag: DiffTag::Context,
                    line: 120,
                    text: "}".into(),
                },
            ],
        });
        let rows = vec![tool_row("1", "Read(src/lib.rs)", Ok, &["x"]), edit];
        let th = Theme::NIGHT;
        let lines = layout_block(
            th,
            &refs(&rows),
            LineKind::Tool,
            60,
            false,
            None,
            &opts_for(TranscriptMode::Compact),
        );
        let texts: Vec<String> = lines.iter().map(text_of).collect();
        let at = |needle: &str| {
            texts
                .iter()
                .position(|t| t.contains(needle))
                .unwrap_or_else(|| panic!("{needle}\n{}", texts.join("\n")))
        };
        assert!(
            texts[0].contains("Read 1 file"),
            "the read before it still folds"
        );
        assert!(texts[at("● Edit(src/lib.rs)")].starts_with("● Edit"));
        assert!(texts[at("Updated src/lib.rs with 1 addition and 1 removal")].starts_with("  ⎿  "));
        let removed = at(" 10 - ");
        let added = at(" 10 + ");
        assert!(removed < added, "removals read before additions");
        assert_eq!(
            lines[removed].spans.last().unwrap().style.bg,
            Some(th.diff_del_bg)
        );
        assert_eq!(
            lines[added].spans.last().unwrap().style.bg,
            Some(th.diff_add_bg)
        );
        assert!(texts[at("...")].trim() == "...", "a gap between hunks");
        assert!(
            texts.iter().any(|t| t.contains("120") && t.contains('}')),
            "line numbers are padded to the widest"
        );
        // Syntax colour on a call.
        assert!(
            lines[added]
                .spans
                .iter()
                .any(|s| s.content == "new" && s.style.fg == Some(th.syn_function))
        );
    }

    #[test]
    fn mcp_calls_read_as_server_dash_tool() {
        use transcript::ToolStatus::*;
        let rows = vec![tool_row(
            "1",
            "mcp__github__search(query: \"modu\")",
            Ok,
            &["3 results"],
        )];
        let lines = layout_block(
            Theme::NIGHT,
            &refs(&rows),
            LineKind::Tool,
            80,
            false,
            None,
            &opts_for(TranscriptMode::Expanded),
        );
        assert_eq!(
            text_of(&lines[0]).trim_end(),
            "● github - search (MCP)(query: \"modu\")"
        );
        let folded = layout_block(
            Theme::NIGHT,
            &refs(&rows),
            LineKind::Tool,
            80,
            false,
            None,
            &opts_for(TranscriptMode::Compact),
        );
        assert_eq!(text_of(&folded[0]).trim_end(), "  Called 1 MCP tool");
    }

    #[test]
    fn a_running_run_reads_in_the_present_tense_with_the_live_command_under_it() {
        use transcript::ToolStatus::*;
        let rows = vec![
            tool_row("1", "Read(a.rs)", Ok, &["x"]),
            tool_row("2", "Bash(cargo test -p modu-tui)", Running, &[]),
        ];
        let lines: Vec<String> = layout_block(
            Theme::NIGHT,
            &refs(&rows),
            LineKind::Tool,
            80,
            false,
            None,
            &opts_for(TranscriptMode::Compact),
        )
        .iter()
        .map(text_of)
        .collect();
        assert_eq!(
            lines[0].trim_end(),
            "● Reading 1 file, running 1 shell command…"
        );
        assert_eq!(lines[1].trim_end(), "  ⎿  $ cargo test -p modu-tui");
    }

    #[test]
    fn calls_parsed_from_an_older_servers_text_still_fold() {
        // No structured events: `⚙` lines and `│` previews from the text stream.
        let rows = rows_of(&["⚙ Bash(ls)", "  │ a.txt", "", "⚙ Read(a.txt)", "  │ hello"]);
        let lines: Vec<String> = layout_block(
            Theme::NIGHT,
            &refs(&rows),
            LineKind::Tool,
            80,
            false,
            None,
            &opts_for(TranscriptMode::Compact),
        )
        .iter()
        .map(text_of)
        .collect();
        assert_eq!(lines[0].trim_end(), "  Ran 1 shell command, read 1 file");
        let expanded: Vec<String> = layout_block(
            Theme::NIGHT,
            &refs(&rows),
            LineKind::Tool,
            80,
            false,
            None,
            &opts_for(TranscriptMode::Expanded),
        )
        .iter()
        .map(text_of)
        .collect();
        assert!(
            expanded.iter().any(|l| l.trim_end() == "  ⎿  a.txt"),
            "{expanded:?}"
        );
    }

    #[test]
    fn a_notice_hangs_under_the_elbow() {
        let rows = rows_of(&["[interrupted · queued messages paused; Ctrl+L to review]"]);
        assert_eq!(rows[0].kind, LineKind::Notice);
        let lines = layout_block(
            Theme::NIGHT,
            &refs(&rows),
            LineKind::Notice,
            80,
            false,
            None,
            &opts_for(TranscriptMode::Compact),
        );
        assert_eq!(
            text_of(&lines[0]).trim_end(),
            "  ⎿  Interrupted · queued messages paused; Ctrl+L to review"
        );
    }

    #[test]
    fn the_default_view_keeps_replies_and_folds_calls() {
        let (mut app, mut chrome) = tab_with_two_turns();
        assert_eq!(chrome.transcript, TranscriptMode::Compact);
        let joined = transcript_rows(&mut app, &mut chrome, 90, 30).join("\n");
        assert!(joined.contains("● first answer"), "{joined}");
        assert!(joined.contains("● second answer"), "{joined}");
        assert!(joined.contains("Ran 1 shell command"), "{joined}");
        assert!(joined.contains("Read 1 file"), "{joined}");
        assert!(
            !joined.contains("process output"),
            "outputs stay folded:\n{joined}"
        );
        assert!(
            !joined.contains("tool call"),
            "no 0.4.13 caption:\n{joined}"
        );
        // Ctrl+O view shows the call and its output.
        chrome.transcript = TranscriptMode::Expanded;
        let joined = transcript_rows(&mut app, &mut chrome, 90, 40).join("\n");
        assert!(
            joined.contains("Bash(ls crates)") && joined.contains("⎿  process output"),
            "{joined}"
        );
    }

    #[test]
    fn turn_footers_show_elapsed_time_and_completion_clock() {
        let (mut app, mut chrome) = tab_with_two_turns();
        assert!(
            chrome.view.turn_footer,
            "completion footer is on by default: it is information, not decoration"
        );
        let rows = transcript_rows(&mut app, &mut chrome, 90, 30);
        let joined = rows.join("\n");
        assert_eq!(joined.matches("✻ Worked for").count(), 2, "{joined}");
        assert_eq!(joined.matches("· done ").count(), 2, "{joined}");
        // 完成提示顶到消息区左沿：只有消息区自己的 1 列边距，没有额外的悬挂缩进。
        let footer = rows
            .iter()
            .find(|r| r.contains("✻ Worked for"))
            .expect("footer row");
        assert!(
            footer.starts_with(" ✻ Worked for"),
            "footer must be flush with the transcript margin: {footer:?}"
        );
    }

    #[test]
    fn turn_footer_shows_average_tps_over_model_time() {
        let mut turns = transcript::Turns::default();
        turns.open(1);
        // 墙上 8.4s，但模型只跑了 6s（其余是本地工具时间）：TPS 必须用 6s 做分母。
        turns.close(8_400, 42, 6_000);
        let rows = turn_footers(&turns, None);
        let text: String = rows
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Worked for 8.4s"), "{text}");
        assert!(text.contains("↓ 42 tokens"), "{text}");
        assert!(text.contains("7.0 TPS"), "{text}");
        assert!(
            !text.contains("5.0 TPS"),
            "tool time must not dilute TPS: {text}"
        );
    }

    #[test]
    fn minimal_caption_keeps_the_completion_clock() {
        let stat = transcript::TurnStat {
            id: 1,
            ms: Some(42_000),
            model_ms: Some(30_000),
            completion: 1200,
            finished_at_ms: Some(0),
            closed: true,
        };
        let caption = turn_caption(Some(&stat), 1);
        assert!(caption.contains("42s"), "{caption}");
        assert!(caption.contains("done "), "{caption}");
        assert!(caption.contains("1.2k tokens out"), "{caption}");
        assert!(caption.contains("40.0 TPS"), "{caption}");
    }

    #[test]
    fn tps_is_omitted_when_duration_or_tokens_are_unknown() {
        let mut stat = transcript::TurnStat {
            id: 1,
            ms: Some(42_000),
            model_ms: None,
            completion: 1200,
            finished_at_ms: None,
            closed: true,
        };
        assert!(!turn_caption(Some(&stat), 0).contains("TPS"));
        stat.model_ms = Some(0);
        assert!(!turn_caption(Some(&stat), 0).contains("TPS"));
        stat.model_ms = Some(1_000);
        stat.completion = 0;
        assert!(!turn_caption(Some(&stat), 0).contains("TPS"));
        let mut turns = transcript::Turns::default();
        turns.open(1);
        turns.close(8_400, 42, 0);
        assert!(
            turn_footers(&turns, None)
                .iter()
                .all(|r| !r.text.contains("TPS"))
        );
    }

    #[test]
    fn slow_turns_keep_two_decimal_tps_precision() {
        let stat = transcript::TurnStat {
            id: 1,
            ms: Some(240_000),
            model_ms: Some(120_000),
            completion: 42,
            finished_at_ms: None,
            closed: true,
        };
        assert!(turn_caption(Some(&stat), 0).contains("0.35 TPS"));
    }

    #[test]
    fn completion_clock_is_twelve_hour_minutes() {
        let text = format_done_time(0);
        assert!(text.ends_with(" AM") || text.ends_with(" PM"), "{text}");
        let (hour, rest) = text.split_once(':').expect("hour:minute");
        assert!(hour.parse::<u32>().is_ok(), "{text}");
        assert_eq!(
            rest.len(),
            5,
            "minutes are two digits, seconds omitted: {text}"
        );
        assert!(rest[..2].parse::<u32>().is_ok(), "{text}");
    }

    #[test]
    fn the_status_line_reports_run_codes() {
        let t = std::time::Duration::from_millis(3400);
        let working = activity_lines(
            TabState::Streaming,
            ActivityState::Working,
            Some("⚙ Bash(ls)"),
            2,
            t,
            1500,
        )
        .unwrap();
        assert_eq!(working.mark, '✻');
        assert_eq!(working.verb, "Working");
        assert_eq!(working.stats, "3.4s · ↓ 1.5k tokens · ctrl+c to interrupt");
        let waiting = activity_lines(
            TabState::AwaitingApproval,
            ActivityState::Working,
            None,
            0,
            t,
            0,
        )
        .unwrap();
        assert_eq!(waiting.verb, "Waiting");
        assert_eq!(waiting.stats, "3.4s · approval");
        assert!(activity_lines(TabState::Idle, ActivityState::Working, None, 0, t, 0).is_none());
    }

    /// The sample turn from the 0.4.14 design page: prompt, narration, a read
    /// and a search, an edit with a diff, a failing then passing test run, and
    /// the final reply — driven through the structured tool events.
    fn transcript_style_sample(app: &mut App, finish: bool) {
        use modu_protocol::{DiffLineView, DiffTag, FileDiffView};
        app.open_tab(1, "session 1");
        app.set_state(1, TabState::Streaming);
        let pane = app.active_tab_mut().unwrap().pane_mut();
        pane.begin_turn();
        pane.push_line("› /effort");
        pane.push_line("[/effort — set to high (saved as default for new sessions)]");
        pane.finish_local_turn();
        pane.begin_turn();
        pane.push_line(
            "› 修复 TUI 滚动时颜色闪烁的问题：往上翻的时候同一行一会儿是工具色一会儿是回复色",
        );
        pane.push_line("");
        pane.push_text("我先看一下渲染路径和行分类逻辑。\n");
        pane.tool_started(
            "c1".into(),
            "Read".into(),
            "Read(crates/tui/src/ui.rs)".into(),
        );
        pane.push_text("\n⚙ Read(crates/tui/src/ui.rs)\n");
        pane.tool_started("c2".into(), "Search".into(), "Search(kind_style)".into());
        pane.push_text("\n⚙ Search(kind_style)\n");
        pane.tool_finished(
            "c1",
            true,
            "  │ //! Rendering.\n  │ use ratatui;\n  │ … 5337 lines total\n",
            None,
        );
        pane.push_text("  │ //! Rendering.\n  │ use ratatui;\n  │ … 5337 lines total\n");
        pane.tool_finished(
            "c2",
            true,
            "  │ ui.rs:962: fn kind_style(th: Theme, kind: LineKind)\n",
            None,
        );
        pane.push_text("  │ ui.rs:962: fn kind_style(th: Theme, kind: LineKind)\n\n");
        pane.push_text("找到原因了：分类在可见窗口内重算，窗口起点一变，同一行的类别就跟着变。我把分类移到行进入缓冲时只做一次。\n");
        pane.tool_started(
            "c3".into(),
            "Edit".into(),
            "Edit(crates/tui/src/transcript.rs)".into(),
        );
        pane.push_text("\n⚙ Edit(crates/tui/src/transcript.rs)\n");
        let l = |tag, line, text: &str| DiffLineView {
            tag,
            line,
            text: text.into(),
        };
        pane.tool_finished(
            "c3",
            true,
            "  │ replaced 1 place in crates/tui/src/transcript.rs: 3 lines (+2)\n",
            Some(FileDiffView {
                added: 3,
                removed: 1,
                created: false,
                omitted: 0,
                lines: vec![
                    l(
                        DiffTag::Context,
                        255,
                        "    pub fn classify(&mut self, line: &str) -> LineKind {",
                    ),
                    l(
                        DiffTag::Removed,
                        256,
                        "        let kind = self.kind_of(line);",
                    ),
                    l(
                        DiffTag::Added,
                        256,
                        "        // 入缓冲时分类一次，渲染只读结果",
                    ),
                    l(
                        DiffTag::Added,
                        257,
                        "        let kind = self.kind_of(line);",
                    ),
                    l(
                        DiffTag::Added,
                        258,
                        "        self.seen = self.seen.saturating_add(1);",
                    ),
                    l(DiffTag::Context, 259, "        let t = line.trim_start();"),
                    l(DiffTag::Gap, 0, ""),
                    l(DiffTag::Context, 420, "    \"no fence\" => 42,"),
                ],
            }),
        );
        pane.tool_started(
            "c4".into(),
            "Bash".into(),
            "Bash(cargo test -p modu-tui)".into(),
        );
        if !finish {
            return;
        }
        pane.tool_finished("c4", false, "  │ running 412 tests\n  │ test ui::tests::scroll_keeps_kind ... FAILED\n  │ test result: FAILED. 411 passed; 1 failed\n  │ … 420 lines total\n", None);
        pane.tool_started(
            "c5".into(),
            "Bash".into(),
            "Bash(cargo test -p modu-tui)".into(),
        );
        pane.tool_finished("c5", true, "  │ running 412 tests\n  │ test result: ok. 412 passed; 0 failed\n  │ … 421 lines total\n", None);
        pane.push_text("已修复，`cargo test -p modu-tui` 412 项全部通过。\n\n- **transcript.rs**：新增 `Classifier`，入缓冲时分类\n- **ui.rs**：渲染只读 `kind`，不再按窗口重算\n");
        pane.finish_turn(1000, 1200, 0, 0);
        app.set_state(1, TabState::Idle);
    }

    #[test]
    #[ignore = "出图用：cargo test -p modu-tui --lib dump_transcript_style -- --ignored --nocapture"]
    fn dump_transcript_style() {
        for (label, mode, finish) in [
            ("COMPACT", TranscriptMode::Compact, true),
            ("EXPANDED", TranscriptMode::Expanded, true),
            ("RUNNING", TranscriptMode::Compact, false),
        ] {
            let mut app = App::new();
            let mut chrome = Chrome::new("/Users/dev/projects/modu".into(), "gpt-5.2".into());
            chrome.transcript = mode;
            transcript_style_sample(&mut app, finish);
            println!("===== {label} =====");
            let h = if finish { 46 } else { 30 };
            if let Ok(dir) = std::env::var("MODU_DUMP_HTML") {
                let mut term = Terminal::new(TestBackend::new(100, h)).expect("term");
                term.draw(|f| draw(f, &mut app, &mut chrome)).expect("draw");
                let html = buffer_html(term.backend().buffer());
                std::fs::write(format!("{dir}/{label}.html"), html).expect("write html");
            }
            for row in screen(&mut app, &mut chrome, 100, h) {
                println!("{row}");
            }
        }
    }

    /// The test buffer as coloured HTML, for looking at a frame in a browser.
    fn buffer_html(buf: &ratatui::buffer::Buffer) -> String {
        fn css(c: Color, default: &str) -> String {
            match c {
                Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
                _ => default.to_string(),
            }
        }
        let area = buf.area;
        let mut out = String::from(
            "<html><body style=\"background:#1f2229;margin:0;padding:16px\"><pre style=\"font:14px/1.45 'JetBrains Mono',Menlo,monospace;color:#e4e4e7\">",
        );
        for y in 0..area.height {
            let mut skip = false;
            for x in 0..area.width {
                if skip {
                    skip = false;
                    continue;
                }
                let cell = buf.cell((x, y)).expect("cell");
                let sym = cell.symbol();
                if unicode_width::UnicodeWidthStr::width(sym) == 2 {
                    skip = true;
                }
                let esc = sym.replace('&', "&amp;").replace('<', "&lt;");
                let bold = if cell.modifier.contains(Modifier::BOLD) {
                    "font-weight:bold;"
                } else {
                    ""
                };
                out.push_str(&format!(
                    "<span style=\"color:{};background:{};{bold}\">{esc}</span>",
                    css(cell.fg, "#e4e4e7"),
                    css(cell.bg, "transparent"),
                ));
            }
            out.push('\n');
        }
        out.push_str("</pre></body></html>");
        out
    }

    /// 打一张两个面板都在的对照屏，供肉眼验收（`cargo test -- --ignored --nocapture`）。
    /// 平时 `#[ignore]`，不进常规测试。
    #[test]
    #[ignore = "出图用：cargo test -p modu-tui --lib dump_panels_screen -- --ignored --nocapture"]
    fn dump_panels_screen() {
        let mut app = App::new();
        let mut chrome = Chrome::new("/Users/dev/projects/modu".into(), "test".into());
        app.open_tab(1, "session 1");
        app.ingest_delta(
            1,
            "Todo list (2/5 done)\n  1. [x] 环境与工具可用性检查\n  \
2. [x] Phase 1: 并发派发第一层子代理\n  \
3. [▶] Phase 2: 子代理再派发孙代理\n  \
4. [ ] Phase 3: 汇总收敛并核对证据链\n  \
5. [ ] 输出测试报告（吞吐/时序/层级/失败点）\n",
        );
        for (id, body) in [
            (1, "你是测试工作流第一层子代理 A；核对吞吐与时序"),
            (2, "你是测试工作流第一层子代理 B；验证隔离沙箱"),
            (3, "你是测试工作流第一层子代理 C；核对计算能力"),
            (4, "你是测试工作流第二层子代理 A2（嵌套层级验证者）"),
            (5, "你是子代理 A2-1（第三层嵌套代理）"),
            (6, "你是测试工作流第二层子代理 B2（嵌套层级验证者）"),
        ] {
            let parent = if id >= 4 { " p1" } else { "" };
            app.ingest_delta(
                1,
                &format!("[subagent #{id} started d1{parent} | {body}]\n"),
            );
        }
        app.subagent_mut(1).unwrap().status = crate::subagent::SubagentStatus::Done;
        app.subagent_mut(2).unwrap().status = crate::subagent::SubagentStatus::Done;
        app.subagent_mut(5).unwrap().status = crate::subagent::SubagentStatus::Failed;
        app.set_state(1, TabState::Streaming);
        for row in screen(&mut app, &mut chrome, 100, 24) {
            println!("{row}");
        }
    }

    #[test]
    fn the_panels_never_squeeze_the_composer_out_of_a_short_terminal() {
        // 每个面板多占 2 行边框，预算算术必须「先算含边框的总数再夹」。写成
        // 「先夹内容行、再加 2」的话每一档都超报 2 行，被牺牲的就是输入框。
        // 这里压几个真实会遇到的矮端口；正文区是 `Min(1)`（比所有 `Length` 都硬），
        // 所以溢出时挨饿的一定是这些 `Length` 段，`draw` 不许 panic。
        for (w, h) in [
            (100u16, 12u16),
            (80, 16),
            (40, 14),
            (24, 12),
            (18, 30),
            (1, 1),
        ] {
            let (mut app, mut chrome) = app_with_both_panels();
            let rows = screen(&mut app, &mut chrome, w, h);
            let joined = rows.join("\n");
            if h >= 12 && w >= 24 {
                assert!(
                    composer_top(&rows).is_some(),
                    "{w}×{h} 把输入框挤掉了:\n{joined}"
                );
            }
            // 面板要么完整画出（上框、内容、下框），要么一行都不画——不许留半截残影。
            let box_tops = rows.iter().filter(|r| r.contains("┌ TODO ·")).count();
            assert!(box_tops <= 1, "{w}×{h} 清单框画了不止一次:\n{joined}");
        }
    }

    #[test]
    fn both_panels_use_a_quiet_frame_and_a_green_rail() {
        // 被动信息面板使用中性直角框，绿色只承担左侧状态 rail 的语义。
        let (mut app, mut chrome) = app_with_both_panels();
        let (w, h) = (100u16, 30u16);
        let buf = screen_colored(&mut app, &mut chrome, w, h);
        let th = Theme::NIGHT;
        for label in ["TODO ·", "SUBAGENTS ·"] {
            let y = (0..h)
                .find(|y| row_text(&buf, *y, w).contains(label))
                .unwrap_or_else(|| panic!("{label} 面板没画出来"));
            // 标题行最左边那一格是直角框，内层第一列是绿色 rail。
            let corner = &buf[(0, y)];
            assert_eq!(corner.symbol(), "┌", "{label} 使用直角紧凑框");
            assert_eq!(corner.fg, th.border, "{label} 的框线使用低对比色");
            assert_eq!(buf[(0, y + 1)].symbol(), "┃", "{label} 有绿色状态 rail");
            assert_eq!(buf[(0, y + 1)].fg, th.ok, "{label} 的 rail 是绿色");
        }
    }

    #[test]
    fn a_setting_notice_is_one_line_just_above_the_composer() {
        // 提示是一行字，
        // 不是一块面板：贴着输入框上沿、靠右，占一行，没有框线。
        let mut app = App::new();
        app.open_tab(1, "session 1");
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        chrome.toast("YOLO off");

        let rows = screen(&mut app, &mut chrome, 100, 30);
        let joined = rows.join("\n");
        let row_of = |needle: &str| {
            rows.iter()
                .position(|r| r.contains(needle))
                .unwrap_or_else(|| panic!("{needle} 不在屏幕上：\n{joined}"))
        };
        let notice = row_of("YOLO off");
        // 找输入框的**外框**而不是 "prompt" 这个词：活动条的提示行里也有它。
        let composer = composer_top(&rows).expect("输入框上沿");
        assert_eq!(
            notice + 1,
            composer,
            "提示就是输入框上沿那一行留白：notice={notice} composer={composer}\n{joined}"
        );
        // 一行字：右边对齐到框线里侧，行内没有任何边框字符。
        assert!(
            rows[notice].trim_end().ends_with("YOLO off"),
            "提示靠右：{:?}",
            rows[notice]
        );
        assert!(
            !rows[notice].contains(['╭', '╮', '╰', '╯', '│', '─']),
            "提示不该再画框线：{:?}",
            rows[notice]
        );
        assert!(
            is_rule(&rows[composer]),
            "输入框上沿是一条横线，没有标题：{:?}",
            rows[composer]
        );
        // 不遮挡 prompt 文字：输入框那几行里只该有它自己的内容
        for row in &rows[composer..] {
            assert!(!row.contains("YOLO off"), "提示钻进了输入框：{row:?}");
        }
        // 空闲时左上角不该再出现它
        assert!(
            !rows[..6].iter().any(|r| r.contains("YOLO off")),
            "左上角不该还有提示：\n{joined}"
        );
        for (width, msg, tasks_open) in [
            (40, "已切换模型", false),
            (100, "now using opencode-go-v4.1-flash", true),
            (24, "now using opencode-go-v4.1-flash", false),
            (160, "now using opencode-go-v4.1-flash", false),
        ] {
            chrome.tasks_open = tasks_open;
            chrome.toast(msg);
            let buf = screen_colored(&mut app, &mut chrome, width, 30);
            let texts: Vec<String> = (0..30).map(|y| row_text(&buf, y, width)).collect();
            let composer_y = composer_top(&texts).expect("输入框上沿");
            let notice_y = composer_y - 1;
            assert!(is_rule(&texts[composer_y]));
            assert!(
                !texts[notice_y].contains(['╭', '╮', '╰', '╯']),
                "{width} 列：提示行仍然是字：{:?}",
                texts[notice_y]
            );
            if width >= 40 {
                let flat = |s: &str| s.chars().filter(|c| *c != ' ').collect::<String>();
                assert!(flat(&texts[notice_y]).contains(&flat(msg)));
                // 右侧留一列空隙。中日韩字符在 TestBackend 里占一格再加一格填充，
                // 所以只对纯 ASCII 的提示做列数断言。
                if msg.is_ascii() {
                    assert_eq!(
                        texts[notice_y].trim_end().chars().count(),
                        width as usize - 2,
                        "{width} 列：提示靠右，右边留一列：{:?}",
                        texts[notice_y]
                    );
                }
            }
        }
        for (width, height) in [(1, 1), (4, 12)] {
            screen(&mut app, &mut chrome, width, height);
        }
    }

    #[test]
    fn a_notice_keeps_clear_of_the_activity_line_while_a_turn_runs() {
        // 跑回合时提示让开状态行：落在状态行上方那条留白里，谁也不压谁。
        let mut app = App::new();
        app.open_tab(1, "session 1");
        app.set_state(1, TabState::Streaming);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        chrome.toast("queued 1 · Ctrl+L to edit or cancel");
        let rows = screen(&mut app, &mut chrome, 120, 30);
        let joined = rows.join("\n");
        let notice = rows
            .iter()
            .position(|r| r.contains("queued 1"))
            .unwrap_or_else(|| panic!("提示不在屏幕上：\n{joined}"));
        let activity = rows
            .iter()
            .position(|r| r.contains('✻'))
            .unwrap_or_else(|| panic!("状态行不在屏幕上：\n{joined}"));
        assert_eq!(notice + 1, activity, "提示落在状态行上方那一行：\n{joined}");
        assert!(
            rows[notice].trim_end().ends_with("edit or cancel"),
            "提示仍然靠右：{:?}",
            rows[notice]
        );
    }

    #[test]
    fn an_idle_plan_that_is_unfinished_says_so_instead_of_spinning() {
        // 真实事故：回答被截断后回合成空闲，计划条上却还转着圈、活动条已经收走，
        // 屏幕上没有任何一句话解释——用户只能猜自己是不是卡住了。空闲时记号要停，
        // 并且**说出来**计划没做完。
        let mut app = App::new();
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        app.open_tab(1, "session 1");
        app.ingest_delta(
            1,
            "Todo list (1/3 done)\n  1. [x] 读渲染路径\n  2. [▶] 改条带布局\n  3. [ ] 补测试\n",
        );
        app.set_state(1, TabState::Idle);

        let rows = screen(&mut app, &mut chrome, 100, 30);
        let joined = rows.join("\n");
        let flat = |s: &str| s.chars().filter(|c| *c != ' ').collect::<String>();
        let active = rows
            .iter()
            .find(|r| flat(r).contains(&flat("改条带布局")))
            .unwrap_or_else(|| panic!("{joined}"))
            .clone();
        // 面板现在有左边框，记号前面多了 `│ `：先剥掉边框再看内容。
        let inner = |r: &str| r.trim_start_matches(['┃', ' ']).to_string();
        assert!(
            inner(&active).starts_with('●'),
            "空闲时仍用稳定执行记号：{active}"
        );
        assert!(
            rows.iter().any(|r| flat(r).contains(&flat("计划未完成"))),
            "还要说明为什么停下：\n{joined}"
        );
    }

    #[test]
    fn the_queue_sits_between_the_composer_and_the_status_row() {
        // 用户要的位置：排队消息显示在**状态行和输入框之间**。它不是"又一条上方条带"——
        // 那是刚敲进去、还没发出去的话，所以要贴着输入框的下沿，而不是跑到消息区去。
        let mut app = App::new();
        let mut chrome = Chrome::new("/tmp".into(), "test-model".into());
        app.open_tab(1, "session 1");
        let tab = app.tab_for_mut(1).unwrap();
        for text in ["先跑测试", "再改文档"] {
            tab.queued.push_back(crate::app::Queued {
                shown: text.into(),
                attachments: Vec::new(),
            });
        }

        let rows = screen(&mut app, &mut chrome, 100, 30);
        let joined = rows.join("\n");
        let flat = |s: &str| s.chars().filter(|c| *c != ' ').collect::<String>();
        let y = |needle: &str| {
            rows.iter()
                .position(|r| flat(r).contains(&flat(needle)))
                .unwrap_or_else(|| panic!("{needle}\n{joined}"))
        };
        let title = composer_top(&rows).expect("composer");
        // 输入框的**下沿**：上沿之后的下一条横线。
        let bottom = rows[title + 1..]
            .iter()
            .position(|r| is_rule(r))
            .map(|i| i + title + 1)
            .expect("the composer has a bottom rule");
        let status = rows.len() - 1;
        let (first, second) = (y("先跑测试"), y("再改文档"));
        assert!(
            bottom < first,
            "排队条在输入框下沿之下：{bottom} vs {first}"
        );
        assert!(first < second, "按排队顺序排：{first} vs {second}");
        assert!(second < status, "排队条在状态行之上：{second} vs {status}");
        // 排队条与状态行之间隔着一行空白：状态行是面板，不和任何东西贴边。
        assert_eq!(
            second + CHROME_GAP as usize + 1,
            status,
            "排队条与状态行之间只留一行空白：{second} vs {status}"
        );
        assert_eq!(status, rows.len() - 1, "状态行就是最后一行");
        // 条带已经逐条显示，标题里再说一遍"几条在排队"就是同一个数字说两遍。
        assert!(
            !rows[title].contains("queued"),
            "标题不再重复计数：{}",
            rows[title]
        );
    }

    #[test]
    fn the_status_row_no_longer_repeats_the_directory_model_or_effort() {
        // 输入框下方不再显示工作目录和模型名（欢迎页已经写过一次），挂在模型
        // 后面的档位名一起离开；状态行只留运行时事实，并且仍是最后一行。
        let mut app = App::new();
        let mut chrome = Chrome::new("/tmp".into(), "test-model".into());
        chrome.effort = Effort::Max;
        app.open_tab(1, "session 1");
        {
            let s = app.active_tab_mut().unwrap().pane_mut().status_mut();
            s.context_tokens = 9_600;
            s.context_window = 1_000_000;
        }

        let rows = screen(&mut app, &mut chrome, 100, 30);
        let status_y = rows.len() - 1;
        let status = &rows[status_y];
        assert!(!status.contains("test-model"), "模型名不再显示：{status}");
        assert!(!status.contains("tmp"), "工作目录不再显示：{status}");
        assert!(!status.contains("max"), "档位名不再跟着模型显示：{status}");
        assert!(
            status.starts_with(" 1% ctx"),
            "上下文用量仍保留、且留一列左缘：{status:?}"
        );
        assert!(
            !rows
                .iter()
                .any(|r| r.contains("ctrl+p palette") || r.contains("ctrl+q quit")),
            "快捷键提示行整行没了"
        );
        assert_eq!(status_y, rows.len() - 1, "状态行就是最后一行");
    }

    #[test]
    fn attachments_read_as_tokens_and_footnotes() {
        // 形状：正文里是 `[Image #1]` / `[main.rs]`，消息下面
        // 一条灰色 `└ [Image #1]` 脚注；不再是绿框，也不出现完整路径。
        let tmp = std::env::temp_dir().join(format!("modu-ui-attach-{}.rs", std::process::id()));
        std::fs::write(&tmp, b"fn main() {}").unwrap();
        let path = tmp.display().to_string();
        let label = tmp.file_name().unwrap().to_string_lossy().to_string();

        let mut app = App::new();
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        app.open_tab(1, "session 1");
        app.pane_for(1)
            .unwrap()
            .insert_str(&format!("{path} 看看这个"));
        let (shown, attachments) = app.pane_for(1).unwrap().take_draft();
        assert!(shown.contains(&format!("[{label}]")), "{shown:?}");
        assert!(!shown.contains(&path), "草稿里不能出现完整路径");
        let pane = app.pane_for(1).unwrap();
        pane.begin_turn();
        pane.push_line(format!("› {shown}"));
        pane.push_attachment_lines(&attachments);
        pane.push_line("");
        // 草稿里再放一个，输入框那半才有东西可看
        app.pane_for(1)
            .unwrap()
            .insert_str(&format!("{path} 再问一句"));

        let mut term = Terminal::new(TestBackend::new(100, 30)).expect("test terminal");
        term.draw(|f| draw(f, &mut app, &mut chrome)).expect("draw");
        let buf = term.backend().buffer();
        let rows: Vec<String> = (0..30)
            .map(|y| {
                (0..100)
                    .map(|x| buf.cell((x, y)).map_or(" ", |c| c.symbol()))
                    .collect()
            })
            .collect();
        let joined = rows.join("\n");
        assert!(
            !joined.contains(&path),
            "完整路径不该出现在任何地方:\n{joined}"
        );
        // TestBackend 里一个汉字占一格、后面跟一个空格格，按内容找行先去空格。
        let flat = |s: &str| s.chars().filter(|c| *c != ' ').collect::<String>();
        // 草稿与消息正文里的附件都是同一个方括号 token。
        let draft = rows
            .iter()
            .find(|r| flat(r).contains(&flat("再问一句")))
            .unwrap_or_else(|| panic!("{joined}"));
        assert!(draft.contains(&format!("[{label}]")), "{draft:?}");
        let body = rows
            .iter()
            .find(|r| flat(r).contains(&flat("看看这个")))
            .unwrap_or_else(|| panic!("{joined}"));
        assert!(body.contains(&format!("[{label}]")), "{body:?}");
        // 脚注行：`└ [label]`，颜色是 muted，且不沾用户消息底色。
        let footnote_y = rows
            .iter()
            .position(|r| r.contains(&format!("└ [{label}]")))
            .unwrap_or_else(|| panic!("{joined}"));
        let foot_x = rows[footnote_y].find("└").unwrap() as u16;
        assert_eq!(
            buf.cell((foot_x, footnote_y as u16)).map(|c| c.fg),
            Some(Theme::NIGHT.muted),
            "附件脚注是灰色"
        );
        assert_eq!(
            buf.cell((foot_x, footnote_y as u16)).map(|c| c.bg),
            Some(Theme::NIGHT.bg),
            "附件脚注不占消息底色"
        );
        assert!(!joined.contains("╭─"), "三行外框已经不在消息区:\n{joined}");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn pasted_pictures_are_numbered_image_tokens() {
        let tmp = std::env::temp_dir().join(format!("modu-ui-image-{}.png", std::process::id()));
        std::fs::write(&tmp, b"PNG").unwrap();
        let path = tmp.display().to_string();
        let mut app = App::new();
        app.open_tab(1, "session 1");
        app.pane_for(1)
            .unwrap()
            .insert_str(&format!("{path} 这是什么"));
        let (shown, attachments) = app.pane_for(1).unwrap().take_draft();
        assert_eq!(shown, "[Image #1] 这是什么");
        let pane = app.pane_for(1).unwrap();
        pane.begin_turn();
        pane.push_line(format!("› {shown}"));
        pane.push_attachment_lines(&attachments);
        pane.push_line("");
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let rows = screen(&mut app, &mut chrome, 100, 30);
        let joined = rows.join("\n");
        let flat = |s: &str| s.chars().filter(|c| *c != ' ').collect::<String>();
        assert!(
            rows.iter()
                .any(|r| flat(r).contains(&flat("[Image #1] 这是什么"))),
            "{joined}"
        );
        assert!(joined.contains("└ [Image #1]"), "{joined}");
        let _ = std::fs::remove_file(&tmp);
    }

    /// Content rows of the transcript pane, top to bottom.
    ///
    /// The scrollback block carries LEFT / RIGHT / TOP borders only, so its
    /// inner area starts one row below the top and is one row shorter.
    fn transcript_rows(app: &mut App, chrome: &mut Chrome, width: u16, height: u16) -> Vec<String> {
        let rows = screen(app, chrome, width, height);
        let composer_h = composer_block_height(app, chrome, width) as usize;
        let activity_h = activity_height(app) as usize;
        // 状态行上下的两条留白、输入框上方与下方各一条留白、底部状态行，都不属于转录。
        let activity_gap = usize::from(activity_h > 0) * CHROME_GAP as usize;
        let chrome_h = composer_h + activity_h + activity_gap + 1 + 2 * CHROME_GAP as usize;
        let bottom = height as usize - chrome_h;
        // Row 0 is the frame's top border only when the frame is on.
        // Strip the 1-column right-margin scrollbar thumb (`┃`) so scroll tests
        // compare transcript content rows directly.
        rows[usize::from(chrome.view.frame)..bottom]
            .iter()
            .map(|r| {
                if !chrome.view.frame && r.ends_with('┃') {
                    r.trim_end_matches('┃').trim_end().to_string()
                } else {
                    r.clone()
                }
            })
            .collect()
    }

    /// A tab whose transcript alternates content and blank lines, so each source
    /// line stays its own markdown paragraph — one display row apiece, which
    /// keeps the arithmetic in these tests about scrolling rather than wrapping.
    fn tab_with_numbered_lines(count: usize) -> (App, Chrome) {
        let mut app = App::new();
        app.open_tab(1, "t");
        {
            let pane = app.active_tab_mut().expect("tab").pane_mut();
            pane.push_line("› go");
            pane.push_line("");
            for i in 0..count {
                pane.push_line(format!("line {i}"));
                pane.push_line("");
            }
        }
        let chrome = Chrome::new("/w".into(), "m".into());
        (app, chrome)
    }

    /// Lines long enough to wrap into several display rows each — the case where
    /// cutting the window in source lines goes badly wrong. Each line ends in a
    /// unique marker so a test can ask "is the newest content on screen?".
    fn tab_with_wrapping_lines(count: usize) -> (App, Chrome) {
        let mut app = App::new();
        app.open_tab(1, "t");
        {
            let pane = app.active_tab_mut().expect("tab").pane_mut();
            pane.push_line("› go");
            pane.push_line("");
            for i in 0..count {
                pane.push_line(format!("line {i} {} end-of-{i}", "x".repeat(200)));
                pane.push_line("");
            }
        }
        let chrome = Chrome::new("/w".into(), "m".into());
        (app, chrome)
    }

    #[test]
    fn follow_mode_puts_the_newest_line_on_screen() {
        // The bug this pins: the window was cut in **source** lines while the
        // renderer emits several display rows per source line, and ratatui's
        // Paragraph drops the overflow off the bottom (it draws from the top and
        // breaks at `area.height`). So in follow mode the newest output was
        // frequently not on screen at all — the pane behaved as if anchored to
        // the top instead of the bottom.
        //
        // Short lines hide this: the overflow is only the trailing decoration
        // rows. Lines that wrap push the newest *content* past the bottom edge,
        // which is what a user actually sees go missing.
        let last = 39;
        let (mut app, mut chrome) = tab_with_wrapping_lines(last + 1);
        let rows = transcript_rows(&mut app, &mut chrome, 80, 24);

        assert!(
            rows.iter().any(|r| r.contains(&format!("end-of-{last}"))),
            "newest content must be visible in follow mode:\n{}",
            rows.join("\n")
        );
        // …and the view really is scrolled, not showing everything at once.
        assert!(
            !rows.iter().any(|r| r.contains("end-of-0")),
            "oldest line should have scrolled off:\n{}",
            rows.join("\n")
        );
    }

    /// Transcript rows that carry something besides the pane's own border.
    ///
    /// The flash is about *how much is on screen*, and blank rows are what it
    /// produces — so counting them is the direct measure. Counting labelled
    /// lines instead wobbles by one between adjacent positions, because the
    /// fixture ends on a blank row and the last full screen is one content row
    /// shorter than a mid-buffer one.
    fn filled(rows: &[String]) -> usize {
        rows.iter()
            .filter(|r| {
                !r.trim_matches(|c: char| c == '│' || c == '▌' || c.is_whitespace())
                    .is_empty()
            })
            .count()
    }

    #[test]
    fn a_short_finished_reply_keeps_a_blank_row_near_the_prompt() {
        let mut app = App::new();
        app.open_tab(1, "t");
        {
            let pane = app.active_tab_mut().expect("tab").pane_mut();
            pane.begin_turn();
            pane.push_line("› hi");
            pane.push_line("");
            pane.push_line("hello");
            pane.finish_turn(10, 10, 0, 0);
        }
        let mut chrome = Chrome::new("/w".into(), "m".into());
        let rows = transcript_rows(&mut app, &mut chrome, 60, 30);
        assert!(rows.iter().any(|row| row.contains("hello")));
        assert!(
            rows.last().is_some_and(|row| row
                .trim_matches(|c: char| c == '│' || c.is_whitespace())
                .is_empty()),
            "the row above the prompt should be blank:\n{}",
            rows.join("\n")
        );
    }

    #[test]
    fn dragging_down_at_the_newest_reply_does_not_flash() {
        // Lived this: once the view had reached the newest reply, dragging down
        // walked the top edge past the last screen that could be filled, so the
        // visible content shrank row by row — 9, 7, 6, 4, 3, 1, then a wholly
        // blank screen — and only then snapped back to the bottom. That blank
        // frame is the flash. The position has to clamp to the bottom rather
        // than book a place in the void below the last row.
        let (mut app, mut chrome) = tab_with_numbered_lines(40);
        let page = chrome.page_rows;
        // Detach from the bottom first, or there is nothing to drag *through*.
        app.active_tab_mut()
            .expect("tab")
            .pane_mut()
            .scroll_up(page);
        let full = filled(&transcript_rows(&mut app, &mut chrome, 80, 24));
        assert!(
            full > 5,
            "the fixture must fill the screen, has {full} rows"
        );

        for step in 0..8 {
            app.active_tab_mut().expect("tab").pane_mut().scroll_down(3);
            let now = filled(&transcript_rows(&mut app, &mut chrome, 80, 24));
            // One row of slack, and only one: the buffer's own trailing blank
            // makes the final screen a content row shorter than a mid-buffer
            // one. The bug removes six rows and ends at zero.
            assert!(
                now + 1 >= full,
                "drag {step} left {now} of {full} rows on screen — the screen is \
                 emptying out, which is the flash"
            );
        }

        // Past the end it must be *pinned*: still full, and no longer moving.
        let before = transcript_rows(&mut app, &mut chrome, 80, 24);
        app.active_tab_mut().expect("tab").pane_mut().scroll_down(3);
        assert_eq!(
            filled(&transcript_rows(&mut app, &mut chrome, 80, 24)),
            filled(&before),
            "the bottom scrolled past itself"
        );
    }

    #[test]
    fn one_scroll_step_moves_exactly_one_display_row() {
        // Scroll granularity has to be display rows: one source line can render
        // as several rows, so scrolling by source line moves a different amount
        // every press — the "rendering is garbled" report. Here one press must
        // move the content by exactly one row.
        let (mut app, mut chrome) = tab_with_numbered_lines(40);
        let before = transcript_rows(&mut app, &mut chrome, 80, 24);
        let bottom_before = before.last().cloned().unwrap_or_default();

        app.active_tab_mut().expect("tab").pane_mut().scroll_up(1);
        let after = transcript_rows(&mut app, &mut chrome, 80, 24);
        let bottom_after = after.last().cloned().unwrap_or_default();

        // The row that just left the bottom edge must still be the last visible
        // one — i.e. the whole viewport shifted down by a single row.
        assert_ne!(bottom_before, bottom_after, "one press must move the view");
        assert!(
            before.contains(&bottom_after),
            "one press moved more than one row\nbefore:\n{}\nafter:\n{}",
            before.join("\n"),
            after.join("\n")
        );
    }

    /// The numbered lines a screen shows, so two screens can be compared
    /// without blank padding rows matching each other.
    fn numbered(rows: &[String]) -> Vec<String> {
        rows.iter()
            .filter(|r| r.contains("line "))
            .cloned()
            .collect()
    }

    #[test]
    fn output_arriving_below_a_parked_viewport_does_not_move_it() {
        // The known limitation the anchor exists for. With the position counted
        // back from the end of the buffer, every row that arrived *below* the
        // viewport renumbered it — so a reader parked mid-reply drifted upward
        // on their own while the model kept writing. Here the same screen must
        // still be on screen after 300 more rows land.
        let (mut app, mut chrome) = tab_with_numbered_lines(200);
        app.active_tab_mut().expect("tab").pane_mut().scroll_up(30);
        let before = transcript_rows(&mut app, &mut chrome, 80, 24);
        assert!(
            numbered(&before).len() > 5,
            "the fixture must fill the screen: {before:?}"
        );

        {
            let pane = app.active_tab_mut().expect("tab").pane_mut();
            for i in 200..500 {
                pane.push_line(format!("line {i}"));
                pane.push_line("");
            }
        }
        let after = transcript_rows(&mut app, &mut chrome, 80, 24);

        assert_eq!(before, after, "the view moved on its own");
    }

    #[test]
    fn a_page_up_then_a_page_down_comes_back_to_where_it_started() {
        // Anchoring is only useful if it is reversible. Chatty arithmetic that
        // drifts by a row per press would pass the test above and still lose
        // the reader's place after a few pages.
        let (mut app, mut chrome) = tab_with_numbered_lines(200);
        let start = numbered(&transcript_rows(&mut app, &mut chrome, 80, 24));
        let page = chrome.page_rows;

        for _ in 0..3 {
            app.active_tab_mut()
                .expect("tab")
                .pane_mut()
                .scroll_up(page);
            transcript_rows(&mut app, &mut chrome, 80, 24);
        }
        for _ in 0..3 {
            app.active_tab_mut()
                .expect("tab")
                .pane_mut()
                .scroll_down(page);
            transcript_rows(&mut app, &mut chrome, 80, 24);
        }

        assert!(
            app.tabs()[0].pane().is_following(),
            "scrolling back down must re-engage following"
        );
        assert_eq!(
            numbered(&transcript_rows(&mut app, &mut chrome, 80, 24)),
            start
        );
    }

    #[test]
    fn a_resize_keeps_a_parked_reader_near_their_place() {
        // `skip` counts display rows, so a re-wrap makes it approximate. What
        // must not happen is the view jumping to the end: the row it names is
        // still exact.
        let (mut app, mut chrome) = tab_with_numbered_lines(200);
        app.active_tab_mut().expect("tab").pane_mut().scroll_up(60);
        let before = numbered(&transcript_rows(&mut app, &mut chrome, 80, 24));
        let after = numbered(&transcript_rows(&mut app, &mut chrome, 100, 24));

        assert!(!app.tabs()[0].pane().is_following(), "still parked");
        // Rows are padded to the terminal width and the box then draws a bar
        // after the padding, so the two sides differ by however many spaces the
        // width changed by. Compare the content with the chrome stripped.
        let bare = |rows: &[String]| -> Vec<String> {
            rows.iter()
                .map(|r| r.replace('│', "").trim().to_string())
                .collect()
        };
        let (b, a) = (bare(&before), bare(&after));
        let shared = b.iter().filter(|r| a.contains(r)).count();
        assert!(
            shared >= 5,
            "the view wandered off (shared={shared}):\n{}\n---\n{}",
            before.join("\n"),
            after.join("\n")
        );
    }

    #[test]
    fn scrolling_past_the_top_lands_on_the_oldest_row() {
        // The top is a place in the buffer and the pane can only say *which*
        // place was asked for — only the layout can turn that into display rows.
        // Without the write-back the request would be re-applied every frame.
        let (mut app, mut chrome) = tab_with_numbered_lines(40);
        app.active_tab_mut()
            .expect("tab")
            .pane_mut()
            .scroll_to_top();
        let rows = transcript_rows(&mut app, &mut chrome, 80, 24);

        assert!(
            numbered(&rows)
                .iter()
                .any(|r| r.contains("line 0 ") || r.trim_end().ends_with("line 0")),
            "the oldest row must be visible after scrolling to the top:\n{}",
            rows.join("\n")
        );
        assert_eq!(
            app.tabs()[0].pane().scroll_request(),
            crate::pane::ScrollRequest::default(),
            "the request must be consumed, not replayed on every frame"
        );
        assert_eq!(
            app.tabs()[0].pane().anchor(),
            Some(transcript::ScrollAnchor::TOP)
        );
    }

    #[test]
    fn page_up_moves_exactly_one_screen() {
        // One page = one viewport. The height depends on the terminal, the
        // wrapped draft and whether the tasks pane is open, so a hardcoded row
        // count moves a distance the user cannot see. After a page, none of the
        // previous screen may still be showing, and no content may be skipped.
        let (mut app, mut chrome) = tab_with_numbered_lines(60);
        let before = numbered(&transcript_rows(&mut app, &mut chrome, 80, 24));
        let page = chrome.page_rows;
        assert!(page > 1, "a page must be more than one row");

        app.active_tab_mut()
            .expect("tab")
            .pane_mut()
            .scroll_up(page);
        let after = numbered(&transcript_rows(&mut app, &mut chrome, 80, 24));

        assert!(
            !before.is_empty() && !after.is_empty(),
            "fixture needs content"
        );
        for row in &after {
            assert!(
                !before.contains(row),
                "a page moved by less than a screen:\n{}",
                after.join("\n")
            );
        }
        // …and it did not jump further than a screen either: the oldest row of
        // the previous view is the last one to leave the top.
        let first_gone = before[0].clone();
        assert!(
            !after.contains(&first_gone),
            "one press skipped past a screen:\n{}",
            after.join("\n")
        );
    }

    /// A tab with two finished turns, each having made one tool call.
    fn tab_with_two_turns() -> (App, Chrome) {
        let mut app = App::new();
        app.open_tab(1, "t");
        let pane = app.active_tab_mut().expect("tab").pane_mut();
        for (prompt, tool, reply) in [
            ("first question", "⚙ Bash(ls crates)", "first answer"),
            ("second question", "⚙ Read(client.rs)", "second answer"),
        ] {
            pane.begin_turn();
            pane.push_line(format!("› {prompt}"));
            pane.push_line("");
            pane.mark_user_message_sent();
            pane.mark_turn_start();
            pane.push_line(tool);
            pane.push_line("  │ process output");
            pane.push_line("");
            pane.push_line(reply);
            pane.finish_turn(100, 10, 0, 0);
        }
        let chrome = Chrome::new("/w".into(), "m".into());
        (app, chrome)
    }

    #[test]
    fn the_activity_icon_pulses_without_moving_its_glyph_or_text() {
        // 换字形会改变字体墨迹中心；固定字形、颜色变化才同时满足稳定与动态反馈。
        let mut app = App::new();
        app.open_tab(1, "session 1");
        let chrome = Chrome::new("/tmp".into(), "test".into());
        let th = Theme::NIGHT;
        let mut term = Terminal::new(TestBackend::new(40, 3)).unwrap();
        for (state, activity, verb) in [
            (TabState::Streaming, ActivityState::Thinking, "Thinking"),
            (TabState::Streaming, ActivityState::Working, "Working"),
            (TabState::Streaming, ActivityState::Checking, "Checking"),
            (TabState::Streaming, ActivityState::Searching, "Searching"),
            (TabState::Streaming, ActivityState::Planning, "Planning"),
            (
                TabState::AwaitingApproval,
                ActivityState::Working,
                "Waiting",
            ),
        ] {
            app.set_state(1, state);
            app.set_activity(1, activity);
            let mut first_mark = None;
            let mut colours = std::collections::HashSet::new();
            for frame in (0..48).chain(std::iter::once(usize::MAX)) {
                term.draw(|f| draw_activity(f, &app, &chrome, th, Rect::new(3, 1, 35, 1), frame))
                    .unwrap();
                let buf = term.backend().buffer();
                let mark = buf[(3, 1)].symbol().to_string();
                let initial = first_mark.get_or_insert_with(|| mark.clone());
                assert_eq!(&mark, initial, "第 {frame} 帧不应换字形导致中心偏移");
                assert_eq!(unicode_width::UnicodeWidthStr::width(mark.as_str()), 1);
                assert!(row_text(buf, 1, 40).starts_with(&format!("   {initial} {verb}")));
                assert_eq!(buf[(5, 1)].fg, activity_color(activity, th));
                assert_eq!(buf[(2, 1)].symbol(), " ");
                colours.insert(buf[(3, 1)].fg);
            }
            assert!(colours.len() > 1, "{verb} 仍需保留可见的动画反馈");
            term.draw(|f| draw_activity(f, &app, &chrome, th, Rect::new(3, 1, 1, 1), 0))
                .unwrap();
            assert_eq!(
                term.backend().buffer()[(3, 1)].symbol(),
                first_mark.unwrap()
            );
            assert_eq!(term.backend().buffer()[(4, 1)].symbol(), " ");
        }
    }

    #[test]
    fn pending_approval_is_visible_while_viewing_a_child() {
        let (mut app, mut chrome) = tab_with_two_turns();
        let session = app.active_tab().unwrap().session;
        app.set_state(session, TabState::AwaitingApproval);
        app.set_pending_approval(session, Some((7, "Write(/tmp/x)".into())));
        chrome.viewing = Some(1);
        let rendered = screen(&mut app, &mut chrome, 60, 20).join("\n");
        assert!(rendered.contains("Write(/tmp/x)"), "{rendered}");
        assert!(rendered.contains("Allow once"), "{rendered}");
        assert!(rendered.contains("Deny"), "{rendered}");
    }

    #[test]
    fn approvals_keep_all_choices_when_children_crowd_a_small_terminal() {
        let (mut app, mut chrome) = tab_with_two_turns();
        let session = app.active_tab().unwrap().session;
        for id in 1..=5 {
            app.ingest_delta(session, &format!("[subagent #{id} started]\n"));
        }
        app.set_state(session, TabState::AwaitingApproval);
        app.set_pending_approval(
            session,
            Some((1, "Write(/tmp/x)\noutside workspace".into())),
        );
        let text = screen(&mut app, &mut chrome, 40, 14).join("\n");
        assert!(text.contains("Allow once"), "{text}");
        assert!(text.contains("3 · Deny"), "{text}");
    }

    #[test]
    fn a_pending_approval_gets_a_box_not_a_line_in_the_transcript() {
        // The prompt used to be four `push_line` calls into the pane, and it
        // failed two ways at once: the markdown renderer joins consecutive
        // non-blank lines into one paragraph, so the preview, the reason and
        // the key list arrived as a single run-on sentence — and anything
        // printed afterwards scrolled the whole decision off the screen. A
        // session blocked on a decision cannot have that decision drift away.
        let (mut app, mut chrome) = tab_with_two_turns();
        let session = app.active_tab().expect("tab").session;
        app.set_state(session, TabState::AwaitingApproval);
        app.set_pending_approval(session, Some((7, "Bash(rm -rf /tmp/x)".into())));

        let rows = screen(&mut app, &mut chrome, 80, 24);
        let joined = rows.join("\n");
        assert!(joined.contains("approval needed"), "{joined}");
        assert!(
            joined.contains("Bash(rm -rf /tmp/x)"),
            "the preview must be shown: {joined}"
        );
        // The keys ride **in the box**, and they are the ones the handler
        // actually takes — an approval the user cannot answer is a hang.
        assert!(joined.contains("esc"), "{joined}");
        // …and the box takes the composer's slot rather than being hidden
        // behind it. The user is blocked; the thing they must act on gets the
        // place their attention is already in.
        assert!(
            !joined.contains("message modu"),
            "the composer must yield to the approval box:\n{joined}"
        );
    }

    #[test]
    fn the_status_bar_stays_compact_after_the_activity_line_is_added() {
        // Live duration, tool count and state belong to the activity line above
        // the prompt; repeating them in the footer made the screen noisy.
        let (mut app, mut chrome) = tab_with_two_turns();
        let rows = screen(&mut app, &mut chrome, 200, 30);
        // 最后一行：输入框下方只剩状态行（快捷键提示行已经去掉）。
        let status = &rows[rows.len() - 1];
        // 目录和模型名已经离开状态行；这个样例没有别的运行时事实，所以整行空着。
        assert!(
            status.trim().is_empty(),
            "footer carries runtime facts only: {status:?}"
        );
        assert!(
            !status.contains("turns · session"),
            "footer should not duplicate activity: {status}"
        );
    }

    #[test]
    fn the_activity_bar_takes_no_room_while_idle() {
        let (mut app, mut chrome) = tab_with_two_turns();
        assert_eq!(activity_height(&app), 0);
        // …and the transcript gets the whole area, with no blank band.
        let rows = transcript_rows(&mut app, &mut chrome, 90, 30);
        assert!(
            rows.iter().any(|r| r.contains("second answer")),
            "{}",
            rows.join("\n")
        );
    }

    /// The screen with colours left intact, for assertions about bands.
    fn screen_colored(
        app: &mut App,
        chrome: &mut Chrome,
        width: u16,
        height: u16,
    ) -> ratatui::buffer::Buffer {
        let mut term = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        term.draw(|f| draw(f, app, chrome)).expect("draw");
        term.backend().buffer().clone()
    }

    fn row_text(buf: &ratatui::buffer::Buffer, y: u16, width: u16) -> String {
        (0..width).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn transcript_and_prompt_keep_default_frames_when_focus_changes() {
        let (mut app, mut chrome) = tab_with_two_turns();
        // The transcript frame is opt-in since 0.4.14 (`frame: true`).
        chrome.view.frame = true;
        let width = 80;
        let height = 30;
        for focus in [Focus::Prompt, Focus::Scrollback] {
            chrome.focus = focus;
            let buf = screen_colored(&mut app, &mut chrome, width, height);
            let texts: Vec<String> = (0..height).map(|y| row_text(&buf, y, width)).collect();
            let prompt_y = composer_top(&texts).expect("composer") as u16;
            assert_eq!(buf[(0, 0)].fg, Theme::NIGHT.border);
            // The rules above and below the prompt are the quiet border colour,
            // whatever has focus.
            assert_eq!(buf[(0, prompt_y)].fg, Theme::NIGHT.border);
            assert_eq!(buf[(width - 1, prompt_y)].fg, Theme::NIGHT.border);
        }
    }

    #[test]
    fn yolo_is_named_on_the_status_line_not_in_the_prompt() {
        // The mode is shown under the prompt; the prompt itself is two
        // bare rules and the draft.
        let (mut app, mut chrome) = tab_with_two_turns();
        app.active_tab_mut().unwrap().yolo = true;
        let (width, height) = (80, 30);
        let buf = screen_colored(&mut app, &mut chrome, width, height);
        let texts: Vec<String> = (0..height).map(|y| row_text(&buf, y, width)).collect();
        let top = composer_top(&texts).expect("composer");
        assert!(
            is_rule(&texts[top]) && is_rule(&texts[top + 2]),
            "{:?}",
            &texts[top..top + 3]
        );
        let prompt = texts[top + 1].trim_start();
        assert!(prompt.starts_with('›'), "{:?}", texts[top + 1]);
        assert!(
            !prompt.contains("Try"),
            "空输入框不写提示语: {:?}",
            texts[top + 1]
        );
        let status = texts.len() - 1;
        let x = texts[status]
            .find("⏵⏵ yolo on")
            .expect("yolo on the status line");
        let col = texts[status][..x].chars().count() as u16;
        assert_eq!(buf[(col, status as u16)].fg, Theme::NIGHT.warn);
        assert!(
            !texts[..status].iter().any(|r| r.contains("YOLO")),
            "no title in the prompt"
        );
    }

    #[test]
    fn finished_reply_has_a_neutral_gap_before_the_prompt() {
        let (mut app, mut chrome) = tab_with_two_turns();
        let width = 80;
        let height = 30;
        let buf = screen_colored(&mut app, &mut chrome, width, height);
        let lines: Vec<_> = (0..height).map(|y| row_text(&buf, y, width)).collect();
        assert!(lines.iter().any(|line| line.contains("second answer")));
        let prompt = composer_top(&lines).unwrap();
        let last_result = (0..prompt)
            .rfind(|&y| {
                !lines[y]
                    .trim_matches(|c: char| c == '│' || c.is_whitespace())
                    .is_empty()
            })
            .unwrap();
        assert_eq!(
            prompt,
            last_result + 1 + CHROME_GAP as usize + 1,
            "消息后的空行 + 输入框自己的留白，两行都不许有框线：\n{}",
            lines.join("\n")
        );
        // 空白行没有底色：那是终端自己的背景，不是我们的面板。
        for gap in last_result + 1..prompt {
            assert!(
                lines[gap]
                    .trim_matches(|c: char| c == '│' || c.is_whitespace())
                    .is_empty(),
                "gap must have no rule: {:?}",
                lines[gap]
            );
            for x in 2..width - 2 {
                assert_eq!(buf[(x, gap as u16)].bg, Theme::NIGHT.bg);
            }
        }
    }

    #[test]
    fn the_chrome_keeps_a_blank_seam() {
        // 留白位置：信息块之后、
        // 运行状态行之前、输入框下沿与底部状态行之间，各留一行空白。
        // 框线、颜色块和文字直接相接就是"拥挤"——这三处是唯一还剩的接缝。
        let mut app = App::new();
        let mut chrome = Chrome::new("/workspace/Modu".into(), "a-model".into());
        app.open_tab(1, "seams");
        {
            let pane = app.active_tab_mut().expect("tab").pane_mut();
            assert!(pane.push_banner("/workspace/Modu", "a-model", "high"));
            pane.begin_turn();
            pane.push_line("› 第一句");
            pane.push_line("");
            pane.push_line("● 回答第一句");
            pane.push_line("");
        }
        app.set_state(1, TabState::Streaming);

        let rows = screen(&mut app, &mut chrome, 100, 30);
        let joined = rows.join("\n");
        let row_of = |needle: &str| {
            rows.iter()
                .position(|r| r.contains(needle))
                .unwrap_or_else(|| panic!("{needle}\n{joined}"))
        };
        let blank = |y: usize| {
            rows[y]
                .trim_matches(|c: char| c == '│' || c.is_whitespace())
                .is_empty()
        };

        // 1. 信息块（目录那一行）之后空一行，接第一句。
        let cwd = row_of("/workspace/Modu");
        assert!(blank(cwd + 1), "信息块下面要留一行：\n{joined}");

        // 2. 运行状态行自己占一条带：上下各空一行，既不远着正文贴，也不贴着框线。
        let activity = row_of("✻");
        assert!(blank(activity - 1), "状态行上面要留一行：\n{joined}");
        assert!(
            blank(activity + 1),
            "状态行和输入框上沿之间要留一行：\n{joined}"
        );
        assert!(
            is_rule(&rows[activity + 1 + CHROME_GAP as usize]),
            "状态行下面隔一行就是输入框上沿：\n{joined}"
        );

        // 3. 输入框下沿与底部状态行之间空一行。
        let top = composer_top(&rows).expect("composer");
        let bottom = rows[top + 1..]
            .iter()
            .position(|r| is_rule(r))
            .map(|i| i + top + 1)
            .expect("bottom rule");
        let status = rows.len() - 1;
        assert!(
            blank(status - 1) && bottom + CHROME_GAP as usize == status - 1,
            "输入框和状态行之间要留一行（{bottom} / {status}）：\n{joined}"
        );
    }

    #[test]
    fn an_active_todo_strip_removes_its_source_plan_from_the_transcript() {
        let mut app = App::new();
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        chrome.transcript = TranscriptMode::Expanded;
        app.open_tab(1, "session 1");
        let pane = app.active_tab_mut().expect("tab").pane_mut();
        pane.begin_turn();
        pane.push_line("› inspect the project");
        pane.push_line("");
        pane.mark_turn_start();
        pane.push_line("⚙ UpdatePlan");
        pane.push_line("Todo list (0/2 done)");
        pane.push_line("  1. [▶] inspect the project");
        pane.push_line("  2. [ ] implement the visual cleanup");
        pane.push_line("│ todo list updated: 0/2 done, in progress «inspect the project»");
        pane.push_line("final answer");
        pane.finish_turn(10, 10, 0, 0);
        app.set_plan(
            1,
            vec![
                (
                    "inspect the project".into(),
                    crate::todo::TodoStatus::InProgress,
                ),
                (
                    "implement the visual cleanup".into(),
                    crate::todo::TodoStatus::Pending,
                ),
            ],
        );

        let rendered = screen(&mut app, &mut chrome, 100, 36).join("\n");
        assert!(
            rendered.contains("TODO · 0/2"),
            "the active strip remains visible:\n{rendered}"
        );
        assert!(
            rendered.contains("final answer"),
            "the final reply remains visible:\n{rendered}"
        );
        assert!(
            !rendered.contains("Todo list (0/2 done)"),
            "the raw plan header is duplicated:\n{rendered}"
        );
        assert!(
            !rendered.contains("[▶] inspect the project"),
            "the raw plan item is duplicated:\n{rendered}"
        );
        assert_eq!(
            rendered.matches("inspect the project").count(),
            2,
            "the prompt and formal strip remain:\n{rendered}"
        );
    }

    #[test]
    fn an_active_subagents_strip_removes_lifecycle_rows_from_the_transcript() {
        let mut app = App::new();
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        chrome.transcript = TranscriptMode::Expanded;
        app.open_tab(1, "session 1");
        let display = app.ingest_delta(
            1,
            "[subagent #1 started | inspect the project]\n[subagent #1 usage | 12 tokens]\n<subagent #1 report|task: inspect the project>\nchild report content\n</subagent #1 report>\n",
        );
        let pane = app.active_tab_mut().expect("tab").pane_mut();
        pane.begin_turn();
        pane.push_line("› inspect the project");
        pane.push_line("");
        pane.mark_turn_start();
        for line in display.lines() {
            pane.push_line(line);
        }
        pane.push_line("final answer");
        pane.finish_turn(10, 10, 0, 0);

        let rendered = screen(&mut app, &mut chrome, 100, 36).join("\n");
        assert!(
            rendered.contains("SUBAGENTS · 0/1"),
            "the active strip remains visible:\n{rendered}"
        );
        assert!(
            rendered.contains("final answer"),
            "the final reply remains visible:\n{rendered}"
        );
        assert!(
            rendered.contains("child report content"),
            "the child report remains useful:\n{rendered}"
        );
        assert!(
            !rendered.contains("[subagent #1 started"),
            "the started row is duplicated:\n{rendered}"
        );
        assert!(
            !rendered.contains("[subagent #1 usage"),
            "the usage row is duplicated:\n{rendered}"
        );
        assert_eq!(
            rendered.matches("inspect the project").count(),
            2,
            "the prompt and the formal strip remain:\n{rendered}"
        );
    }

    #[test]
    fn an_active_subagents_strip_drops_an_empty_lifecycle_block() {
        let mut app = App::new();
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        chrome.transcript = TranscriptMode::Expanded;
        app.open_tab(1, "session 1");
        let display = app.ingest_delta(
            1,
            "[subagent #1 started | inspect the project]\n[subagent #1 usage | 12 tokens]\n",
        );
        let pane = app.active_tab_mut().expect("tab").pane_mut();
        pane.begin_turn();
        pane.push_line("› inspect the project");
        pane.push_line("");
        pane.mark_turn_start();
        for line in display.lines() {
            pane.push_line(line);
        }
        // The stream leaves a blank line after the lifecycle rows. It inherits
        // the Subagent kind and must not become a second empty purple-dot block.
        pane.push_line("");
        pane.push_line("final answer");
        pane.finish_turn(10, 10, 0, 0);

        let rendered = screen(&mut app, &mut chrome, 100, 36).join("\n");
        assert!(
            rendered.contains("SUBAGENTS · 0/1"),
            "the active strip remains visible:\n{rendered}"
        );
        assert!(
            !rendered.lines().any(|line| line.contains("subagent")),
            "an empty lifecycle block must not leave a transcript label or dot:\n{rendered}"
        );
    }

    #[test]
    fn an_error_line_is_not_drawn_with_two_crosses() {
        // 错误行靠行首的 `✗` 被分类成 Error，而 Error 块自己也要画一个记号——
        // 不剥掉就是 `✗ ✗ session 1 does not exist`（重连之后那一屏就是这么来的）。
        let mut app = App::new();
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        app.open_tab(1, "s");
        app.pane_for(1)
            .unwrap()
            .push_line("✗ session 1 does not exist");
        app.pane_for(1).unwrap().push_line("");
        let rows = screen(&mut app, &mut chrome, 70, 12);
        let joined = rows.join("\n");
        assert!(joined.contains("does not exist"), "{joined}");
        assert!(!joined.contains("✗ ✗"), "记号画两遍：\n{joined}");
    }

    #[test]
    fn a_short_tool_block_says_nothing_about_hiding() {
        let (mut app, mut chrome) = tab_with_two_turns();
        chrome.transcript = TranscriptMode::Expanded;
        let rows = transcript_rows(&mut app, &mut chrome, 90, 30);
        let joined = rows.join("\n");
        assert!(joined.contains("process output"), "{joined}");
        assert!(
            !joined.contains("hidden"),
            "nothing was hidden, so nothing to say:\n{joined}"
        );
    }

    #[test]
    fn verbose_brings_the_process_back() {
        let (mut app, mut chrome) = tab_with_two_turns();
        chrome.transcript = TranscriptMode::Expanded;
        // Speaker bubbles reserve one centered blank row above their body, so
        // keep enough representative viewport height for both tool calls.
        let rows = transcript_rows(&mut app, &mut chrome, 90, 36);
        let joined = rows.join("\n");

        assert!(joined.contains("Bash(ls crates)"), "{joined}");
        assert!(joined.contains("process output"), "{joined}");
        assert!(
            !joined.contains("tool call"),
            "no caption in the verbose view:\n{joined}"
        );
    }

    #[test]
    fn a_running_turn_shows_its_text_but_not_its_process() {
        // Text must not vanish mid-turn; the process stays hidden either way.
        let mut app = App::new();
        app.open_tab(1, "t");
        {
            let pane = app.active_tab_mut().expect("tab").pane_mut();
            pane.begin_turn();
            pane.push_line("› go");
            pane.push_line("");
            pane.mark_turn_start();
            pane.push_line("reading the file first");
            pane.push_line("⚙ Read(a.rs)");
            pane.push_line("  │ contents");
        }
        let mut chrome = Chrome::new("/w".into(), "m".into());
        let rows = transcript_rows(&mut app, &mut chrome, 90, 30);
        let joined = rows.join("\n");

        assert!(joined.contains("reading the file first"), "{joined}");
        assert!(
            !joined.contains("Read(a.rs)"),
            "the running turn's process is still collapsed:\n{joined}"
        );
    }

    #[test]
    fn composer_block_height_follows_the_wrapped_draft() {
        // Pins the two halves of the wiring. The box was a fixed 5 rows, so an
        // empty draft cost three blank rows and a long one was still clipped;
        // and the height has to be measured at the **same width** the renderer
        // draws with, or the caret lands on a row the text was not wrapped onto.
        let mut app = App::new();
        app.open_tab(1, "t");
        let chrome = Chrome::new("/w".into(), "m".into());

        // Empty draft: one row of text plus the two borders
        assert_eq!(composer_block_height(&app, &chrome, 80), 3);

        // One column past the first row's worth of text ⇒ it wraps to a second
        let text_w = composer_text_width(80);
        let two_rows = "中".repeat(text_w / 2 + 1);
        app.active_tab_mut()
            .expect("tab")
            .pane_mut()
            .insert_str(&two_rows);
        assert_eq!(composer_block_height(&app, &chrome, 80), 4);

        // Well past the cap the box stops growing and scrolls instead
        let long = "中".repeat(400);
        app.active_tab_mut()
            .expect("tab")
            .pane_mut()
            .insert_str(&long);
        assert_eq!(
            composer_block_height(&app, &chrome, 80),
            MAX_COMPOSER_ROWS as u16 + 2
        );

        // A narrow terminal wraps into more rows at the same text length
        assert_eq!(
            composer_block_height(&app, &chrome, 20),
            MAX_COMPOSER_ROWS as u16 + 2
        );
    }

    /// Borrow a row list the way the renderer does: its visible set is a
    /// concatenation of borrowed rows, not a contiguous owned slice.
    fn refs(rows: &[Row]) -> Vec<&Row> {
        rows.iter().collect()
    }

    #[test]
    fn assistant_blocks_do_not_repeat_the_effort_footer() {
        let window = rows_of(&["› question", "", "answer"]);
        let lines = paint_transcript(Theme::NIGHT, &refs(&window), 60, false, false);
        let joined: String = lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
            .collect::<Vec<&str>>()
            .join("\n");

        assert!(
            !joined.contains("effort"),
            "reply-local effort footer should be gone:\n{joined}"
        );
    }

    #[test]
    fn a_line_keeps_its_kind_wherever_the_window_starts() {
        // The scroll bug, at the level a user sees it: classification used to
        // run over the visible window with its state reset at the window's first
        // line, so a tool preview rendered as `tool` in one scroll position and
        // `modu` in the next, flipping colour and glyph. Kinds are stored now,
        // so slicing the buffer cannot change any of them.
        let all = rows_of(&["› go", "", "⚙ Bash(ls)", "  │ a", "", "reply"]);
        for start in 0..all.len() {
            let window = all[start..].to_vec();
            let lines = paint_transcript(Theme::NIGHT, &refs(&window), 40, false, false);
            let joined: String = lines
                .iter()
                .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
                .collect::<Vec<&str>>()
                .join("\n");
            // The tool preview must still hang under the call (`⎿`), never be
            // swept into the assistant reply, wherever the viewport begins.
            if window.iter().any(|r| r.text.contains("│ a")) {
                assert!(
                    joined.contains("⎿") && !joined.contains("● a"),
                    "start {start} lost the tool block:\n{joined}"
                );
            }
        }
    }

    #[test]
    fn transcript_link_hit_uses_drawn_columns_when_bottom_aligned() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = App::new();
        app.open_tab(1, "link session");
        app.active_tab_mut()
            .unwrap()
            .pane_mut()
            .push_line("[官网](https://example.com/guide)");
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let mut term = Terminal::new(TestBackend::new(44, 16)).unwrap();
        term.draw(|frame| draw(frame, &mut app, &mut chrome))
            .unwrap();
        let hit = chrome
            .link_hits
            .iter()
            .find(|hit| hit.target == "https://example.com/guide")
            .expect("rendered link hit");
        assert_eq!(term.backend().buffer()[(hit.start, hit.row)].symbol(), "官");
        assert_eq!(
            chrome.link_at(hit.start, hit.row),
            Some("https://example.com/guide")
        );
        assert_eq!(chrome.link_at(hit.end, hit.row), None);
        assert_eq!(chrome.link_at(hit.start, hit.row.saturating_sub(1)), None);
    }

    #[test]
    fn scrolling_rebuilds_link_hits_for_only_the_visible_rows() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = App::new();
        app.open_tab(1, "link session");
        let pane = app.active_tab_mut().unwrap().pane_mut();
        pane.push_line("[文档](https://example.com/first)");
        for i in 0..120 {
            pane.push_line(format!("filler {i}"));
        }
        pane.scroll_to_top();
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let mut term = Terminal::new(TestBackend::new(48, 16)).unwrap();
        term.draw(|frame| draw(frame, &mut app, &mut chrome))
            .unwrap();
        let hit = chrome
            .link_hits
            .iter()
            .find(|hit| hit.target == "https://example.com/first")
            .expect("top link visible");
        assert_eq!(term.backend().buffer()[(hit.start, hit.row)].symbol(), "文");
        app.active_tab_mut().unwrap().pane_mut().scroll_to_bottom();
        term.draw(|frame| draw(frame, &mut app, &mut chrome))
            .unwrap();
        assert!(
            chrome.link_hits.is_empty(),
            "scrolled-away link must not retain an old click target"
        );
    }

    #[test]
    fn wrapped_table_link_fragments_open_the_same_full_url() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = App::new();
        app.open_tab(1, "links");
        let pane = app.active_tab_mut().unwrap().pane_mut();
        for line in [
            "| 产品 | 用途 |",
            "|---|---|",
            "| [Example Docs](https://example.com/docs/very/long/path) | 终端 |",
        ] {
            pane.push_line(line);
        }
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let mut term = Terminal::new(TestBackend::new(38, 18)).unwrap();
        term.draw(|frame| draw(frame, &mut app, &mut chrome))
            .unwrap();
        let hits: Vec<_> = chrome
            .link_hits
            .iter()
            .filter(|hit| hit.target == "https://example.com/docs/very/long/path")
            .collect();
        assert!(
            hits.len() >= 2,
            "the long destination should wrap: {hits:?}"
        );
        for hit in hits {
            assert_eq!(
                chrome.link_at(hit.start, hit.row),
                Some("https://example.com/docs/very/long/path")
            );
        }
    }

    #[test]
    fn built_in_themes_resolve_and_picker_previews_live() {
        for (id, _, _) in Theme::ALL {
            assert_eq!(Theme::canonical_name(id), Some(*id));
            let _ = Theme::by_name(id);
        }
        assert_eq!(Theme::canonical_name("light"), Some("daylight"));
        assert_eq!(Theme::canonical_name("tokyo"), Some("tokyo-night"));
        assert_eq!(
            Theme::canonical_name("catppuccin-mocha"),
            Some("catppuccin")
        );

        // Selecting a theme in PickAction::SetTheme previews its palette live
        // without changing chrome.theme until confirmed.
        let (mut app, mut chrome) = tab_with_two_turns();
        chrome.theme = "night".into();
        let items = Theme::ALL
            .iter()
            .map(|(id, desc, _)| PickItem {
                label: (*id).into(),
                hint: (*desc).into(),
                id: (*id).into(),
            })
            .collect();
        let mut picker = Picker::new("theme · ↑↓ live preview", items, "");
        picker.sel = Theme::ALL
            .iter()
            .position(|(id, _, _)| *id == "nord")
            .unwrap();
        chrome.overlay = Overlay::Pick {
            picker,
            action: PickAction::SetTheme,
        };
        let buf = screen_colored(&mut app, &mut chrome, 100, 28);
        // The modal border uses the previewed Nord theme's `border_focus`.
        let has_nord_border = (0..28).any(|y| {
            (0..100)
                .any(|x| buf[(x, y)].symbol() == "╭" && buf[(x, y)].fg == Theme::NORD.border_focus)
        });
        assert!(
            has_nord_border,
            "modal border should reflect live-previewed nord theme"
        );
        assert_eq!(
            chrome.theme, "night",
            "preview must not mutate committed theme"
        );
    }

    #[test]
    fn code_blocks_render_framed_with_language_header_and_line_numbers() {
        let th = Theme::NIGHT;
        let md = crate::markdown::MdStyle::new(th, th.text, th.bg, th.accent);
        let lines = crate::markdown::render("```rust\nlet x = 1;\nfn main() {}\n```", 60, md);
        let text: Vec<String> = lines
            .iter()
            .map(|l| l.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect();
        let joined = text.join("\n");
        assert!(
            joined.contains("╭─ rust"),
            "expected framed header:\n{joined}"
        );
        assert!(
            text[0].ends_with('╮'),
            "expected closed top-right corner:\n{joined}"
        );
        assert!(
            joined.contains("│  1 "),
            "expected numbered code line:\n{joined}"
        );
        assert!(
            text.last().unwrap().starts_with("╰─") && text.last().unwrap().ends_with('╯'),
            "expected closed bottom frame:\n{joined}"
        );
        // Every row in the closed code block must share the exact same visual width.
        let widths: Vec<usize> = text
            .iter()
            .map(|r| unicode_width::UnicodeWidthStr::width(r.as_str()))
            .collect();
        assert!(
            widths.windows(2).all(|w| w[0] == w[1]),
            "misaligned box widths {widths:?}:\n{joined}"
        );

        // Wrapped long lines stay inside the closed `│ ... │` frame and untagged
        // plain-text blocks do not apply programming syntax colors to numbers.
        let long_plain =
            "```\nsteel_merge_v2.py -> 3,587 件 / 2,344.89 t (按来源 201~225 汇总)\n```";
        let wrapped = crate::markdown::render(long_plain, 42, md);
        let w_text: Vec<String> = wrapped
            .iter()
            .map(|l| l.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect();
        let w_joined = w_text.join("\n");
        assert!(
            w_text.len() >= 4,
            "expected wrapped continuation row:\n{w_joined}"
        );
        for row in &w_text[1..w_text.len() - 1] {
            assert!(
                row.starts_with("│ ") && row.ends_with(" │"),
                "wrapped row escaped frame:\n{w_joined}"
            );
        }
        let w_widths: Vec<usize> = w_text
            .iter()
            .map(|r| unicode_width::UnicodeWidthStr::width(r.as_str()))
            .collect();
        assert!(
            w_widths.windows(2).all(|w| w[0] == w[1]),
            "misaligned wrapped widths {w_widths:?}:\n{w_joined}"
        );
        // Untagged block uses uniform code_block fg rather than syn_number orange.
        let has_orange_num = wrapped[1..wrapped.len() - 1]
            .iter()
            .flat_map(|r| r.iter())
            .any(|s| s.style.fg == Some(th.syn_number));
        assert!(
            !has_orange_num,
            "untagged plain-text fence must not apply syn_number highlighting"
        );
    }

    #[test]
    fn inline_diff_spans_highlights_only_changed_segment() {
        let (old_r, new_r) = inline_diff_spans("let count = 10;", "let count = 20;");
        assert_eq!(old_r, Some((12, 13)));
        assert_eq!(new_r, Some((12, 13)));
        let (same_old, same_new) = inline_diff_spans("identical", "identical");
        assert!(same_old.is_none() && same_new.is_none());
    }

    #[test]
    fn status_bar_shows_context_gauge_and_right_aligned_runtime_facts() {
        let mut app = App::new();
        app.open_tab(1, "s");
        {
            let s = app.active_tab_mut().unwrap().pane_mut().status_mut();
            s.context_tokens = 400_000;
            s.context_window = 1_000_000;
            s.cache_read = 80_000;
            s.cache_hit_pct = 82.0;
        }
        let mut chrome = Chrome::new("/tmp".into(), "test-model".into());
        chrome.vim = true;
        chrome.theme = "nord".into();
        let rows = screen(&mut app, &mut chrome, 110, 24);
        let status = rows.last().unwrap();
        assert!(status.starts_with(" 40% ctx"), "{status:?}");
        assert!(
            status.contains("■■■■■■"),
            "expected font-height context gauge: {status:?}"
        );
        assert!(
            status.contains("✦ cache 82%"),
            "expected cache hit rate: {status:?}"
        );
        assert!(status.contains("VIM"), "expected VIM badge: {status:?}");
        assert!(
            status.contains("◈ nord"),
            "expected non-default theme pill: {status:?}"
        );
        assert!(
            !status.contains("test-model"),
            "must still never repeat model: {status:?}"
        );
    }

    #[test]
    fn composer_highlights_attachment_chips_and_focus_states() {
        let mut app = App::new();
        app.open_tab(1, "s");
        app.pane_for(1)
            .unwrap()
            .insert_str("look at [Image #1] and [main.rs]");
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let buf = screen_colored(&mut app, &mut chrome, 80, 20);
        let rows: Vec<String> = (0..20).map(|y| row_text(&buf, y, 80)).collect();
        let top = composer_top(&rows).expect("composer");
        let y = (top + 1) as u16;
        let x_img = rows[top + 1].find("[Image #1]").expect("image chip") as u16;
        assert_eq!(buf[(x_img, y)].fg, Theme::NIGHT.info);
        assert!(buf[(x_img, y)].modifier.contains(Modifier::BOLD));
        let x_prompt = rows[top + 1].find('›').expect("prompt") as u16;
        assert_eq!(buf[(x_prompt, y)].fg, Theme::NIGHT.accent);
    }

    #[test]
    fn finished_edit_call_renders_right_aligned_diff_without_duration() {
        let diff = modu_protocol::FileDiffView {
            added: 3,
            removed: 1,
            created: false,
            omitted: 0,
            lines: Vec::new(),
        };
        let call = Call {
            name: "Edit",
            headline: "Edit(src/main.rs)",
            status: ToolStatus::Ok,
            preview: Vec::new(),
            diff: Some(&diff),
        };
        let lines = call_heading(Theme::NIGHT, &call, 70, 0);
        let row: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(row.contains("Edit(src/main.rs)"), "{row:?}");
        assert!(row.contains("✓ +3 -1"), "{row:?}");
        assert!(
            !row.contains("ms"),
            "tool rows must not show elapsed time: {row:?}"
        );
    }

    #[test]
    fn bash_call_has_no_elapsed_time_badge() {
        let call = Call {
            name: "Bash",
            headline: "Bash(cargo test -p modu-tui)",
            status: ToolStatus::Ok,
            preview: Vec::new(),
            diff: None,
        };
        let lines = call_heading(Theme::NIGHT, &call, 70, 0);
        let row: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(row.contains("Bash(cargo test -p modu-tui)"), "{row:?}");
        assert!(
            !row.contains("ms"),
            "Bash row must not show elapsed time: {row:?}"
        );
        assert!(
            !row.contains('✓'),
            "Bash row must not keep a right-side timing badge: {row:?}"
        );
        assert!(call_badge(Theme::NIGHT, &call).is_empty());
    }

    #[test]
    fn modal_dims_backdrop_and_picker_shows_match_count_and_bold_keycaps() {
        let (mut app, mut chrome) = tab_with_two_turns();
        let items = vec![
            PickItem {
                label: "alpha".into(),
                hint: "first".into(),
                id: "a".into(),
            },
            PickItem {
                label: "beta".into(),
                hint: "second".into(),
                id: "b".into(),
            },
            PickItem {
                label: "gamma".into(),
                hint: "third".into(),
                id: "g".into(),
            },
        ];
        chrome.overlay = Overlay::Pick {
            picker: Picker::new("pick", items, "a"),
            action: PickAction::SetModel,
        };
        let buf = screen_colored(&mut app, &mut chrome, 100, 24);
        // Corner cell outside modal gets DIM backdrop.
        assert!(buf[(0, 0)].modifier.contains(Modifier::DIM));
        let rows: Vec<String> = (0..24).map(|y| row_text(&buf, y, 100)).collect();
        let joined = rows.join("\n");
        assert!(
            joined.contains("2/3") || joined.contains("3/3"),
            "expected match counter:\n{joined}"
        );
        // Footer keycap `Enter` is bold.
        let footer_y = rows
            .iter()
            .position(|r| r.contains("Enter use"))
            .expect("footer row");
        let enter_byte = rows[footer_y].find("Enter").expect("Enter keycap");
        let enter_x = unicode_width::UnicodeWidthStr::width(&rows[footer_y][..enter_byte]) as u16;
        assert!(
            buf[(enter_x, footer_y as u16)]
                .modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn overflowing_scrollback_draws_scrollbar_and_streaming_pill_when_scrolled_up() {
        let (mut app, mut chrome) = tab_with_numbered_lines(40);
        app.set_state(1, TabState::Streaming);
        // Prime initial viewport, then scroll up so we are detached from bottom while streaming.
        let _ = screen(&mut app, &mut chrome, 80, 24);
        app.active_tab_mut().unwrap().pane_mut().scroll_up(5);
        let rows = screen(&mut app, &mut chrome, 80, 24);
        let joined = rows.join("\n");
        assert!(
            rows[..18].iter().any(|r| r.ends_with('┃')),
            "expected 1-column scrollbar thumb:\n{joined}"
        );
        assert!(
            joined.contains("↓ streaming below · ctrl+end"),
            "expected unread streaming pill:\n{joined}"
        );
    }
}
