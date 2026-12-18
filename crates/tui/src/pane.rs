//! State and line buffer of a single session pane.
//!
//! One pane corresponds to one session. The multi-tab container is
//! [`crate::app::App`].
//!
//! # Memory design
//!
//! Keep only **rendered text lines**, not message objects, not a render AST.
//! The line buffer has a hard cap; oldest lines are dropped past it — that
//! **decouples** TUI memory from session length: a ten-hour session and a
//! freshly opened one use the same TUI memory.
//!
//! The cost is that you cannot scroll back infinitely. That is a deliberate
//! trade-off: full history should be pulled from the server by window, not
//! kept resident in the frontend.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::transcript::{self, Classifier, LineKind, Row, ScrollAnchor, Turns};

/// Line-buffer cap.
///
/// 5000 lines × ~80 chars average ≈ 400 KB, inside the 6 MB TUI budget.
/// Oldest lines are dropped past this — users almost never scroll that far.
pub const MAX_PANE_LINES: usize = 5000;

/// Status-bar data.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Status {
    pub context_tokens: u64,
    pub context_window: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cache_read_total: u64,
    /// Cache hit rate (0–100).
    pub cache_hit_pct: f64,
    pub elapsed: Duration,
    pub streaming: bool,
    pub turn_count: u32,
    pub turn_started: Option<Instant>,
    pub last_turn: Duration,
    pub session_started: Instant,
    pub input_total: u64,
    pub output_total: u64,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            context_tokens: 0,
            context_window: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            cache_read: 0,
            cache_write: 0,
            cache_read_total: 0,
            cache_hit_pct: 0.0,
            elapsed: Duration::ZERO,
            streaming: false,
            turn_count: 0,
            turn_started: None,
            last_turn: Duration::ZERO,
            session_started: Instant::now(),
            input_total: 0,
            output_total: 0,
        }
    }
}

impl Status {
    /// Context fill 0–100. `None` until both used and window are known.
    pub fn context_pct(&self) -> Option<f64> {
        if self.context_window == 0 || self.context_tokens == 0 {
            return None;
        }
        Some((self.context_tokens as f64 / self.context_window as f64 * 100.0).min(100.0))
    }

    pub fn turn_elapsed(&self) -> Duration {
        self.turn_started
            .map(|t| t.elapsed())
            .unwrap_or(self.last_turn)
    }

    pub fn session_elapsed(&self) -> Duration {
        self.session_started.elapsed()
    }

    pub fn compact_threshold(&self) -> f64 {
        80.0
    }

    /// Multi-line report for `/session-info`.
    pub fn report(&self, model: &str) -> String {
        let ctx = match self.context_pct() {
            Some(p) => format!(
                "{:.0}%  ({} / {})",
                p,
                format_tokens(self.context_tokens),
                format_tokens(self.context_window)
            ),
            None => format!("{} tok", format_tokens(self.context_tokens)),
        };
        format!(
            "session info\n\
             model          {model}\n\
             context        {ctx}\n\
             this turn      in {} · out {} · cache {:.2}% · {}\n\
             session total  in {} · out {} · {} turns · session {}\n\
             last turn      {}",
            format_tokens(self.prompt_tokens),
            format_tokens(self.completion_tokens),
            self.cache_hit_pct,
            format_duration(self.turn_elapsed()),
            format_tokens(self.input_total),
            format_tokens(self.output_total),
            self.turn_count,
            format_duration(self.session_elapsed()),
            format_duration(self.last_turn),
        )
    }
}

