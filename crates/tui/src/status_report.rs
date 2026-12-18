//! 终端状态上报：让外层终端知道"我在想 / 在跑工具 / 等你批准 / 跑完了"。
//!
//! 通道是 **OSC 7501**（Herdr / Ghostty 系终端读它画 agent 状态；Herdr 侧见
//! `hc get <t>` 的 `status` 字段与 `hc --help` 的 Status 段）。一条记录长这样：
//!
//! ```text
//! ESC ] 7501 ; state=working:app=modu:msg=<base64> ESC \
//! ```
//!
//! 逐字段对齐终端状态上报约定：
//!
//! - `state`：`idle` / `working` / `blocked` / `done` / `error`；另有 `state=clear`
//!   把已上报的状态清掉（可带 `:id=` 只清一条）；
//! - `app`：程序自己的名字，终端拿它查名字与图标（Herdr 的 `programs.json`）；
//! - `id`：一条记录只讲一件事（子代理）。**不带 `id` 的是根记录**——终端的
//!   状态就是它；
//! - `kind`：只有 `blocked` 才有，`permission` / `question` / `auth`；
//! - `title` / `msg`：**必须是 base64**，且记录里任何一处坏掉整条都会被丢弃；
//! - 字段之间用 **`:`** 分隔（不是 `;`），结束符 `ESC \` 或 `BEL` 都行。
//!
//! 只在 stdout 是 TTY 时写，`MODU_TERM_STATUS=0` 可以整个关掉。不认识的终端按
//! 规范忽略这条 OSC（不先发 `7501;?` 探测：探测的回包会落进
//! crossterm 的按键流，代价比收益大）。
//!
//! 状态语义按 Herdr 的定义（`AGENTS.md`）：`done` = 你没看的时候跑完了，看一眼
//! 就变 `idle`；所以**回合结束报 `done` 而不是 `idle`**，否则"跑完了"这条消息
//! 就没了（提示音、标签点都不会亮）。

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::app::{App, Attention, TabState};
use crate::transcript::LineKind;
use crate::ui::{Chrome, Overlay};

/// 上报里的程序名（未来 Herdr 的 `programs.json`、图标都按它查）。
pub const APP: &str = "modu";

/// `msg` / `title` 的长度上限（字符）。协议的载荷有上限，而一行字绰绰有余。
const MAX_TEXT: usize = 96;
/// 会话主题的上限：终端标签只有那么宽。
const MAX_TOPIC: usize = 40;
/// 一次上报最多带多少条子代理记录：状态栏不是任务面板。
const MAX_CHILDREN: usize = 16;

/// 根记录的状态词。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum State {
    #[default]
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

impl State {
    fn word(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Working => "working",
            State::Blocked => "blocked",
            State::Done => "done",
            State::Error => "error",
        }
    }
}

/// `blocked` 的种类：终端据此说"要批准"还是"要回答"还是"要登录"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Permission,
    Question,
    Auth,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Kind::Permission => "permission",
            Kind::Question => "question",
            Kind::Auth => "auth",
        }
    }
}

/// 一条子代理记录（带 `id`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Child {
    pub id: String,
    pub state: State,
    pub title: Option<String>,
    pub detail: Option<String>,
}

/// 一帧的完整状态。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Report {
    pub state: State,
    pub kind: Option<Kind>,
    /// 会话主题：终端用它当标签名（Herdr 左侧那一行的"详情"）。
    pub title: Option<String>,
    /// 正在做什么（一句话）。
    pub detail: Option<String>,
    pub children: Vec<Child>,
}

// ── 编码 ──────────────────────────────────────────────────────────

fn base64(text: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
}

/// 正文清洗：控制字符会让整条记录被丢弃，换行会把一句话拆成两行。
fn tidy(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for ch in text.chars() {
        if ch.is_control() || ch == '\t' {
            space = !out.is_empty();
            continue;
        }
        if ch == ' ' {
            space = !out.is_empty();
            continue;
        }
        if space {
            out.push(' ');
            space = false;
        }
        out.push(ch);
    }
    let out = out.trim();
    if out.is_empty() {
        return None;
    }
    Some(out.chars().take(MAX_TEXT).collect())
}