/// Human duration: `3.2s` / `12s` / `3m12s` / `1h04m`.
pub fn format_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 10_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else if ms < 60_000 {
        format!("{}s", ms / 1000)
    } else if ms < 3_600_000 {
        let s = ms / 1000;
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        let s = ms / 1000;
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

/// Compact token count: `890` / `4.1k` / `1.2M`.
pub fn format_tokens(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

/// 把 `500K` / `1.5M` / `500000` 读成 token 数（`/autocompact` 的参数）。
///
/// 大小写不敏感，允许下划线与逗号分隔；`k` 按 1000、`m` 按 1_000_000 算——与
/// [`format_tokens`] 同一个刻度，写进去的数和读回来的数字才是同一件事。0 不是
/// 一个阈值（那是"关"，由调用方按 `off` 处理），所以这里回 `None`。
pub fn parse_tokens(text: &str) -> Option<u64> {
    let raw: String = text
        .trim()
        .chars()
        .filter(|c| *c != '_' && *c != ',')
        .collect();
    if raw.is_empty() {
        return None;
    }
    let (digits, scale) = match raw.chars().last()? {
        'k' | 'K' => (&raw[..raw.len() - 1], 1_000f64),
        'm' | 'M' => (&raw[..raw.len() - 1], 1_000_000f64),
        c if c.is_ascii_digit() => (raw.as_str(), 1f64),
        _ => return None,
    };
    // 小数只在小数点出现时才有意义（`1.5M`）；纯整数也走这条路，避免再写一支解析。
    let value: f64 = digits.parse().ok()?;
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let tokens = value * scale;
    (tokens >= 1.0).then_some(tokens as u64)
}

/// A scroll the user asked for, in display rows.
///
/// Keys speak in display rows and only the layout can measure them, so a key
/// records what was asked for and the next frame resolves it against the
/// anchor. Moving up and then down again before a frame cancels out, which is
/// what the user sees happen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScrollRequest {
    /// Jump to the oldest row first.
    pub top: bool,
    /// Then move this many display rows; positive is toward older content.
    pub by: isize,
}

/// `n` display rows as a signed delta. Saturating rather than casting: a pane
/// asked to scroll more rows than `isize` can hold is a bug, not an overflow to
/// wrap into a scroll the other way.
fn rows_as_isize(n: usize) -> isize {
    isize::try_from(n).unwrap_or(isize::MAX)
}

/// All mutable TUI state for one pane.
#[derive(Debug)]
pub struct Pane {
    /// Committed complete lines, each already classified.
    ///
    /// The kind is stored rather than derived at render time because deriving it
    /// needs the line above, and a renderer only has the window — see
    /// [`crate::transcript`], which is where that bug is explained.
    lines: VecDeque<Row>,
    /// Fold state for classifying the next line.
    classifier: Classifier,
    /// Turn the lines being appended belong to, and the figures for each turn.
    turn: u32,
    turns: Turns,
    /// The **incomplete line** currently being accumulated.
    ///
    /// Streaming deltas can split at any position; one line may arrive in
    /// several pieces, so there needs to be an explicit "current line" —
    /// treating every fragment as a complete line produces a lot of debris.
    current: String,
    /// First receipt time of the pending line, kept across deltas and redraws.
    current_received_at_ms: Option<u64>,
    /// History windows have no event times; never stamp them with replay time.
    record_output_times: bool,
    input: String,
    /// Cursor position in **characters** (not bytes) — CJK input must move
    /// by character.
    cursor: usize,
    /// True while the viewport tracks the newest output.
    follow: bool,
    /// Where the viewport top sits, as the renderer last resolved it.
    ///
    /// [`None`] until the first frame — the renderer is the only thing that can
    /// measure display rows, so the position cannot exist before it has run.
    anchor: Option<ScrollAnchor>,
    /// A move the user asked for that the renderer has not applied yet.
    request: ScrollRequest,
    status: Status,
    /// 这份草稿里拖进来/粘贴进来的附件。草稿里只留方括号 token（`[main.rs]`），
    /// 真路径在这里——发送时才由 [`crate::attach::expand`] 换回去。
    ///
    /// 与草稿同生共死：取走或清空草稿时必须一起清掉，否则下一条消息会拿旧表
    /// 把标签展开成**上一条**消息的路径。
    attachments: Vec<crate::attach::Attachment>,
    /// 图片编号表：同一张图（按内容认）共用同一个 `imageN`。
    images: crate::attach::ImageLabels,
    /// The backend reports tool calls as structured events.
    ///
    /// Set by the first `ToolStarted`. From then on the text stream's copy of a
    /// call (`⚙ headline`, the `  │` preview, the blanks between them) is not
    /// stored: the event already put that call on screen, with its status, and
    /// two copies would draw every call twice.
    structured_tools: bool,
    /// Row cap. A tab keeps `MAX_PANE_LINES`; a child's framed view keeps far
    /// fewer, since up to `MAX_SUBAGENTS` of them live at once.
    cap: usize,
}

impl Default for Pane {
    fn default() -> Self {
        Self::new()
    }
}

impl Pane {
    pub fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            classifier: Classifier::new(),
            turn: 0,
            turns: Turns::default(),
            current: String::new(),
            current_received_at_ms: None,
            record_output_times: false,
            input: String::new(),
            cursor: 0,
            follow: true,
            anchor: None,
            request: ScrollRequest::default(),
            status: Status::default(),
            attachments: Vec::new(),
            images: crate::attach::ImageLabels::default(),
            structured_tools: false,
            cap: MAX_PANE_LINES,
        }
    }

    /// A pane that keeps at most `cap` rows (oldest dropped first).
    pub fn with_cap(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            ..Self::new()
        }
    }

    // ── Structured tool calls ──

    /// A call started: put it on screen now, running.
    pub fn tool_started(&mut self, call_id: String, name: String, headline: String) {
        self.structured_tools = true;
        self.push_tool(transcript::ToolInfo::running(call_id, name, headline));
    }

    /// Append a call row. The text is `⚙ headline` and goes through the
    /// classifier, so the fold state is the same as if the text had streamed —
    /// the blank lines after it stay with the tool block.
    pub fn push_tool(&mut self, info: transcript::ToolInfo) {
        if !self.current.is_empty() {
            self.commit_current();
        }
        let text = format!("⚙ {}", info.headline);
        // Advance the fold as the streamed line would, but the row is a call
        // whatever the fold says: inside an unclosed ``` fence the classifier
        // reads `⚙` as reply text, and a call drawn as prose is the wrong thing.
        let _ = self.classifier.classify(&text);
        let mut row = Row::new(text, LineKind::Tool, self.turn);
        row.received_at_ms = self.record_output_times.then(transcript::wall_clock_ms);
        row.tool = Some(Box::new(info));
        self.lines.push_back(row);
        self.trim();
    }

    /// A call finished: record its outcome on the row that announced it.
    ///
    /// Matched by id against the newest *running* call with that id, because
    /// `RunActions` reuses short action ids (`1`, `2`) across calls.
    pub fn tool_finished(
        &mut self,
        call_id: &str,
        ok: bool,
        preview: &str,
        diff: Option<modu_protocol::FileDiffView>,
    ) {
        if let Some(info) = self
            .lines
            .iter_mut()
            .rev()
            .filter_map(|r| r.tool.as_deref_mut())
            .find(|t| t.call_id == call_id && t.status == transcript::ToolStatus::Running)
        {
            info.status = if ok {
                transcript::ToolStatus::Ok
            } else {
                transcript::ToolStatus::Failed
            };
            info.preview = transcript::preview_lines(preview);
            info.diff = diff;
        }
    }

    /// The turn is over: nothing it started is still running.
    pub fn settle_tools(&mut self) {
        for info in self.lines.iter_mut().filter_map(|r| r.tool.as_deref_mut()) {
            if info.status == transcript::ToolStatus::Running {
                info.status = transcript::ToolStatus::Unknown;
            }
        }
    }

    /// Whether this pane draws calls from structured events.
    pub fn structured_tools(&self) -> bool {
        self.structured_tools
    }

    /// The text copy of a call, which the structured row already shows.
    ///
    /// By kind for the common case. By text as well, for a `⚙ headline` the
    /// classifier filed as reply text (an unclosed fence above it): it is still
    /// the copy of a call that is on screen, so it must not show twice.
    fn is_text_copy_of_tool(&self, kind: LineKind, text: &str) -> bool {
        if !self.structured_tools {
            return false;
        }
        if kind == LineKind::Tool {
            return true;
        }
        let Some(headline) = text.trim().strip_prefix('⚙') else {
            return false;
        };
        let headline = headline.trim();
        self.lines
            .iter()
            .rev()
            .take(64)
            .filter_map(|r| r.tool.as_deref())
            .any(|t| t.headline == headline)
    }

    /// 草稿里现在的附件（渲染消息区的外框用）。
    pub fn attachments(&self) -> &[crate::attach::Attachment] {
        &self.attachments
    }

    /// 把附件放回草稿（从队列里召回一条消息时用）。
    ///
    /// 必须带着表一起回来：正文里只有短标签，表丢了就再也换不回真路径，
    /// 发出去的就是 `[main.rs]` 这种模型看不懂的字面量。
    pub fn restore_attachments(&mut self, items: Vec<crate::attach::Attachment>) {
        for item in items.iter().filter(|i| i.image) {
            self.images.remember(&item.path, &item.label);
        }
        self.attachments.extend(items);
    }

    /// Open a new turn. Called when the user submits a prompt, and when a window
    /// fetch replays history.
    ///
    /// Deliberately separate from [`Self::mark_turn_start`], which is *also*
    /// called when a turn resumes after an approval was granted: hanging turn
    /// identity off that one would split an approved turn in two, and the
    /// collapsed view would show two summaries for a single reply.
    pub fn begin_turn(&mut self) {
        self.turn = self.turn.saturating_add(1);
        self.turns.open(self.turn);
        self.record_output_times = true;
    }

    pub(crate) fn begin_restored_turn(&mut self) {
        self.begin_turn();
        self.record_output_times = false;
    }

    /// Suppress replay-time clocks, then allow subsequent live deltas again.
    pub(crate) fn replay_history(&mut self, replay: impl FnOnce(&mut Self)) {
        self.record_output_times = false;
        replay(self);
        self.record_output_times = true;
    }

    /// Record the moment the user's message was put on the wire.
    ///
    /// A user prompt and the model's reply share one turn id so they collapse
    /// together, but they do not finish at the same time. The prompt is done
    /// when submission succeeds; the reply is done when `TurnComplete` lands.
    pub(crate) fn mark_user_message_sent(&mut self) {
        let sent_at_ms = transcript::wall_clock_ms();
        let turn = self.turn;
        for row in &mut self.lines {
            if row.turn == turn && row.kind == LineKind::User {
                row.received_at_ms = Some(sent_at_ms);
            }
        }
    }

    /// Close a turn the harness answered itself (a slash command).
    ///
    /// Unlike [`Self::finish_turn`] this records no figures and does not count
    /// the exchange as a model turn — no model ran, and letting it into
    /// `turn_count` and the token totals would misreport the session.
    pub fn finish_local_turn(&mut self) {
        self.commit_pending_line();
        self.settle_tools();
        let _ = self.turns.close_untimed();
    }

    pub fn mark_turn_start(&mut self) {
        self.record_output_times = true;
        let s = self.status_mut();
        s.streaming = true;
        s.turn_started = Some(Instant::now());
    }

    pub fn finish_turn(&mut self, prompt: u64, completion: u64, cache_read: u64, cache_write: u64) {
        self.finish_turn_with_model_time(prompt, completion, cache_read, cache_write, 0);
    }

    /// Finish a turn and record how long the model actually ran (tool execution excluded),
    /// which is the denominator for the footer's average TPS.
    pub fn finish_turn_with_model_time(
        &mut self,
        prompt: u64,
        completion: u64,
        cache_read: u64,
        cache_write: u64,
        model_ms: u64,
    ) {
        // The final delta may lack a newline. Commit it with its original
        // receipt time; completing the turn must never redate prior output.
        self.commit_pending_line();
        let took = self.status.turn_started.take().map(|start| start.elapsed());
        let s = &mut self.status;
        if let Some(d) = took {
            s.last_turn = d;
            s.elapsed = d;
        }
        s.streaming = false;
        s.turn_count = s.turn_count.saturating_add(1);
        s.prompt_tokens = prompt;
        s.completion_tokens = completion;
        s.cache_read = cache_read;
        s.cache_write = cache_write;
        s.input_total = s.input_total.saturating_add(prompt);
        s.output_total = s.output_total.saturating_add(completion);
        // UsageView.prompt_tokens is already the full input total from the provider.
        s.cache_read_total = s.cache_read_total.saturating_add(cache_read);
        s.cache_hit_pct = if prompt > 0 {
            cache_read as f64 / prompt as f64 * 100.0
        } else {
            0.0
        };
        self.settle_tools();
        // Only ContextUsage updates context_tokens; a completed drive may contain
        // many model requests, whose summed input is not the current context.
        // Closing the turn is what makes the collapsed view condense: until
        // this moment every assistant segment of the turn stays on screen, so
        // text never disappears in the middle of a reply (see `transcript`).
        let _ = self.turns.close(
            took.map_or(0, |d| d.as_millis().min(u32::MAX as u128) as u32),
            completion.min(u32::MAX as u64) as u32,
            model_ms.min(u32::MAX as u64) as u32,
        );
    }

    fn commit_pending_line(&mut self) {
        if !self.current.is_empty() {
            self.commit_current();
        }
    }

    /// Committed rows.
    pub fn rows(&self) -> &VecDeque<Row> {
        &self.lines
    }

    /// Replace the trailing row when it belongs to the same notice family.
    ///
    /// A retry burst is one story told several times: `[retry 1/5] …`, `[retry 2/5] …`. The newest
    /// attempt supersedes the previous one instead of stacking rows that all say the same thing.
    /// `family` is the literal prefix to match (`"[retry"`); `false` means "not that family", so
    /// the caller pushes a new row.
    pub fn replace_trailing_notice(&mut self, family: &str, text: &str) -> bool {
        let Some(last) = self.lines.back_mut() else {
            return false;
        };
        if family.is_empty() || !last.text.starts_with(family) {
            return false;
        }
        last.text = text.to_string();
        last.received_at_ms = self.record_output_times.then(transcript::wall_clock_ms);
        true
    }

    /// Figures recorded for each turn still present in the buffer.
    pub fn turns(&self) -> &Turns {
        &self.turns
    }

    /// Turn the next appended line will belong to.
    pub fn turn(&self) -> u32 {
        self.turn
    }

    /// The most recent tool call of the running turn, as the transcript shows it.
    pub fn current_tool(&self) -> Option<&str> {
        let turn = self.open_turn()?;
        self.lines
            .iter()
            .rev()
            .take_while(|r| r.turn == turn)
            .find(|r| r.kind == LineKind::Tool && r.text.trim_start().starts_with('⚙'))
            .map(|r| r.text.as_str())
    }

    /// Tool calls made by the running turn.
    pub fn current_tool_calls(&self) -> usize {
        let Some(turn) = self.open_turn() else {
            return 0;
        };
        self.lines
            .iter()
            .rev()
            .take_while(|r| r.turn == turn)
            .filter(|r| r.text.trim_start().starts_with('⚙'))
            .count()
    }

    /// The turn still being appended to, or `None` when the last one has closed.
    ///
    /// The collapsed view keys off this: a running turn shows everything it has
    /// so far, a finished one condenses. Answering with the raw turn counter
    /// would report the last turn as open forever.
    pub fn open_turn(&self) -> Option<u32> {
        self.turns.last().filter(|t| !t.closed).map(|t| t.id)
    }

    /// Incomplete line currently being accumulated.
    pub fn current_line(&self) -> &str {
        &self.current
    }

    /// The streaming line as a row, or `None` when nothing is pending.
    ///
    /// Classified on demand rather than stored: it is a single line, and its
    /// kind may legitimately change as more text arrives — `[Goal sto` reads as
    /// assistant text until it completes into a system line.
    pub fn pending(&self) -> Option<Row> {
        if self.current.is_empty() {
            return None;
        }
        let mut c = self.classifier;
        let kind = c.classify(&self.current);
        if self.is_text_copy_of_tool(kind, &self.current) {
            return None;
        }
        let mut row = Row::new(self.current.clone(), kind, self.turn);
        row.received_at_ms = self.current_received_at_ms;
        Some(row)
    }

    pub fn input(&self) -> &str {
        &self.input
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Move the cursor to a **char index**, clamped to the draft.
    ///
    /// Vertical movement computes its target from the wrapped layout
    /// ([`crate::composer`]), which is derived from text that may have changed
    /// since; an index past the end would slice the input out of bounds on the
    /// next edit. Clamping here keeps that guarantee in one place.
    pub fn set_cursor(&mut self, char_idx: usize) {
        self.cursor = char_idx.min(self.char_len());
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    pub fn status_mut(&mut self) -> &mut Status {
        &mut self.status
    }

    // ── Output ──

    /// Append a complete line.
    pub fn push_line(&mut self, line: impl Into<String>) {
        self.push_line_at(line, transcript::wall_clock_ms());
    }

    pub(crate) fn push_line_at(&mut self, line: impl Into<String>, received_at_ms: u64) {
        if !self.current.is_empty() {
            self.commit_current();
        }
        let text = line.into();
        let kind = self.classifier.classify(&text);
        if self.is_text_copy_of_tool(kind, &text) {
            return;
        }
        let mut row = Row::new(text, kind, self.turn);
        row.received_at_ms = self.record_output_times.then_some(received_at_ms);
        self.lines.push_back(row);
        self.trim();
    }

    /// 附件说明行：`└ [Image #1]`，每条消息的这一组排在正文之后。
    ///
    /// 说明行是**行**，不是别的东西：消息区的一行就是一行，它跟着用户消息
    /// 同生共死（同一个 turn、同一个 kind），折叠视图不会把它丢掉。
    pub fn push_attachment_lines(&mut self, items: &[crate::attach::Attachment]) {
        if items.is_empty() {
            return;
        }
        if !self.current.is_empty() {
            self.commit_current();
        }
        for item in items {
            let mut row = Row::frame(format!("└ {}", item.chip()), self.turn);
            row.received_at_ms = self.record_output_times.then(transcript::wall_clock_ms);
            self.lines.push_back(row);
        }
        self.trim();
    }

    /// 把欢迎页标识写进消息区：第一次发消息时调用，位置属于第 0 轮。
    ///
    /// 欢迎页标识发出第一句后仍留在上方，随对话滚走。这里存的是
    /// **生成标识所需的三个输入**（模型、档位、目录），不是画好的文本：
    /// 颜色和排版由 `ui` 决定，行里只放事实。返回是否真的落下——已经有
    /// 内容的会话（恢复的历史、已经说过话的标签页）不再补一块。
    pub fn push_banner(&mut self, cwd: &str, model: &str, effort: &str) -> bool {
        if !self.lines.is_empty() {
            return false;
        }
        // 没有收到时刻：横幅不是输出，不参与时钟。
        self.lines.push_back(Row::new(
            format!("{model}\n{effort}\n{cwd}"),
            LineKind::Banner,
            0,
        ));
        true
    }

    /// Append a streaming text fragment, splitting internally on newlines.
    ///
    /// Semantics: a line is committed only on newline; the last fragment stays
    /// in `current` waiting for more.
    pub fn push_text(&mut self, text: &str) {
        self.push_text_at(text, transcript::wall_clock_ms());
    }

    pub(crate) fn push_text_at(&mut self, text: &str, received_at_ms: u64) {
        let mut first = true;
        for segment in text.split('\n') {
            if !first {
                self.commit_current();
            }
            first = false;
            if !segment.is_empty() && self.record_output_times {
                self.current_received_at_ms.get_or_insert(received_at_ms);
            }
            self.current.push_str(segment);
        }
        self.trim();
    }

    fn commit_current(&mut self) {
        let text = std::mem::take(&mut self.current);
        let kind = self.classifier.classify(&text);
        let received_at_ms = self.current_received_at_ms.take();
        if self.is_text_copy_of_tool(kind, &text) {
            return;
        }
        let mut row = Row::new(text, kind, self.turn);
        row.received_at_ms = received_at_ms;
        self.lines.push_back(row);
        self.trim();
    }

    fn trim(&mut self) {
        let mut dropped = 0usize;
        while self.lines.len() > self.cap {
            self.lines.pop_front();
            dropped += 1;
        }
        if dropped == 0 {
            return;
        }
        // The anchor names a row index, so it has to move with the content
        // rather than be invalidated by the drop — otherwise a reader at the
        // top of a full buffer would be thrown to the bottom every time an old
        // line fell off.
        if let Some(a) = self.anchor {
            self.anchor = Some(a.shifted(dropped));
        }
        // Turn figures outlive the rows they describe unless they are dropped
        // here, and the collapsed view looks them up by turn id — a stale entry
        // would print a summary for a turn with nothing left on screen.
        match self.lines.front() {
            Some(oldest) => self.turns.retain_from(oldest.turn),
            None => self.turns.clear(),
        }
    }

    // ── Input editing ──

    pub fn insert_char(&mut self, c: char) {
        let byte = self.byte_index(self.cursor);
        self.input.insert(byte, c);
        self.cursor += 1;
    }

    /// Insert text that came from outside the keyboard — a paste, a drag, a drop.
    ///
    /// 路径在这里就换成短标签：用户看到的是 `[main.rs]`，不是六十几个字符的
    /// `/Users/…`。输入框因此不必懂附件——它拿到的就是普通文本，光标、折行、
    /// 高度计算全都照旧。
    pub fn insert_str(&mut self, s: &str) {
        let (text, items) = crate::attach::shorthand(s, &mut self.images);
        self.attachments.extend(items);
        let byte = self.byte_index(self.cursor);
        self.input.insert_str(byte, &text);
        self.cursor += text.chars().count();
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let end = self.byte_index(self.cursor);
        let start = self.byte_index(self.cursor - 1);
        self.input.replace_range(start..end, "");
        self.cursor -= 1;
    }

    pub fn delete_forward(&mut self) {
        if self.cursor >= self.char_len() {
            return;
        }
        let start = self.byte_index(self.cursor);
        let end = self.byte_index(self.cursor + 1);
        self.input.replace_range(start..end, "");
    }

    pub fn move_cursor_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_cursor_right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.char_len());
    }

    pub fn move_cursor_home(&mut self) {
        self.cursor = 0;
    }

    pub fn move_cursor_end(&mut self) {
        self.cursor = self.char_len();
    }

    /// Take the input contents and clear (called on submit).
    pub fn take_input(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.input)
    }

    /// Take the draft **and its attachments**, for a message about to be sent.
    ///
    /// 返回 (显示用正文, 附件表)：显示用正文里是短标签，附件表里是真路径。
    /// 两样一起取走，是为了让「这条消息的路径」只属于这一条消息。
    pub fn take_draft(&mut self) -> (String, Vec<crate::attach::Attachment>) {
        self.cursor = 0;
        self.images = crate::attach::ImageLabels::default();
        (
            std::mem::take(&mut self.input),
            std::mem::take(&mut self.attachments),
        )
    }

    pub fn clear_input(&mut self) {
        self.input.clear();
        self.cursor = 0;
        self.attachments.clear();
        self.images = crate::attach::ImageLabels::default();
    }

    pub fn char_len(&self) -> usize {
        self.input.chars().count()
    }

    /// **Display column** of the cursor (terminal columns; full-width chars
    /// occupy 2).
    ///
    /// [`Self::cursor`] is a character index, while the terminal lays out by
    /// display width. Using the character index as a column number parks the
    /// cursor in the middle of a CJK line, and each extra full-width char
    /// shifts it one column left — for `你好` the cursor would be drawn at
    /// x=3, while the real end of those two characters is x=5.
    ///
    /// The character index itself is correct for editing (see the
    /// `insert_char`/`backspace` tests); the mistake is only mapping it onto
    /// a screen column.
    pub fn cursor_column(&self) -> usize {
        let byte = self.byte_index(self.cursor);
        unicode_width::UnicodeWidthStr::width(&self.input[..byte])
    }

    /// Convert a character index to a byte index.
    ///
    /// CJK characters occupy multiple bytes; treating the character count as
    /// bytes panics or splits a character.
    fn byte_index(&self, char_idx: usize) -> usize {
        self.input
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.input.len())
    }

    // ── Scrolling ──

    /// Scroll back by `n` **display rows**.
    ///
    /// Recorded, not applied: `n` counts display rows and only the layout knows
    /// how many exist, so the renderer resolves the request against the anchor
    /// on the next frame. Clamping here from the source-line count was the
    /// original bug — one press moved several rows, by an amount that varied
    /// with the content.
    pub fn scroll_up(&mut self, n: usize) {
        self.request.by = self.request.by.saturating_add(rows_as_isize(n));
    }

    pub fn scroll_down(&mut self, n: usize) {
        self.request.by = self.request.by.saturating_sub(rows_as_isize(n));
    }

    pub fn scroll_to_bottom(&mut self) {
        self.follow = true;
        self.request = ScrollRequest::default();
    }

    /// Jump to the oldest row.
    ///
    /// The renderer turns this into [`ScrollAnchor::TOP`]; "how many rows up is
    /// the top" is a display-row count, which the pane cannot answer.
    pub fn scroll_to_top(&mut self) {
        self.request = ScrollRequest { top: true, by: 0 };
    }

    /// Whether the viewport is pinned to the newest output.
    ///
    /// Streaming output only auto-follows in this state — scrolling back must
    /// not be yanked by new content. A pending move *up* counts as having left
    /// already, so the title says "scrolled" on the keystroke rather than a
    /// frame later.
    pub fn is_following(&self) -> bool {
        self.follow && self.request.by <= 0 && !self.request.top
    }

    /// Where the viewport top sits, as of the last frame.
    pub fn anchor(&self) -> Option<ScrollAnchor> {
        self.anchor
    }

    /// The move the renderer still has to apply.
    pub fn scroll_request(&self) -> ScrollRequest {
        self.request
    }

    /// Write back where the renderer put the viewport.
    ///
    /// The counterpart to [`Self::scroll_up`]: the request is in display rows,
    /// the answer is a place in the buffer, and the renderer is the only thing
    /// that can convert one into the other.
    pub fn apply_scroll(&mut self, follow: bool, anchor: Option<ScrollAnchor>) {
        self.follow = follow;
        self.anchor = anchor;
        self.request = ScrollRequest::default();
    }

    /// Total visible lines (including the incomplete one).
    pub fn visible_count(&self) -> usize {
        self.lines.len() + usize::from(!self.current.is_empty())
    }

    /// Clear the output area (keep input and status). Used when switching sessions.
    pub fn clear_output(&mut self) {
        self.lines.clear();
        self.current.clear();
        self.current_received_at_ms = None;
        self.record_output_times = false;
        self.follow = true;
        self.anchor = None;
        self.request = ScrollRequest::default();
        // Every row is gone, so every summary would describe nothing. The
        // classifier resets too: the next line of a refilled pane starts a
        // fresh fold rather than inheriting the kind of a line that is no
        // longer there.
        self.turns.clear();
        self.classifier = Classifier::new();
        self.turn = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Visible line texts: committed rows, then the pending fragment.
    fn texts(p: &Pane) -> Vec<String> {
        let mut v: Vec<String> = p.rows().iter().map(|r| r.text.clone()).collect();
        if let Some(row) = p.pending() {
            v.push(row.text);
        }
        v
    }

    #[test]
    fn starts_empty_and_following() {
        let a = Pane::new();
        assert!(a.rows().is_empty());
        assert_eq!(a.current_line(), "");
        assert!(a.is_following());
        assert_eq!(a.input(), "");
    }

    // ── Cursor column vs cursor index ──
    //
    // `cursor()` is a character index, for editing; `cursor_column()` is a
    // terminal column, for rendering. They are numerically equal on pure
    // ASCII, so using the index as a column number **is invisible under
    // English input** — until a full-width character appears, then the
    // cursor starts drifting left, one column per extra full-width char.

    #[test]
    fn cursor_column_counts_full_width_chars_as_two() {
        let mut a = Pane::new();
        a.insert_str("你好");
        // Two characters, but four columns
        assert_eq!(a.cursor(), 2);
        assert_eq!(a.cursor_column(), 4);
    }

    #[test]
    fn cursor_column_tracks_the_cursor_inside_mixed_text() {
        let mut a = Pane::new();
        a.insert_str("a你b");
        assert_eq!(a.cursor_column(), 4, "a=1 + 你=2 + b=1");
        a.move_cursor_left(); // before b
        assert_eq!(a.cursor_column(), 3);
        a.move_cursor_left(); // before 你
        assert_eq!(a.cursor_column(), 1);
        a.move_cursor_left(); // start of line
        assert_eq!(a.cursor_column(), 0);
    }

    #[test]
    fn cursor_column_does_not_panic_on_a_cursor_past_the_end() {
        // `byte_index` must clamp when the cursor is out of range, not slice
        // an illegal boundary — the input box calls it every frame, and with
        // `panic = "abort"` one overrun takes down the whole process
        let mut a = Pane::new();
        a.insert_str("中文");
        a.move_cursor_end();
        assert_eq!(a.cursor_column(), 4);
        a.move_cursor_right(); // already at the end, should be a no-op
        assert_eq!(a.cursor_column(), 4);
    }

    #[test]
    fn set_cursor_clamps_to_the_draft() {
        // Vertical movement derives its target from a wrapped layout computed
        // against the text as it was; a stale index past the end must clamp
        // rather than slice the input on the next edit
        let mut a = Pane::new();
        a.insert_str("中文");
        a.set_cursor(99);
        assert_eq!(a.cursor(), 2);
        a.set_cursor(1);
        assert_eq!(a.cursor(), 1);
        // And an index that is valid in the middle still round-trips
        a.move_cursor_end();
        assert_eq!(a.cursor(), 2);
    }

    #[test]
    fn cursor_column_of_empty_input_is_zero() {
        assert_eq!(Pane::new().cursor_column(), 0);
    }

    #[test]
    fn line_buffer_is_bounded() {
        // This is the property that decouples TUI memory from session length —
        // the most important one
        let mut a = Pane::new();
        for i in 0..MAX_PANE_LINES + 500 {
            a.push_line(format!("line {i}"));
        }
        assert_eq!(a.rows().len(), MAX_PANE_LINES);
        assert_eq!(&a.rows().front().unwrap().text, &format!("line {}", 500));
        assert_eq!(
            &a.rows().back().unwrap().text,
            &format!("line {}", MAX_PANE_LINES + 499)
        );
    }

    #[test]
    fn push_text_splits_on_newlines() {
        let mut a = Pane::new();
        a.push_text("first line\nsecond line\nthird line");
        // First two lines are closed; the third is still accumulating
        assert_eq!(a.rows().len(), 2);
        assert_eq!(&a.rows()[0].text, "first line");
        assert_eq!(&a.rows()[1].text, "second line");
        assert_eq!(a.current_line(), "third line");
        assert_eq!(a.visible_count(), 3);
    }

    #[test]
    fn streaming_fragments_join_onto_the_same_line() {
        // Streaming deltas can split at any position; the same line may arrive
        // in several pieces
        let mut a = Pane::new();
        a.push_text("Hello");
        a.push_text(", ");
        a.push_text("world");
        assert!(a.rows().is_empty(), "must not commit before a newline");
        assert_eq!(a.current_line(), "Hello, world");
        assert_eq!(a.visible_count(), 1);
    }

    #[test]
    fn streaming_split_mid_word_reassembles_exactly() {
        // Feed a sentence one character at a time; the result must match a
        // one-shot feed. Mixed CJK + ASCII + emoji is the fixture.
        let text = "这是一段会被逐字切开的文本 with mixed ASCII 🎯";
        let mut a = Pane::new();
        for ch in text.chars() {
            a.push_text(&ch.to_string());
        }
        assert_eq!(a.current_line(), text);
    }

    #[test]
    fn newline_commits_the_current_line() {
        let mut a = Pane::new();
        a.push_text("first");
        a.push_text("\nsecond");
        assert_eq!(a.rows().len(), 1);
        assert_eq!(&a.rows()[0].text, "first");
        assert_eq!(a.current_line(), "second");
    }

    #[test]
    fn blank_line_in_stream_is_preserved() {
        let mut a = Pane::new();
        a.push_text("a\n\nb");
        assert_eq!(texts(&a), ["a", "", "b"]);
    }

    #[test]
    fn push_line_flushes_a_pending_fragment_first() {
        // Otherwise a streaming leftover sticks to the next system message
        let mut a = Pane::new();
        a.push_text("partial");
        a.push_line("system message");
        assert_eq!(texts(&a), ["partial", "system message"]);
        assert_eq!(a.current_line(), "");
    }

    #[test]
    fn the_pending_fragment_is_visible_after_the_committed_rows() {
        let mut a = Pane::new();
        a.push_line("done");
        a.push_text("pending");
        assert_eq!(texts(&a), ["done", "pending"]);
    }

    #[test]
    fn insert_char_handles_multibyte_text() {
        let mut a = Pane::new();
        a.insert_char('你');
        a.insert_char('好');
        assert_eq!(a.input(), "你好");
        assert_eq!(a.cursor(), 2);
    }

    #[test]
    fn backspace_removes_a_whole_multibyte_char() {
        // Stepping back by byte would split CJK and panic; must walk by character
        let mut a = Pane::new();
        a.insert_str("中文abc");
        a.backspace();
        assert_eq!(a.input(), "中文ab");
        a.backspace();
        a.backspace();
        assert_eq!(a.input(), "中文");
        a.backspace();
        assert_eq!(a.input(), "中");
    }

    #[test]
    fn backspace_at_start_is_a_noop() {
        let mut a = Pane::new();
        a.backspace();
        assert_eq!(a.input(), "");
        assert_eq!(a.cursor(), 0);
    }

    #[test]
    fn insert_at_cursor_position_not_at_end() {
        let mut a = Pane::new();
        a.insert_str("ac");
        a.move_cursor_left();
        a.insert_char('b');
        assert_eq!(a.input(), "abc");
        assert_eq!(a.cursor(), 2);
    }

    #[test]
    fn cursor_movement_is_clamped_not_panicking() {
        let mut a = Pane::new();
        a.insert_str("ab");
        a.move_cursor_right();
        assert_eq!(a.cursor(), 2, "cursor must not go past the end");
        a.move_cursor_home();
        a.move_cursor_left();
        assert_eq!(a.cursor(), 0, "cursor must not go past the start");
    }

    #[test]
    fn delete_forward_removes_the_char_under_cursor() {
        let mut a = Pane::new();
        a.insert_str("中文");
        a.move_cursor_home();
        a.delete_forward();
        assert_eq!(a.input(), "文");
    }

    #[test]
    fn delete_forward_at_end_is_a_noop() {
        let mut a = Pane::new();
        a.insert_str("ab");
        a.delete_forward();
        assert_eq!(a.input(), "ab");
    }

    #[test]
    fn take_input_clears_state() {
        let mut a = Pane::new();
        a.insert_str("hello");
        assert_eq!(a.take_input(), "hello");
        assert_eq!(a.input(), "");
        assert_eq!(a.cursor(), 0);
    }

    #[test]
    fn the_pane_does_not_clamp_a_scroll_request() {
        // The clamp lives in the renderer, which is the only place that knows how
        // many display rows exist. A pane that clamped on source lines would stop
        // the view early on a buffer of long lines and let it run past the end on
        // a buffer of short ones — and the request is always recoverable either
        // way, because the renderer resolves it rather than storing the result.
        let mut a = Pane::new();
        a.push_line("only");
        a.scroll_up(100);
        assert_eq!(a.scroll_request().by, 100);
        a.scroll_down(1);
        assert_eq!(a.scroll_request().by, 99);
        a.scroll_to_bottom();
        assert!(a.is_following());
        assert_eq!(a.scroll_request(), ScrollRequest::default());
    }

    #[test]
    fn opposite_moves_before_a_frame_cancel_out() {
        // No frame runs between the two keys, so there is nothing to resolve
        // against yet; the request has to mean what the user saw themselves do.
        let mut a = Pane::new();
        a.scroll_up(5);
        a.scroll_down(2);
        assert_eq!(a.scroll_request().by, 3);
        assert_eq!(a.scroll_request(), ScrollRequest { top: false, by: 3 });
    }

    #[test]
    fn a_jump_to_the_top_is_not_a_row_count() {
        // The top is a place in the buffer, not a distance from the end, and the
        // pane cannot measure either — it can only say which one was asked for.
        let mut a = Pane::new();
        a.scroll_to_top();
        assert_eq!(a.scroll_request(), ScrollRequest { top: true, by: 0 });
        assert!(
            !a.is_following(),
            "the title must not keep saying 'following'"
        );
    }

    #[test]
    fn scrolling_up_detaches_from_the_bottom() {
        let mut a = Pane::new();
        for i in 0..10 {
            a.push_line(format!("l{i}"));
        }
        assert!(a.is_following());
        a.scroll_up(3);
        assert!(!a.is_following(), "one keypress is enough to leave follow");
        a.scroll_to_bottom();
        assert!(a.is_following());
    }

    #[test]
    fn scrolling_down_while_following_stays_following() {
        // There is nothing below the newest line, so the only honest reading of
        // "down" at the bottom is to stay there — and the title must not claim
        // the view has been scrolled when it has not moved.
        let mut a = Pane::new();
        for i in 0..5 {
            a.push_line(format!("l{i}"));
        }
        a.scroll_down(10);
        assert!(a.is_following());
    }

    #[test]
    fn a_trim_carries_the_anchor_with_the_content() {
        // The anchor names a row index. Dropping old lines renumbers every
        // survivor, so an anchor that stayed put would name different content —
        // and a reader parked at the top of a full buffer would be thrown
        // somewhere else every time an old line fell off.
        let mut a = Pane::new();
        a.apply_scroll(
            false,
            Some(ScrollAnchor {
                row: MAX_PANE_LINES - 1,
                skip: 4,
            }),
        );

        for i in 0..MAX_PANE_LINES + 10 {
            a.push_line(format!("l{i}"));
        }

        let anchor = a.anchor().expect("still parked");
        assert_eq!(anchor.row, MAX_PANE_LINES - 11);
        assert_eq!(
            anchor.skip, 4,
            "the offset into its own block is unaffected"
        );
    }

    #[test]
    fn a_trim_past_the_anchor_leaves_it_at_the_top() {
        // Its block is gone. The top is the closest thing left to where the
        // reader was, and it is certainly not the bottom.
        let mut a = Pane::new();
        a.apply_scroll(false, Some(ScrollAnchor { row: 3, skip: 7 }));

        for i in 0..MAX_PANE_LINES + 10 {
            a.push_line(format!("l{i}"));
        }

        assert_eq!(a.anchor(), Some(ScrollAnchor::TOP));
        assert!(!a.is_following());
    }

    #[test]
    fn trimming_does_not_break_following_state() {
        let mut a = Pane::new();
        for i in 0..MAX_PANE_LINES + 10 {
            a.push_line(format!("l{i}"));
        }
        assert!(
            a.is_following(),
            "dropping old lines must not lift the viewport off the bottom"
        );
    }

    #[test]
    fn clear_output_keeps_input_and_status() {
        let mut a = Pane::new();
        a.push_line("old");
        a.insert_str("draft");
        a.status_mut().context_tokens = 42;

        a.clear_output();

        assert_eq!(a.visible_count(), 0);
        assert_eq!(
            a.input(),
            "draft",
            "clearing the screen must not drop uncommitted input"
        );
        assert_eq!(a.status().context_tokens, 42);
    }

    #[test]
    fn context_pct_is_none_until_window_and_usage_are_known() {
        let mut s = Status::default();
        assert_eq!(s.context_pct(), None);
        s.context_tokens = 67_000;
        assert_eq!(s.context_pct(), None);
        s.context_window = 670_000;
        let pct = s.context_pct().unwrap();
        assert!((pct - 10.0).abs() < 0.01);
    }

    #[test]
    fn provider_total_prompt_is_not_counted_twice_and_does_not_replace_context() {
        let mut pane = Pane::new();
        pane.status_mut().context_tokens = 2000;
        pane.finish_turn(10000, 100, 9000, 0);
        assert!((pane.status().cache_hit_pct - 90.0).abs() < 0.0001);
        assert_eq!(pane.status().input_total, 10000);
        assert_eq!(
            pane.status().context_tokens,
            2000,
            "request totals across tool rounds are not the current context"
        );
        pane.finish_turn(0, 0, 0, 0);
        assert_eq!(
            pane.status().cache_hit_pct,
            0.0,
            "an empty turn must not inherit the last rate"
        );
    }

    #[test]
    fn finish_turn_accumulates_usage_and_records_duration() {
        let mut a = Pane::new();
        a.mark_turn_start();
        std::thread::sleep(Duration::from_millis(20));
        a.finish_turn(1000, 50, 800, 0);
        assert_eq!(a.status().turn_count, 1);
        assert_eq!(a.status().input_total, 1000);
        assert_eq!(a.status().output_total, 50);
        assert!((a.status().cache_hit_pct - 80.0).abs() < 0.01);
        assert!(a.status().last_turn >= Duration::from_millis(15));
        assert!(a.status().turn_started.is_none());
    }

    #[test]
    fn live_output_clocks_are_recorded_before_completion_and_never_overwritten() {
        let mut pane = Pane::new();
        pane.begin_turn();
        pane.mark_turn_start();
        pane.push_line("progress before the tool");
        let first = pane
            .rows()
            .back()
            .unwrap()
            .received_at_ms
            .expect("progress must have a clock while the turn is still running");
        std::thread::sleep(Duration::from_millis(5));
        pane.push_line("⚙ Bash(sleep 1)");
        let tool = pane
            .rows()
            .back()
            .unwrap()
            .received_at_ms
            .expect("a tool must have its own live clock");
        assert!(tool > first);
        std::thread::sleep(Duration::from_millis(5));
        pane.push_line("later answer");
        let answer = pane.rows().back().unwrap().received_at_ms.unwrap();
        assert!(answer > tool);
        let before: Vec<_> = pane.rows().iter().map(|row| row.received_at_ms).collect();
        pane.finish_turn(10, 2, 0, 0);
        assert_eq!(
            before,
            pane.rows()
                .iter()
                .map(|row| row.received_at_ms)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn live_pending_clock_is_stable_across_deltas_redraws_and_commit() {
        let mut pane = Pane::new();
        pane.begin_turn();
        pane.mark_turn_start();
        pane.push_text("first fragment");
        let first = pane
            .pending()
            .unwrap()
            .received_at_ms
            .expect("even a fragment without a newline must show its live clock");
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(pane.pending().unwrap().received_at_ms, Some(first));
        pane.push_text(" and the rest\n");
        assert_eq!(pane.rows().back().unwrap().received_at_ms, Some(first));
        pane.finish_turn(10, 2, 0, 0);
        assert_eq!(pane.rows().back().unwrap().received_at_ms, Some(first));
    }

    #[test]
    fn finishing_a_turn_preserves_the_reply_receipt_time() {
        let mut pane = Pane::new();
        pane.begin_turn();
        pane.push_line("› hello");
        pane.push_line_at("hello back", 31_000);
        pane.finish_turn(10, 2, 0, 0);

        let at = pane
            .turns()
            .get(1)
            .and_then(|turn| turn.finished_at_ms)
            .expect("live turn has a completion timestamp");
        assert!(at > 0);
        assert!(
            pane.rows()
                .iter()
                .filter(|row| row.kind != LineKind::User)
                .all(|row| row.received_at_ms == Some(31_000))
        );
    }

    #[test]
    fn user_message_keeps_its_send_time_separate_from_reply_completion() {
        let mut pane = Pane::new();
        pane.begin_turn();
        pane.push_line("› hello");
        pane.push_line("");
        pane.mark_user_message_sent();
        std::thread::sleep(Duration::from_millis(5));
        pane.push_line("hello back");
        pane.finish_turn(10, 2, 0, 0);

        let user_at = pane
            .rows()
            .iter()
            .find(|row| row.text == "› hello")
            .and_then(|row| row.received_at_ms)
            .expect("user message should be stamped when sent");
        let reply_at = pane
            .rows()
            .iter()
            .find(|row| row.text == "hello back")
            .and_then(|row| row.received_at_ms)
            .expect("reply should be stamped when it arrives");
        assert!(
            user_at < reply_at,
            "user time {user_at} must precede reply time {reply_at}"
        );
    }

    #[test]
    fn finishing_a_turn_flushes_and_stamps_the_pending_reply_immediately() {
        let mut pane = Pane::new();
        pane.begin_turn();
        pane.push_line("› hello");
        pane.push_text_at("hello back without a trailing newline", 34_000);
        assert_eq!(pane.pending().unwrap().received_at_ms, Some(34_000));

        pane.finish_turn(10, 2, 0, 0);
        let reply = pane
            .rows()
            .iter()
            .find(|row| row.text == "hello back without a trailing newline")
            .expect("pending reply was committed at turn completion");
        assert_eq!(reply.received_at_ms, Some(34_000));
        assert!(
            pane.current_line().is_empty(),
            "completion must not leave a stale pending line"
        );
    }

    #[test]
    fn replay_has_no_fabricated_clock_and_following_live_output_does() {
        let mut pane = Pane::new();
        pane.replay_history(|pane| {
            // A window can begin with a tool result, not a user message.
            pane.push_line_at("⚙ Read(old.txt)", 1_000);
            pane.begin_restored_turn();
            pane.push_text_at("› old question\nold answer\n", 2_000);
            pane.push_line(" ");
        });
        assert!(pane.rows().iter().all(|row| row.received_at_ms.is_none()));
        pane.push_text_at("new live output", 3_000);
        assert_eq!(pane.pending().unwrap().received_at_ms, Some(3_000));
        pane.finish_turn(1, 1, 0, 0);
        assert_eq!(pane.rows().back().unwrap().received_at_ms, Some(3_000));
    }

    #[test]
    fn local_completion_and_clear_do_not_reuse_old_pending_clocks() {
        let mut pane = Pane::new();
        pane.begin_turn();
        pane.push_text_at("local response", 1_000);
        pane.finish_local_turn();
        assert_eq!(pane.rows().back().unwrap().received_at_ms, Some(1_000));
        pane.push_text_at("discarded fragment", 2_000);
        pane.clear_output();
        pane.begin_turn();
        pane.push_text_at("new fragment", 3_000);
        assert_eq!(pane.pending().unwrap().received_at_ms, Some(3_000));
        pane.push_text_at("\nnext line", 4_000);
        assert_eq!(pane.rows().back().unwrap().received_at_ms, Some(3_000));
        assert_eq!(pane.pending().unwrap().received_at_ms, Some(4_000));
    }

    #[test]
    fn format_duration_and_tokens_use_compact_units() {
        assert_eq!(format_duration(Duration::from_millis(3200)), "3.2s");
        assert_eq!(format_duration(Duration::from_secs(12)), "12s");
        assert_eq!(format_duration(Duration::from_secs(192)), "3m12s");
        assert_eq!(format_tokens(890), "890");
        assert_eq!(format_tokens(4100), "4.1k");
        assert_eq!(format_tokens(1_200_000), "1.2M");
    }

    #[test]
    fn token_budgets_parse_in_the_same_units_they_are_printed_in() {
        // `/autocompact 500K` 写进去的数必须等于读回来的数：`format_tokens` 按
        // 1000/1000000 缩，这里就按同一把尺子放大。
        assert_eq!(parse_tokens("500K"), Some(500_000));
        assert_eq!(parse_tokens("500k"), Some(500_000));
        assert_eq!(parse_tokens("500000"), Some(500_000));
        assert_eq!(parse_tokens("1.5M"), Some(1_500_000));
        assert_eq!(parse_tokens("1M"), Some(1_000_000));
        assert_eq!(parse_tokens(" 250_000 "), Some(250_000));
        assert_eq!(parse_tokens("1,000,000"), Some(1_000_000));
        // 0 不是一个阈值（那是 `off`），说不清的一律 `None`。
        assert_eq!(parse_tokens("0"), None);
        assert_eq!(parse_tokens("0K"), None);
        assert_eq!(parse_tokens("-5"), None);
        assert_eq!(parse_tokens("abc"), None);
        assert_eq!(parse_tokens("500KB"), None);
        assert_eq!(parse_tokens(""), None);
        assert_eq!(parse_tokens("  "), None);
    }

    #[test]
    fn structured_calls_replace_their_text_copy() {
        use crate::transcript::ToolStatus;
        let mut pane = Pane::new();
        pane.begin_turn();
        pane.push_text("先读文件\n");
        // Event first, then the same call in the text stream, as the wire has it.
        pane.tool_started("c1".into(), "Read".into(), "Read(a.rs)".into());
        pane.push_text("\n⚙ Read(a.rs)\n");
        pane.tool_started("c2".into(), "Bash".into(), "Bash(ls)".into());
        pane.push_text("\n⚙ Bash(ls)\n");
        pane.tool_finished("c2", false, "  │ boom\n", None);
        pane.push_text("  │ boom\n");
        pane.tool_finished("c1", true, "  │ fn a()\n", None);
        pane.push_text("  │ fn a()\n\n结论\n");
        let texts: Vec<&str> = pane.rows().iter().map(|r| r.text.as_str()).collect();
        assert_eq!(
            texts.iter().filter(|t| t.starts_with('⚙')).count(),
            2,
            "{texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains('│')),
            "previews live on the call: {texts:?}"
        );
        assert!(
            texts.contains(&"结论"),
            "the reply after the calls is kept: {texts:?}"
        );
        let tools: Vec<_> = pane
            .rows()
            .iter()
            .filter_map(|r| r.tool.as_deref())
            .collect();
        assert_eq!(tools[0].status, ToolStatus::Ok);
        assert_eq!(tools[0].preview, vec!["fn a()".to_string()]);
        assert_eq!(
            tools[1].status,
            ToolStatus::Failed,
            "paired by id, not by order"
        );
    }

    #[test]
    fn a_reused_action_id_finishes_the_newest_running_call() {
        use crate::transcript::ToolStatus;
        let mut pane = Pane::new();
        pane.tool_started("1".into(), "Read".into(), "Read(a)".into());
        pane.tool_finished("1", true, "", None);
        pane.tool_started("1".into(), "Read".into(), "Read(b)".into());
        pane.tool_finished("1", false, "", None);
        let st: Vec<_> = pane
            .rows()
            .iter()
            .filter_map(|r| r.tool.as_deref())
            .map(|t| t.status)
            .collect();
        assert_eq!(st, vec![ToolStatus::Ok, ToolStatus::Failed]);
    }

    #[test]
    fn a_finished_turn_leaves_nothing_running() {
        use crate::transcript::ToolStatus;
        let mut pane = Pane::new();
        pane.begin_turn();
        pane.tool_started("x".into(), "Bash".into(), "Bash(sleep 9)".into());
        pane.finish_turn(1, 1, 0, 0);
        let t = pane.rows().iter().find_map(|r| r.tool.as_deref()).unwrap();
        assert_eq!(t.status, ToolStatus::Unknown);
    }

    #[test]
    fn the_welcome_banner_lands_once_at_the_start_of_an_empty_pane() {
        let mut pane = Pane::new();
        assert!(pane.push_banner("/w", "m", "high"));
        assert_eq!(pane.rows().len(), 1);
        let row = pane.rows().front().expect("banner");
        assert_eq!(row.kind, LineKind::Banner);
        assert_eq!(row.turn, 0, "it predates the first turn");
        assert_eq!(row.text, "m\nhigh\n/w", "facts, not painted text");
        // 第二句不补、恢复过历史的会话也不补。
        assert!(!pane.push_banner("/w", "m", "high"));
        assert_eq!(pane.rows().len(), 1);
    }

    #[test]
    fn a_call_after_an_unclosed_fence_is_still_one_call() {
        let mut pane = Pane::new();
        pane.push_text("```\nsome code\n");
        pane.tool_started("c".into(), "Read".into(), "Read(a.rs)".into());
        pane.push_text("\n⚙ Read(a.rs)\n");
        let calls: Vec<_> = pane
            .rows()
            .iter()
            .filter(|r| r.text.starts_with('⚙'))
            .collect();
        assert_eq!(calls.len(), 1, "{:?}", pane.rows());
        assert_eq!(calls[0].kind, LineKind::Tool);
    }
}