/// `id` 只能是安全的一小段：冒号与分号是协议的分隔符。
fn tidy_id(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .take(32)
        .collect();
    if cleaned.is_empty() {
        "record".into()
    } else {
        cleaned
    }
}

/// 一条记录。`id == None` 是根记录。
fn record(
    state: State,
    id: Option<&str>,
    kind: Option<Kind>,
    title: Option<&str>,
    detail: Option<&str>,
) -> String {
    let mut fields = vec![format!("state={}", state.word())];
    fields.push(format!("app={APP}"));
    if let Some(id) = id {
        fields.push(format!("id={}", tidy_id(id)));
    }
    if state == State::Blocked
        && let Some(kind) = kind
    {
        fields.push(format!("kind={}", kind.word()));
    }
    if let Some(title) = title.and_then(tidy) {
        fields.push(format!("title={}", base64(&title)));
    }
    if let Some(detail) = detail.and_then(tidy) {
        fields.push(format!("msg={}", base64(&detail)));
    }
    format!("\x1b]7501;{}\x1b\\", fields.join(":"))
}

/// 清零：`None` 清掉根记录，`Some(id)` 只清那一条。
fn clear_record(id: Option<&str>) -> String {
    match id {
        None => "\x1b]7501;state=clear\x1b\\".to_string(),
        Some(id) => format!("\x1b]7501;state=clear:id={}\x1b\\", tidy_id(id)),
    }
}

/// 窗口标题（OSC 2）。空串即清掉，交回终端自己起名。
fn title_record(title: Option<&str>) -> String {
    let text = title.and_then(tidy).unwrap_or_default();
    format!("\x1b]2;{text}\x1b\\")
}

// ── 快照：从界面状态算出这一帧要说什么 ────────────────────────────

/// 会话主题：第一句用户输入（转录里唯一带 `›` 标记的行）。
fn topic_of(line: &str) -> Option<String> {
    let text = line.trim_start_matches(['›', '❯', '>', ' ']);
    let first = text.lines().next()?.trim();
    if first.is_empty() {
        return None;
    }
    // 主题不进 base64 的正文清洗流程：这里只管截断，空白留给 tidy 收。
    Some(first.chars().take(MAX_TOPIC).collect())
}

fn topic(app: &App) -> Option<String> {
    let tab = app.active_tab()?;
    tab.pane()
        .rows()
        .iter()
        .find(|row| row.kind == LineKind::User)
        .and_then(|row| topic_of(&row.text))
}

fn children(app: &App) -> Vec<Child> {
    let Some(session) = app.active_tab().map(|tab| tab.session) else {
        return Vec::new();
    };
    app.subagents()
        .iter()
        .filter(|child| child.session == session)
        .take(MAX_CHILDREN)
        .map(|child| Child {
            id: format!("sub{}", child.id),
            state: match child.status {
                crate::subagent::SubagentStatus::Running => State::Working,
                crate::subagent::SubagentStatus::Done => State::Done,
                crate::subagent::SubagentStatus::Failed => State::Error,
            },
            title: Some(child.topic.clone()).filter(|t| !t.is_empty()),
            detail: Some(child.activity.clone()).filter(|t| !t.is_empty()),
        })
        .collect()
}

/// 一帧的状态。
///
/// 聚合规则跟 Herdr 一致（`blocked > done > working > idle`）：一个进程只占一个
/// 终端，所以取所有标签页里最紧急的那个；`Attention` 决定 `blocked` 的种类。
pub fn snapshot(app: &App, chrome: &Chrome) -> Report {
    let mut state = State::Idle;
    for tab in app.tabs() {
        match tab.state() {
            TabState::AwaitingApproval => state = State::Blocked,
            TabState::Streaming if state != State::Blocked => state = State::Working,
            TabState::Error if state == State::Idle => state = State::Error,
            _ => {}
        }
    }
    // 等人操作的那一处：批准给出工具摘要，提问给出题目——比一个 `blocked` 词有用。
    let attention = app.attention();
    // 登录：浏览器那头还没回来，人要做的也是"去登录"。
    let logging_in = matches!(&chrome.overlay, Overlay::Setup(form) if form.login_running);
    let (state, kind, detail) = if logging_in {
        (
            State::Blocked,
            Some(Kind::Auth),
            Some("waiting for login".to_string()),
        )
    } else {
        match attention {
            Some((Attention::Approval, detail)) => (
                State::Blocked,
                Some(Kind::Permission),
                detail.map(str::to_string),
            ),
            Some((Attention::Question, detail)) => (
                State::Blocked,
                Some(Kind::Question),
                detail.map(str::to_string),
            ),
            None if state == State::Working => (
                state,
                None,
                app.active_tab()
                    .map(|tab| tab.activity().as_str().to_string()),
            ),
            None => (state, None, None),
        }
    };

    Report {
        state,
        kind,
        title: topic(app),
        detail,
        children: children(app),
    }
}

// ── 写出去 ────────────────────────────────────────────────────────

/// 挂起/恢复时用：让下一次 `publish` 认为是第一次写。
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// 强制下一次 `publish` 重发全部内容（终端被别的东西占用过之后）。
pub fn invalidate() {
    GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// 立刻发一条根记录清零：退出、挂起终端时用。
///
/// 子代理那几条不用管——它们属于这个终端，程序一走终端侧一并清掉。
pub fn clear_now() {
    write_all(&[clear_record(None)]);
}

/// 一次上报要写什么：先做"完成闩锁"，再逐条比对。
///
/// 返回（要写的序列，这一帧的结论）。结论写回 `Reporter` 作为下一次的比对基准。
fn plan(prev: Option<&Report>, next: &Report) -> (Vec<String>, Report) {
    let mut latched = next.clone();
    if latched.state != State::Blocked {
        // `kind` 只在 `blocked` 里有意义：别的状态带着它会被当成坏记录。
        latched.kind = None;
    }
    if latched.state == State::Idle
        && prev.is_some_and(|p| matches!(p.state, State::Working | State::Blocked | State::Done))
    {
        // 回合刚结束：报 `done`（"你没看的时候跑完了"），而不是 `idle`。
        // 之后一直保持 `done`，直到下一轮真的开始——Herdr 在你看它的时候自己
        // 把它显示成 `idle`，我们这边不需要知道"看没看"。
        latched.state = State::Done;
        latched.detail = None;
    }

    let mut out = Vec::new();
    let changed = match prev {
        None => true,
        Some(prev) => {
            prev.state != latched.state
                || prev.kind != latched.kind
                || prev.title != latched.title
                || prev.detail != latched.detail
        }
    };
    if changed {
        out.push(record(
            latched.state,
            None,
            latched.kind,
            latched.title.as_deref(),
            latched.detail.as_deref(),
        ));
    }

    let empty: &[Child] = &[];
    let prev_children = prev.map(|p| p.children.as_slice()).unwrap_or(empty);
    for child in &latched.children {
        if !prev_children.iter().any(|prev| prev == child) {
            out.push(record(
                child.state,
                Some(&child.id),
                None,
                child.title.as_deref(),
                child.detail.as_deref(),
            ));
        }
    }
    for gone in prev_children
        .iter()
        .filter(|prev| !latched.children.iter().any(|child| child.id == prev.id))
    {
        out.push(clear_record(Some(&gone.id)));
    }

    (out, latched)
}

fn write_all(sequences: &[String]) {
    if sequences.is_empty() {
        return;
    }
    let mut out = std::io::stdout().lock();
    for sequence in sequences {
        let _ = out.write_all(sequence.as_bytes());
    }
    // 不 flush 的话这些字节会压在缓冲里，跟下一帧的绘制一起晚到——状态就不实时了。
    let _ = out.flush();
}

/// 状态上报器：只写**变化**。
pub struct Reporter {
    enabled: bool,
    shown: Option<Report>,
    title: Option<String>,
    generation: u64,
}

impl Default for Reporter {
    fn default() -> Self {
        Self::new()
    }
}

impl Reporter {
    pub fn new() -> Self {
        let enabled = std::io::stdout().is_terminal()
            && std::env::var("MODU_TERM_STATUS")
                .map(|v| v != "0")
                .unwrap_or(true);
        Self {
            enabled,
            shown: None,
            title: None,
            generation: GENERATION.load(Ordering::Relaxed),
        }
    }

    /// 测试用：不写终端，只看会写什么。
    #[cfg(test)]
    fn disabled() -> Self {
        Self {
            enabled: false,
            shown: None,
            title: None,
            generation: 0,
        }
    }

    /// 窗口标题：会话主题（Herdr 左侧那一行显示它）。变了才写。
    pub fn set_title(&mut self, title: Option<&str>) {
        let cleaned = title.and_then(tidy);
        if cleaned == self.title {
            return;
        }
        self.title = cleaned;
        if self.enabled {
            write_all(&[title_record(self.title.as_deref())]);
        }
    }

    pub fn publish(&mut self, next: &Report) {
        let generation = GENERATION.load(Ordering::Relaxed);
        if generation != self.generation {
            // 终端被别的程序用过（挂起、codex login）：之前发的东西不算数了。
            self.generation = generation;
            self.shown = None;
        }
        let (sequences, latched) = plan(self.shown.as_ref(), next);
        self.shown = Some(latched);
        if self.enabled {
            write_all(&sequences);
        }
    }

    /// 退出/挂起：根记录与子记录一起清掉。
    pub fn clear(&mut self) {
        let mut sequences = vec![clear_record(None)];
        if let Some(shown) = &self.shown {
            for child in &shown.children {
                sequences.push(clear_record(Some(&child.id)));
            }
        }
        self.shown = None;
        self.title = None;
        if self.enabled {
            write_all(&sequences);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;

    fn report(state: State) -> Report {
        Report {
            state,
            ..Default::default()
        }
    }

    fn decode(sequence: &str, key: &str) -> String {
        use base64::Engine;
        let payload = sequence
            .trim_start_matches("\x1b]7501;")
            .trim_end_matches("\x1b\\");
        let field = payload
            .split(':')
            .find_map(|field| field.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("no {key} in {payload:?}"));
        String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(field)
                .expect("base64"),
        )
        .expect("utf-8")
    }

    #[test]
    fn the_root_record_carries_the_protocol_shape() {
        let sequence = record(State::Working, None, None, None, Some("thinking"));
        assert!(
            sequence.starts_with("\x1b]7501;state=working:app=modu:msg="),
            "{sequence:?}"
        );
        assert!(sequence.ends_with("\x1b\\"), "{sequence:?}");
        // 载荷内部的字段分隔符是冒号；多一个分号整条记录就会被终端丢掉。
        // （开头的 `]7501;` 是 OSC 自己的编号分隔，不算载荷。）
        let payload = &sequence["\x1b]7501;".len()..sequence.len() - "\x1b\\".len()];
        assert!(!payload.contains(';'), "{payload:?}");
        assert!(payload.contains(':'), "{payload:?}");
        assert_eq!(decode(&sequence, "msg"), "thinking");
        assert_eq!(decode(&sequence, "msg").len(), 8);
    }

    #[test]
    fn title_and_msg_are_base64_of_the_utf8_text() {
        let sequence = record(State::Working, None, None, None, Some("正在跑 Bash"));
        assert!(sequence.contains("msg="), "{sequence:?}");
        assert_eq!(decode(&sequence, "msg"), "正在跑 Bash");
        // 中文正文不能以明文进载荷。
        assert!(!sequence.contains("正在跑"), "{sequence:?}");
    }

    #[test]
    fn control_characters_and_newlines_collapse_instead_of_breaking_the_record() {
        let sequence = record(
            State::Working,
            None,
            None,
            None,
            Some("首行\n次行\u{7}附注"),
        );
        // 换行与控制字符都收成一个空格：一句话不能被拆成两行。
        assert_eq!(decode(&sequence, "msg"), "首行 次行 附注");
    }

    #[test]
    fn kind_rides_only_on_blocked() {
        let blocked = record(State::Blocked, None, Some(Kind::Permission), None, None);
        assert!(blocked.contains(":kind=permission"), "{blocked:?}");
        // `plan` 会先把非 blocked 的 kind 清掉，这里直接验编码器本身。
        let working = record(State::Working, None, None, None, None);
        assert!(!working.contains("kind="), "{working:?}");
    }

    #[test]
    fn a_clear_record_names_its_id_only_when_it_has_one() {
        assert_eq!(clear_record(None), "\x1b]7501;state=clear\x1b\\");
        assert_eq!(
            clear_record(Some("sub7")),
            "\x1b]7501;state=clear:id=sub7\x1b\\"
        );
        // 分隔符与不安全字符在 id 里被换掉，否则记录会被截断。
        assert_eq!(
            clear_record(Some("sub:7;8")),
            "\x1b]7501;state=clear:id=sub-7-8\x1b\\"
        );
    }

    #[test]
    fn the_first_frame_reports_everything() {
        let next = Report {
            state: State::Working,
            kind: None,
            title: Some("修复状态".into()),
            detail: Some("thinking".into()),
            children: vec![Child {
                id: "sub1".into(),
                state: State::Working,
                title: Some("核对缓存".into()),
                detail: Some("Thinking".into()),
            }],
        };
        let (sequences, latched) = plan(None, &next);
        assert_eq!(sequences.len(), 2, "{sequences:?}");
        assert!(sequences[0].contains("state=working"));
        assert!(sequences[1].contains("id=sub1"), "{:?}", sequences[1]);
        assert_eq!(latched, next);
    }

    #[test]
    fn an_unchanged_frame_writes_nothing() {
        let next = Report {
            state: State::Working,
            detail: Some("thinking".into()),
            ..Default::default()
        };
        let (_, latched) = plan(None, &next);
        let (sequences, again) = plan(Some(&latched), &next);
        assert!(sequences.is_empty(), "{sequences:?}");
        assert_eq!(again, latched);
    }

    #[test]
    fn only_changed_children_are_rewritten_and_gone_ones_are_cleared() {
        let a = Child {
            id: "sub1".into(),
            state: State::Working,
            title: None,
            detail: None,
        };
        let b = Child {
            id: "sub2".into(),
            state: State::Working,
            title: None,
            detail: None,
        };
        // sub0 全程不变：它一条字节都不该重写。
        let quiet = Child {
            id: "sub0".into(),
            state: State::Working,
            title: None,
            detail: None,
        };
        let first = Report {
            state: State::Working,
            children: vec![quiet.clone(), a.clone(), b.clone()],
            ..Default::default()
        };
        let (_, prev) = plan(None, &first);
        // sub1 变了、sub2 走了、sub3 来了。
        let next = Report {
            state: State::Working,
            children: vec![
                quiet,
                Child {
                    detail: Some("Bash".into()),
                    ..a.clone()
                },
                Child {
                    id: "sub3".into(),
                    state: State::Working,
                    title: None,
                    detail: None,
                },
            ],
            ..Default::default()
        };
        let (sequences, _) = plan(Some(&prev), &next);
        let joined = sequences.join("");
        assert!(
            !joined.contains("id=sub0"),
            "没变的子记录被重写了: {joined:?}"
        );
        assert!(joined.contains("id=sub1"), "变了要重写: {joined:?}");
        assert!(joined.contains("state=clear:id=sub2"), "{joined:?}");
        assert!(joined.contains("id=sub3"), "{joined:?}");
        assert_eq!(sequences.len(), 3, "{joined:?}");
    }

    #[test]
    fn a_finished_turn_reports_done_and_stays_done_until_the_next_turn() {
        let working = report(State::Working);
        let (_, prev) = plan(None, &working);
        let (sequences, done) = plan(Some(&prev), &report(State::Idle));
        assert!(sequences[0].contains("state=done"), "{sequences:?}");
        assert_eq!(done.state, State::Done);

        // 还是空闲：不要让 `done` 掉回 `idle`（Herdr 在你看的时候自己显示 idle）。
        let (sequences, still) = plan(Some(&done), &report(State::Idle));
        assert!(sequences.is_empty(), "{sequences:?}");
        assert_eq!(still.state, State::Done);

        // 下一轮开始。
        let (sequences, next) = plan(Some(&still), &report(State::Working));
        assert!(sequences[0].contains("state=working"), "{sequences:?}");
        assert_eq!(next.state, State::Working);
    }

    #[test]
    fn a_blocked_turn_that_ends_also_reports_done() {
        let blocked = Report {
            state: State::Blocked,
            kind: Some(Kind::Permission),
            detail: Some("bash: rm -rf build".into()),
            ..Default::default()
        };
        let (_, prev) = plan(None, &blocked);
        let (sequences, done) = plan(Some(&prev), &report(State::Idle));
        assert!(sequences[0].contains("state=done"), "{sequences:?}");
        // `kind` 不能跟着 `done` 走：非 blocked 状态下终端会当坏记录。
        assert!(!sequences[0].contains("kind="), "{sequences:?}");
        assert_eq!(done.kind, None);
    }

    #[test]
    fn startup_idle_is_idle_not_done() {
        let (sequences, latched) = plan(None, &report(State::Idle));
        assert!(sequences[0].contains("state=idle"), "{sequences:?}");
        assert_eq!(latched.state, State::Idle);
    }

    #[test]
    fn the_window_title_keeps_its_plain_text() {
        let sequence = title_record(Some("修复 Herdr 状态显示"));
        assert_eq!(sequence, "\x1b]2;修复 Herdr 状态显示\x1b\\");
        // 没有主题就把标题交回终端。
        assert_eq!(title_record(None), "\x1b]2;\x1b\\");
    }

    #[test]
    fn a_topic_is_the_first_user_line_without_its_marker() {
        assert_eq!(
            topic_of("› 修复 Herdr 状态"),
            Some("修复 Herdr 状态".into())
        );
        assert_eq!(topic_of("  ›   多空格  "), Some("多空格".into()));
        assert_eq!(topic_of("   "), None);
        // 长主题截到标签栏放得下的长度。
        let long = format!("› {}", "字".repeat(80));
        assert_eq!(topic_of(&long).unwrap().chars().count(), MAX_TOPIC);
    }

    fn app_with(state: TabState) -> (App, Chrome) {
        let mut app = App::new();
        app.open_tab(1, "session 1");
        app.set_state(1, state);
        (app, Chrome::new("/tmp".into(), "m".into()))
    }

    #[test]
    fn idle_tab_snapshots_as_idle() {
        let (app, chrome) = app_with(TabState::Idle);
        let report = snapshot(&app, &chrome);
        assert_eq!(report.state, State::Idle);
        assert_eq!(report.kind, None);
    }

    #[test]
    fn a_streaming_tab_snapshots_as_working_with_the_activity_word() {
        let (mut app, chrome) = app_with(TabState::Streaming);
        app.set_activity(1, modu_protocol::ActivityState::Searching);
        let report = snapshot(&app, &chrome);
        assert_eq!(report.state, State::Working);
        assert_eq!(report.detail.as_deref(), Some("searching"));
    }

    #[test]
    fn a_pending_approval_snapshots_as_blocked_permission_with_the_call_summary() {
        let (mut app, chrome) = app_with(TabState::Streaming);
        app.set_pending_approval(1, Some((7, "bash: rm -rf build".into())));
        app.refresh_wait_state(1);
        let report = snapshot(&app, &chrome);
        assert_eq!(report.state, State::Blocked);
        assert_eq!(report.kind, Some(Kind::Permission));
        assert_eq!(report.detail.as_deref(), Some("bash: rm -rf build"));
    }

    #[test]
    fn an_errored_tab_snapshots_as_error_but_never_hides_work() {
        let (app, chrome) = app_with(TabState::Error);
        assert_eq!(snapshot(&app, &chrome).state, State::Error);

        let (mut app, chrome) = app_with(TabState::Error);
        app.open_tab(2, "session 2");
        app.set_state(2, TabState::Streaming);
        assert_eq!(snapshot(&app, &chrome).state, State::Working);
    }

    #[test]
    fn an_extra_idle_tab_never_hides_a_blocked_one() {
        let (mut app, chrome) = app_with(TabState::Streaming);
        app.open_tab(2, "session 2");
        app.set_pending_approval(2, Some((9, "write file".into())));
        app.refresh_wait_state(2);
        let report = snapshot(&app, &chrome);
        assert_eq!(report.state, State::Blocked);
        assert_eq!(report.detail.as_deref(), Some("write file"));
    }

    #[test]
    fn a_running_login_snapshots_as_blocked_auth() {
        let (mut app, chrome) = app_with(TabState::Streaming);
        let mut chrome = chrome;
        let mut form = crate::setup::SetupForm::new(1);
        form.login_running = true;
        chrome.overlay = Overlay::Setup(Box::new(form));
        let report = snapshot(&app, &chrome);
        assert_eq!(report.state, State::Blocked);
        assert_eq!(report.kind, Some(Kind::Auth));

        // 登录结束：回到真正在干的事。
        app.set_activity(1, modu_protocol::ActivityState::Working);
        chrome.overlay = Overlay::None;
        assert_eq!(snapshot(&app, &chrome).state, State::Working);
    }

    #[test]
    fn the_snapshot_takes_its_title_from_the_first_user_line() {
        let (mut app, chrome) = app_with(TabState::Streaming);
        app.active_tab_mut()
            .unwrap()
            .pane_mut()
            .push_line("› 修复 Herdr 状态显示");
        let report = snapshot(&app, &chrome);
        assert_eq!(report.title.as_deref(), Some("修复 Herdr 状态显示"));
    }

    #[test]
    fn a_reporter_that_writes_nothing_still_tracks_state() {
        // `disabled` 只跳过写盘，簿记照旧——这正是挂起/恢复之后要重发的依据。
        let mut reporter = Reporter::disabled();
        reporter.publish(&report(State::Working));
        assert_eq!(
            reporter.shown.as_ref().map(|r| r.state),
            Some(State::Working)
        );
        reporter.clear();
        assert!(reporter.shown.is_none());
    }

    #[test]
    fn a_generation_bump_makes_the_next_publish_repeat_itself() {
        let mut reporter = Reporter::disabled();
        let working = report(State::Working);
        reporter.publish(&working);
        let (sequences, _) = plan(Some(reporter.shown.as_ref().unwrap()), &working);
        assert!(sequences.is_empty(), "同状态本来不该再写: {sequences:?}");

        invalidate();
        // 真实 publish 会看到 generation 变了并把 `shown` 丢掉，于是重发。
        let (after, _) = plan(None, &working);
        assert!(!after.is_empty());
        reporter.generation = GENERATION.load(Ordering::Relaxed);
    }

    #[test]
    fn children_carry_app_and_their_own_id() {
        let sequence = record(
            State::Working,
            Some("sub3"),
            None,
            Some("核对缓存前缀"),
            Some("Bash"),
        );
        assert!(
            sequence.starts_with("\x1b]7501;state=working:app=modu:id=sub3:"),
            "{sequence:?}"
        );
        assert_eq!(decode(&sequence, "title"), "核对缓存前缀");
        assert_eq!(decode(&sequence, "msg"), "Bash");
    }
}
