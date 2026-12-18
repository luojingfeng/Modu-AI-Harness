//! Transcript semantics: what a line **is**, independent of how it is drawn.
//!
//! # Why line kind lives here and not in the renderer
//!
//! A line's kind is not a function of that line alone. A blank line continues
//! the block above it, one user prompt owns the whole reply that follows, and a
//! tool's output preview stays a tool block rather than becoming assistant text.
//! So classification is a **fold over the buffer**, and it used to be run
//! *inside the renderer, over the visible window only* — with the accumulated
//! state reset at the window's first line.
//!
//! That made a line's kind depend on where the user had scrolled to: the same
//! line rendered as `tool` with one scroll position and `modu` with the next,
//! so colours and glyphs flipped while scrolling. Worse, block boundaries moved
//! with the window, and since each block adds its own label row (and assistant
//! blocks an `effort` row), **the total number of display rows changed with the
//! scroll position** — one keypress moved the view by an unpredictable amount.
//!
//! Classifying once, when a line enters the buffer, removes the whole class of
//! bug: kind and block boundaries become properties of the buffer.
//!
//! Theme, colours and glyphs stay in `ui` — that is presentation, and it is
//! orthogonal to what a line is.
//!
//! # The scroll position is a place, not an offset
//!
//! [`ScrollAnchor`] names the **source row** the viewport's top edge sits in
//! and how many display rows into its block that is. It used to be an offset
//! counted back from the end of the buffer, which is not a place: every row
//! that arrived *below* the viewport renumbered it, so a reader parked in the
//! middle of a long reply drifted upward on their own while the model kept
//! writing. An offset also cannot survive `trim` — dropping old lines moved
//! the whole buffer under a number that was supposed to name a position.
//!
//! Two things make the anchor affordable. Layout runs **from** the anchor
//! rather than from the end, so the cost is the anchor's own block plus one
//! screen — nothing above it is ever laid out. And `trim` shifts the row index
//! rather than invalidating it, so a reader at the top of a full buffer keeps
//! their place as old lines fall off.
//!
//! `skip` counts display rows, so it is only exact at the width it was measured
//! at. A resize can therefore move the view by a few rows; every pager does
//! this, and snapping to the block start instead would move it further.
//! Switching between the collapsed and expanded views is a different matter —
//! the two have different rows, so an anchor cannot cross them, and the command
//! that switches returns the view to the newest output.

use std::collections::VecDeque;

/// What a line represents in the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    User,
    Assistant,
    Tool,
    Subagent,
    System,
    Error,
    /// The harness answering the user directly.
    ///
    /// A slash command the TUI handles itself — including one it refuses
    /// (`ui::NOT_IN_TUI`). Distinct from [`LineKind::System`] because the two
    /// are opposites where it counts: a System row is bookkeeping that the
    /// turn's answer supersedes and the collapsed view drops, whereas a Notice
    /// **is** the answer and dropping it would leave the user's command looking
    /// like it did nothing.
    Notice,
    /// A one-line caption standing in for a collapsed turn's process.
    Summary,
    /// 欢迎页标识：logo、名称/版本、模型和目录，第一次发消息时落进消息区。
    ///
    /// 欢迎页标识在发出第一句之后仍留在上方，随对话一起向上滚走，
    /// 而不是在第一条输出出现时整块消失。这一行就是它的锚：行的正文按
    /// `模型\n档位\n目录` 存放，布局时再还原成欢迎页的锁排（见 `ui`）。
    Banner,
}

/// Prefixes that mark a line as harness bookkeeping rather than model output.
///
/// `[answer cut off` is the harness's own continuation turn: when a reply is cut
/// off (output-token limit, or a stream that ended without its terminal marker)
/// the driver asks the model to carry on. That request is a **user** turn in
/// history — the only role a request may end with — but the person did not type
/// it, so on replay it must read as bookkeeping, not as something the user said.
///
/// **Emitters**: [`crate::transcript`]`::classify` matches these, and they are
/// produced by the agent's text sink in `modu-cli` (`agent.rs`): `[context …]`,
/// `[prewarm …]`, `[Goal stopped: …]`, `[Hit iteration cap]`,
/// `[Goal token budget exhausted…]`, `[Review: …]`, `[Goal finished: …]`, plus
/// `[previous request still in progress]` and `session info` from the TUI itself.
///
/// This list is matched case-insensitively because the emitters are not
/// consistent about capitalisation (`[context` vs `[Goal`).
///
/// A **new** bracketed status line in `agent.rs` will not be recognised here
/// until it is added, and it will then render as assistant text — which in the
/// collapsed view means it is shown as part of the final reply. The alternative
/// is a rule like "bracketed means system", which would swallow legitimate model
/// output such as `[1]: https://…` link definitions and `- [x] done` lists.
/// A table that needs occasional extension beats a rule that is wrong daily.
pub const SYSTEM_PREFIXES: &[&str] = &[
    "[answer cut off",
    "[context",
    "[prewarm",
    "[previous",
    "[goal",
    "[review",
    "[todo review gate",
    "[todo review:",
    "[todo:",
    "[swarm",
    "[plan",
    "[budget",
    "[auto-approved",
    "[auto-denied",
    "[auto-continue",
    "[hit iteration cap",
    "[retry",
    "todo list (",
    "session info",
];

/// Prefix of the TUI's own replies to a slash command (`ui::NOT_IN_TUI`).
///
/// Safe as a prefix because bracketed **model** output starts with `[1]`,
/// `- [x]` or a word — never `[/`.
const NOTICE_PREFIX: &str = "[/";

/// The TUI's own one-line answers to something the user did (`run.rs`):
/// stopping a run, interjecting, steering. Like a slash command's reply they
/// must survive the compact view — e.g. `⎿ Interrupted by user`.
///
/// Goal outcomes belong here too: why a goal stopped, that its checkpoint is
/// kept, what the reviewer still wants. As system rows the compact view hid
/// them, and a stopped goal looked like it had simply gone quiet. The round
/// marker stays bookkeeping — the status line already counts rounds.
const HARNESS_NOTICES: &[&str] = &[
    "[interrupted",
    "[interjected",
    "[steering]",
    "[mcp]",
    "[Goal stopped",
    "[Goal finished",
    "[Goal replaced",
    "[Goal discarded",
    "[Goal token budget",
    "[Goal time budget",
    "[Resuming goal",
    "[Review:",
    "[Background agents",
];

/// Where the transcript viewport's top edge sits.
///
/// `row` is the **first source row of a block** (see [`blocks`]), and `skip` is
/// how many display rows into that block the top edge is. Naming a block rather
/// than an arbitrary row keeps the anchor cheap to resolve: the layout starts at
/// a block boundary and never has to work out which display row a source row's
/// second line became.
///
/// Why not an offset from the end: see the serverle docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollAnchor {
    pub row: usize,
    pub skip: usize,
}

impl ScrollAnchor {
    /// The oldest line in the buffer.
    pub const TOP: ScrollAnchor = ScrollAnchor { row: 0, skip: 0 };

    /// The same place, measured against a buffer `dropped` rows shorter.
    ///
    /// `trim` cuts whole lines off the front, so every surviving row index
    /// falls by the same amount — the anchor moves with the content it names
    /// instead of being invalidated by the drop. If the cut reached past the
    /// anchor's own block the position is gone, and the top is the closest
    /// thing left to it.
    pub fn shifted(self, dropped: usize) -> ScrollAnchor {
        if self.row >= dropped {
            ScrollAnchor {
                row: self.row - dropped,
                skip: self.skip,
            }
        } else {
            ScrollAnchor::TOP
        }
    }
}

/// Where a tool call stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Ok,
    Failed,
    /// No structured status: a row parsed from the text stream (older server),
    /// or a call whose turn ended before it reported back.
    Unknown,
}

/// A tool call as the structured events describe it.
///
/// Carried on the call's own row rather than kept beside the buffer: the row is
/// what scrolls, trims and collapses, and status arrives *after* the row exists —
/// updating it in place never inserts rows, so a scroll anchor below it stays put.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolInfo {
    pub call_id: String,
    pub name: String,
    pub headline: String,
    pub status: ToolStatus,
    /// Result preview lines without the `  │ ` indent, footer included.
    pub preview: Vec<String>,
    pub diff: Option<modu_protocol::FileDiffView>,
}

impl ToolInfo {
    pub fn running(call_id: String, name: String, headline: String) -> Self {
        Self {
            call_id,
            name,
            headline,
            status: ToolStatus::Running,
            preview: Vec::new(),
            diff: None,
        }
    }
}

/// Preview text (`  │ a\n  │ b\n`) as lines without the indent.
pub fn preview_lines(preview: &str) -> Vec<String> {
    preview
        .lines()
        .map(strip_preview_rail)
        .map(str::to_string)
        .collect()
}

/// `  │ text` → `text`. Anything without the rail is returned as is.
pub fn strip_preview_rail(line: &str) -> &str {
    let t = line.trim_start();
    match t.strip_prefix('│') {
        Some(rest) => rest.strip_prefix(' ').unwrap_or(rest),
        None => line,
    }
}

/// A committed transcript line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub text: String,
    pub kind: LineKind,
    /// Which turn the line belongs to. Turns start at 1; 0 means "before the
    /// first turn" (startup banner, restored history).
    pub turn: u32,
    /// 附件说明行（`└ [Image #1]`）：用附件色画，不占消息底色。
    ///
    /// 存在行上而不是靠解析行首的 `└`：模型的回复里也可能出现 `└`，而那是正文。
    pub frame: bool,
    /// 本地实时输出首次到达的墙上时刻（毫秒）；用户块记录发送时刻。
    /// 不随重绘、后续分片或回合结束改变。恢复的历史没有原始时间，保持
    /// `None`，不把恢复时刻伪装成历史输出时刻。
    pub received_at_ms: Option<u64>,
    /// The structured call this row stands for (its text is `⚙ headline`).
    pub tool: Option<Box<ToolInfo>>,
}

impl Row {
    pub fn new(text: impl Into<String>, kind: LineKind, turn: u32) -> Self {
        Self {
            text: text.into(),
            kind,
            turn,
            frame: false,
            received_at_ms: None,
            tool: None,
        }
    }

    /// 附件说明行（`└ [Image #1]`），紧跟在用户正文之后。
    pub fn frame(text: impl Into<String>, turn: u32) -> Self {
        Self {
            text: text.into(),
            kind: LineKind::User,
            turn,
            frame: true,
            received_at_ms: None,
            tool: None,
        }
    }
}

/// Per-turn figures that cannot be recovered from the transcript itself.
///
/// Tool-call counts are deliberately **not** stored: they are countable from the
/// rows (`kind == Tool`), and a stored copy could only ever disagree with them.
/// What is stored is what only `finish_turn` knows — how long the turn took and
/// how many tokens it produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnStat {
    pub id: u32,
    /// Wall-clock duration. `None` for turns restored from a window fetch, which
    /// carries no timing.
    pub ms: Option<u32>,
    /// 本轮所有模型请求的实际运行耗时（毫秒），不含本地工具/脚本执行。
    /// `None` 表示重放历史或没有模型请求，此时不显示 TPS。
    pub model_ms: Option<u32>,
    pub completion: u32,
    /// Local wall-clock completion time. `None` for replayed history.
    pub finished_at_ms: Option<u64>,
    /// False while the turn is still streaming. Collapsing happens exactly once,
    /// at the moment this flips — see [`crate::transcript`] module docs and the
    /// collapse rule in `viewport`.
    pub closed: bool,
}

/// Accumulated state of the classification fold.
///
/// Lives next to the buffer (see [`crate::pane::Pane`]) rather than being
/// rebuilt per frame — that is the fix described in this module's docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Classifier {
    prev: LineKind,
    /// Inside a ``` fence. Fenced code may legitimately contain text shaped like
    /// a system line, and folding it away would corrupt the model's own output.
    in_fence: bool,
    /// Inside a `<subagent … report>` block, whose body carries no marker of its
    /// own — the wrapper is the delimiter.
    in_report: bool,
    /// Inside the rendered UpdatePlan list. The header and numbered rows are
    /// bookkeeping; the compact `todo list updated:` result is classified
    /// separately when the block ends.
    in_todo: bool,
}

impl Default for Classifier {
    fn default() -> Self {
        Self::new()
    }
}

impl Classifier {
    pub fn new() -> Self {
        Self {
            prev: LineKind::Assistant,
            in_fence: false,
            in_report: false,
            in_todo: false,
        }
    }

    /// Kind of this line, and advance the fold.
    pub fn classify(&mut self, line: &str) -> LineKind {
        let kind = self.kind_of(line);
        let t = line.trim_start();
        if t.starts_with("```") {
            self.in_fence = !self.in_fence;
        }
        if t.starts_with("<subagent") && t.contains(" report") {
            self.in_report = true;
        } else if t.starts_with("</subagent") {
            self.in_report = false;
        }
        // Blank lines continue the block above rather than ending it, so they
        // must not become the `prev` for the next line.
        if !line.trim().is_empty() {
            self.prev = kind;
        }
        kind
    }

    fn kind_of(&mut self, line: &str) -> LineKind {
        let t = line.trim();
        if t.is_empty() {
            return self.prev;
        }
        // `›` is the only marker the TUI emits for a submitted prompt.
        // Do not treat Markdown blockquotes (`> ...`) as user input: model
        // replies use them frequently for warnings, quotes, and callouts.
        if t.starts_with('›') {
            return LineKind::User;
        }
        // **Inside a fence the model is showing us code, not emitting status.**
        //
        // A `│` in a directory tree, a `⚙` in a shell transcript, a `⚠` in a
        // log excerpt — none of them is a tool call or an error, and reading
        // them as one splits the block *inside the fence*. That is not a
        // cosmetic split: the first half is left with an unclosed fence, and
        // the second half starts with a bare closing ``` that `markdown::render`
        // reads as an **opening** one. The rest of the reply — headings, bold,
        // inline code — then comes out as raw code. Measured on a real reply
        // that listed a skill's files as a tree.
        //
        // After the user marker, before everything else; the wrappers below get
        // the same treatment they already had.
        if self.in_fence && !self.in_report {
            return LineKind::Assistant;
        }
        if t.starts_with("[subagent") || t.starts_with("Subagent ") || t.starts_with("<subagent") {
            return LineKind::Subagent;
        }
        if t.starts_with('⚙') {
            return LineKind::Tool;
        }
        if t.starts_with('⚠') || t.starts_with('✗') {
            return LineKind::Error;
        }
        // No `in_fence` guard needed here: the one at the top of this function
        // already returned for everything inside a fence, so writing it twice
        // would only be two places for the rule to drift apart.
        if t.starts_with(NOTICE_PREFIX) || HARNESS_NOTICES.iter().any(|p| t.starts_with(p)) {
            return LineKind::Notice;
        }
        if is_todo_header(t) {
            self.in_todo = true;
            return LineKind::System;
        }
        if self.in_todo {
            if is_todo_item(t) {
                return LineKind::System;
            }
            self.in_todo = false;
        }
        if SYSTEM_PREFIXES.iter().any(|p| prefix_ci(t, p)) {
            return LineKind::System;
        }
        // UpdatePlan emits one concise result line after the full plan. Keep
        // that result in collapsed mode while the full `Todo list (...)` block
        // above is treated as system bookkeeping and shown only in verbose mode.
        if is_todo_summary(t) {
            return LineKind::Summary;
        }
        // A child agent's report body has no marker of its own; the
        // `<subagent … report>` wrapper is its delimiter.
        if self.in_report {
            return LineKind::Subagent;
        }
        // An indented `│` line is a tool's output preview — `display::preview_output`
        // puts exactly one block of them under each call.
        if t.starts_with('│') {
            return LineKind::Tool;
        }
        // Everything else is the model speaking. Deliberately **not** sticky:
        // inheriting the kind of the previous line meant that after the first
        // tool call every later line — including the final answer — was filed as
        // tool output, so the reply rendered under the tool label and the
        // collapsed view would have thrown it away.
        LineKind::Assistant
    }
}

/// Case-insensitive prefix test that never slices inside a character.
fn prefix_ci(haystack: &str, needle: &str) -> bool {
    haystack
        .get(..needle.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(needle))
}

pub(crate) fn is_todo_header(line: &str) -> bool {
    prefix_ci(line.trim_start(), "todo list (")
}

pub(crate) fn is_todo_summary(line: &str) -> bool {
    let line = line
        .trim_start()
        .strip_prefix('│')
        .map(str::trim_start)
        .unwrap_or(line.trim_start());
    prefix_ci(line, "todo list updated:")
}

pub(crate) fn is_todo_item(line: &str) -> bool {
    let Some((number, rest)) = line.split_once(". ") else {
        return false;
    };
    number.chars().all(|c| c.is_ascii_digit())
        && ["[x]", "[▶]", "[ ]"]
            .iter()
            .any(|mark| rest.starts_with(mark))
}

/// Strip the `› ` marker the TUI puts in front of a submitted prompt.
pub fn strip_user_marker(s: &str) -> &str {
    s.strip_prefix("› ")
        .or_else(|| s.strip_prefix('›'))
        .unwrap_or(s)
}

/// Hard-wrap by **display width** (CJK counts as two columns).
pub fn wrap_body(s: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![s.to_string()];
    }
    let mut rows = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for ch in s.chars() {
        if ch == '\n' {
            rows.push(std::mem::take(&mut cur));
            cur_w = 0;
            continue;
        }
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
        if cur_w + w > width && !cur.is_empty() {
            rows.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        cur.push(ch);
        cur_w += w;
    }
    if !cur.is_empty() || rows.is_empty() {
        rows.push(cur);
    }
    rows
}

/// How many display rows a block contributes, without building them.
///
/// Used by tests to cross-check the renderer's own count. The two must agree:
/// sizing a viewport from one number and filling it with another is exactly the
/// mismatch that made scrolling misbehave, and
/// [`crate::composer`] already recorded the lesson — *"Deriving it twice is how
/// the two drift apart"*.
pub fn body_row_count(body: &[&str], width: usize) -> usize {
    body.iter().map(|t| wrap_body(t, width).len()).sum()
}

/// A run of consecutive rows sharing one kind — one bubble on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    /// Index range into the row slice.
    pub start: usize,
    pub end: usize,
    pub kind: LineKind,
}

impl Block {
    pub fn len(&self) -> usize {
        self.end - self.start
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

/// Split rows into blocks of consecutive same-kind lines.
///
/// Runs over the whole buffer, never over a viewport slice. Computing block
/// boundaries from a window's first line was the other half of the scroll bug:
/// a line could start its own block in one scroll position and be absorbed into
/// the block above in the next, and since each block adds a label row the
/// **total** row count moved with the scroll position.
/// Generic over `Row` **or** `&Row` so the renderer can pass borrowed rows —
/// its visible set is the buffer plus the streaming line, which are not
/// contiguous, and copying the whole buffer each frame is exactly the cost the
/// render budget forbids.
pub fn blocks<R>(rows: &[R]) -> Vec<Block>
where
    R: std::borrow::Borrow<Row>,
{
    block_runs(rows.len(), |i| rows[i].borrow().kind)
}

/// [`blocks`] for a buffer that cannot hand out a slice.
///
/// `VecDeque` is contiguous in two pieces at most, and flattening it would copy
/// the whole buffer on every frame — the cost the render budget exists to avoid.
pub fn blocks_of(rows: &VecDeque<Row>) -> Vec<Block> {
    block_runs(rows.len(), |i| rows[i].kind)
}

/// One implementation, so the two entry points cannot disagree about where a
/// block starts.
fn block_runs(len: usize, kind_at: impl Fn(usize) -> LineKind) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    let mut i = 0;
    while i < len {
        let kind = kind_at(i);
        let start = i;
        i += 1;
        while i < len && kind_at(i) == kind {
            i += 1;
        }
        out.push(Block {
            start,
            end: i,
            kind,
        });
    }
    out
}

/// Reduce a transcript to the collapsed view: the prompt, the final reply, and
/// one caption per finished turn.
///
/// # The rule
///
/// A **closed** turn renders its user block, its trailing assistant blocks (the
/// final reply) and a summary. An **open** turn renders *every* assistant block
/// it has so far, and no summary.
///
/// The open-turn half is not an optimisation, it is the point. Showing only the
/// trailing block while a turn runs would make text vanish the instant the model
/// calls a tool — the paragraph the user is reading would be replaced
/// mid-sentence. Condensing exactly once, when the turn closes, reads as "that
/// turn is done" rather than "my text disappeared".
///
/// Tool, subagent and system blocks are dropped. **Errors never are**: hiding the
/// one line that says something went wrong is the worst thing a view whose whole
/// purpose is to hide things could do.
///
/// `summary` builds the caption for a turn from its figures and its tool-call
/// count. Taken as a parameter so this module stays free of formatting and of
/// the timer types the caller owns.
pub fn collapse(
    rows: &VecDeque<Row>,
    turns: &Turns,
    open_turn: Option<u32>,
    summary: &dyn Fn(Option<&TurnStat>, usize) -> String,
) -> Vec<Row> {
    let blocks = blocks_of(rows);
    let mut out: Vec<Row> = Vec::new();
    let mut i = 0;
    while i < blocks.len() {
        let turn = rows[blocks[i].start].turn;
        let mut j = i;
        while j < blocks.len() && rows[blocks[j].start].turn == turn {
            j += 1;
        }
        let group = &blocks[i..j];
        // Only a turn that is genuinely still running stays expanded. A turn
        // replayed from a window fetch has no figures at all, and treating
        // "no stat" as open would leave all of restored history uncollapsed.
        let open = open_turn == Some(turn);

        // Which blocks of this turn are the final reply. Scanned from the end
        // and skipping system rows, because a turn's last row is often
        // bookkeeping (`[Goal finished: …]`) rather than the answer.
        let mut keep_final = vec![false; group.len()];
        if !open {
            for (k, b) in group.iter().enumerate().rev() {
                match b.kind {
                    // A goal's closing notice (`[Goal finished …]`) sits after
                    // the answer; it is kept on its own and must not hide it.
                    LineKind::System | LineKind::Notice => continue,
                    LineKind::Assistant => keep_final[k] = true,
                    _ => break,
                }
            }
        }

        // Count **calls**, not rows: a tool block is its call line plus the
        // output preview under it, and `⚙` marks exactly the call. Deriving it
        // from the rows rather than storing it means a replayed turn gets the
        // right number even though nothing recorded it.
        let tools = rows
            .range(group[0].start..group[group.len() - 1].end)
            .filter(|r| r.text.trim_start().starts_with('⚙'))
            .count();
        for (k, b) in group.iter().enumerate() {
            let keep = match b.kind {
                LineKind::Error => true,
                LineKind::User => true,
                // 欢迎页标识是会话的门面，不是过程：折叠只收起过程。
                LineKind::Banner => true,
                // The answer to a command the user typed. Always kept: the
                // collapsed view may drop the *process*, never the reply.
                LineKind::Notice => true,
                LineKind::Summary => true,
                LineKind::Assistant => open || keep_final[k],
                _ => false,
            };
            if keep {
                out.extend(rows.range(b.start..b.end).cloned());
            }
        }
        if !open {
            // No caption when there is nothing to say. A turn the harness
            // answered itself has no tools, no timing and no tokens, and
            // "no output" over the top of a reply that *is* the output is
            // exactly the noise this view exists to remove.
            let caption = summary(turns.get(turn), tools);
            if !caption.is_empty() {
                out.push(Row::new(caption, LineKind::Summary, turn));
            }
        }
        i = j;
    }
    out
}

/// Turn statistics kept alongside the rows, oldest first.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Turns(VecDeque<TurnStat>);

impl Turns {
    pub fn open(&mut self, id: u32) {
        self.0.push_back(TurnStat {
            id,
            ms: None,
            model_ms: None,
            completion: 0,
            finished_at_ms: None,
            closed: false,
        });
    }

    /// Close the most recent turn, if one is open.
    ///
    /// `model_ms` 是模型实际运行耗时（0 = 未知）；TPS 只拿它做分母，
    /// 墙上用时 `ms` 仍用于 `Worked for …`。
    pub fn close(&mut self, ms: u32, completion: u32, model_ms: u32) -> Option<u64> {
        if let Some(last) = self.0.back_mut()
            && !last.closed
        {
            let finished_at_ms = wall_clock_ms();
            last.closed = true;
            last.ms = Some(ms);
            last.model_ms = (model_ms > 0).then_some(model_ms);
            last.completion = completion;
            last.finished_at_ms = Some(finished_at_ms);
            return Some(finished_at_ms);
        }
        None
    }

    /// Close the most recent turn without recording figures.
    ///
    /// `ms: None` is the shape a replayed turn already has, and the caption
    /// knows how to report "nothing known" — by printing nothing.
    pub fn close_untimed(&mut self) -> Option<u64> {
        if let Some(last) = self.0.back_mut()
            && !last.closed
        {
            let finished_at_ms = wall_clock_ms();
            last.closed = true;
            last.finished_at_ms = Some(finished_at_ms);
            return Some(finished_at_ms);
        }
        None
    }

    /// The first turn with an id greater than `id`, oldest first.
    pub fn next_after(&self, id: u32) -> Option<&TurnStat> {
        self.0.iter().find(|t| t.id > id)
    }

    pub fn get(&self, id: u32) -> Option<&TurnStat> {
        self.0.iter().find(|t| t.id == id)
    }

    pub fn last(&self) -> Option<&TurnStat> {
        self.0.back()
    }

    /// Drop stats for turns whose rows have been trimmed away.
    pub fn retain_from(&mut self, oldest_turn: u32) {
        while self.0.front().is_some_and(|t| t.id < oldest_turn) {
            self.0.pop_front();
        }
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

pub(crate) fn wall_clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// Build rows classified the way the pane would.
///
/// Test-only, and shared with the renderer's tests: a fixture that classified
/// its own rows could disagree with the pane and quietly test nothing.
#[cfg(test)]
pub(crate) fn rows_of(lines: &[&str]) -> Vec<Row> {
    let mut c = Classifier::new();
    lines
        .iter()
        .map(|t| Row::new(*t, c.classify(t), 1))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(lines: &[&str]) -> Vec<LineKind> {
        rows_of(lines).iter().map(|r| r.kind).collect()
    }

    #[test]
    fn a_retry_notice_is_bookkeeping_not_an_error() {
        // 0.3.125 wrote the provider's retry line to stderr (invisible). Routing it into history is
        // right — but as an `✗` row it rendered red with an error background, so a retry that healed
        // itself read as a fault. The provider's own prefix classifies as system bookkeeping.
        let mut c = Classifier::new();
        assert_eq!(
            c.classify("[retry 1/5, waiting 5s] HTTP error: error sending request for url (…)"),
            LineKind::System,
        );
        // and a real failure is still a failure.
        assert_eq!(Classifier::new().classify("✗ boom"), LineKind::Error);
    }

    #[test]
    fn a_tree_inside_a_fence_does_not_split_the_reply() {
        // Lived this: the model answered with a skill's file tree inside a ```
        // fence, and the tree's `│` arms were read as tool-output previews — so
        // the reply was cut in two *inside the fence*.
        //
        // The damage is not the split itself. The first half is left with an
        // unclosed fence, and the second half begins with the bare closing ```
        // that `markdown::render` reads as an *opening* one — so every heading,
        // every bold run and every `` `inline code` `` after it came out as raw
        // text. The user's report was "some markdown renders and the rest does
        // not", and this is why: the split lands mid-fence, not mid-reply.
        let mut c = Classifier::new();
        assert_eq!(c.classify("```"), LineKind::Assistant);
        assert_eq!(c.classify("quick-quantity-takeoff/"), LineKind::Assistant);
        assert_eq!(
            c.classify("│── references/"),
            LineKind::Assistant,
            "inside a fence this is a tree arm, not a tool preview"
        );
        assert_eq!(c.classify("```"), LineKind::Assistant, "the fence closes");
        assert_eq!(
            c.classify("## 核心章节"),
            LineKind::Assistant,
            "still one block"
        );

        // …and outside a fence the preview rule is unchanged. Guarding the
        // marker group must not cost the thing it was written for.
        let mut c = Classifier::new();
        assert_eq!(c.classify("│ process output"), LineKind::Tool);
        // `⚙` in a shell transcript is the same story as `│` in a tree.
        let mut c = Classifier::new();
        assert_eq!(c.classify("```"), LineKind::Assistant);
        assert_eq!(c.classify("⚙ not a tool call"), LineKind::Assistant);
    }

    #[test]
    fn one_prompt_owns_the_reply_that_follows() {
        // Lists, blanks and markdown inside a reply must stay in the same block
        // until the next prompt, or each markdown element becomes its own bubble.
        assert_eq!(
            kinds(&["› what is 2+2?", "", "4", "", "- and four"]),
            vec![
                LineKind::User,
                LineKind::User,
                LineKind::Assistant,
                LineKind::Assistant,
                LineKind::Assistant
            ]
        );
    }

    #[test]
    fn a_tool_block_owns_its_output_preview_and_nothing_else() {
        // The preview must stay with the tool, and the model's text right after
        // it must not: a kind that stuck to the previous line would file the
        // final answer as tool output for the rest of the session.
        assert_eq!(
            kinds(&[
                "⚙ Read(ui.rs)",
                "  │ fn draw() {",
                "",
                "│ }",
                "Found it: the window is cut in source lines.",
            ]),
            vec![
                LineKind::Tool,
                LineKind::Tool,
                LineKind::Tool,
                LineKind::Tool,
                LineKind::Assistant
            ]
        );
    }

    #[test]
    fn a_child_report_body_stays_subagent_until_its_closing_marker() {
        // The body lines carry no marker of their own, but the wrapper delimits
        // them — so unlike the tool case there is nothing to be sticky about.
        assert_eq!(
            kinds(&[
                "<subagent #3 report|task: x|40 tokens>",
                "child line one",
                "child line two",
                "</subagent #3 report>",
                "back to the parent",
            ]),
            vec![
                LineKind::Subagent,
                LineKind::Subagent,
                LineKind::Subagent,
                LineKind::Subagent,
                LineKind::Assistant
            ]
        );
    }

    #[test]
    fn goal_outcomes_are_notices_and_round_markers_bookkeeping() {
        // These reach the buffer as ordinary model text via `on_text`, so
        // without explicit prefixes they classify as Assistant — and the
        // collapsed view would then show them as part of the final reply.
        // Outcomes are notices (kept by every view); bookkeeping stays system.
        // Emitters: modu-cli `agent.rs`.
        assert_eq!(
            kinds(&[
                "[Goal stopped: blocked — no API key; checkpoint kept, `/goal resume` continues]",
                "[Goal token budget (MODU_GOAL_TOKEN_BUDGET) exhausted; add more budget]",
                "[Review: incomplete — run the integration tests]",
                "[Goal finished: complete]",
                "[Resuming goal: 3 round(s) already done]",
                "[Goal discarded: “x” (2 round(s))]",
            ]),
            vec![LineKind::Notice; 6]
        );
        assert_eq!(
            kinds(&[
                "[Goal round 2]",
                "[Hit iteration cap]",
                "[context compacted, freed 12 tokens]"
            ]),
            vec![LineKind::System; 3]
        );
    }

    #[test]
    fn todo_plan_body_is_system_but_update_result_survives_collapse() {
        let mut c = Classifier::new();
        assert_eq!(c.classify("Todo list (1/1 done)"), LineKind::System);
        assert_eq!(c.classify("  1. [x] finish"), LineKind::System);
        assert_eq!(
            c.classify("│ todo list updated: 1/1 done, completed"),
            LineKind::Summary
        );

        let rows = turn_rows(&[(
            1,
            &[
                "› do it",
                "Todo list (1/1 done)",
                "  1. [x] finish",
                "│ todo list updated: 1/1 done, completed",
                "done",
            ],
        )]);
        let mut turns = Turns::default();
        turns.open(1);
        turns.close(10, 1, 0);
        let got = collapsed(&rows, &turns, None);
        assert!(
            !got.iter().any(|line| line.starts_with("Todo list (")),
            "{got:?}"
        );
        assert!(
            got.iter().any(|line| line.contains("todo list updated")),
            "{got:?}"
        );
    }

    #[test]
    fn bracketed_model_output_is_still_assistant() {
        // The counter-example that rules out "bracketed means system": link
        // reference definitions and task lists both start with `[`.
        assert_eq!(
            kinds(&["[1]: https://example.com", "- [x] done"]),
            vec![LineKind::Assistant, LineKind::Assistant]
        );
    }

    #[test]
    fn markdown_blockquotes_from_the_model_are_not_user_messages() {
        // `> ` is Markdown syntax. It used to be accepted as a legacy user
        // marker, so an assistant warning such as `> ⚠️ ...` rendered under
        // the purple `you` label after the disk-analysis response.
        assert_eq!(
            kinds(&["model text", "> ⚠️ this is a quoted warning"]),
            vec![LineKind::Assistant, LineKind::Assistant]
        );
    }

    #[test]
    fn the_tui_own_command_notices_get_their_own_kind() {
        // Pushed by `run.rs::submit` for a `ui::NOT_IN_TUI` command. As
        // Assistant the collapsed view would sweep them into the final reply —
        // a notice about what did *not* happen, rendered as though the model
        // had said it; as System it would drop them, leaving the command
        // looking like it did nothing at all.
        assert_eq!(
            kinds(&[
                "[/compact — compaction runs automatically when the context fills]",
                "[/cache — the cache ledger is built in-process]",
            ]),
            vec![LineKind::Notice; 2]
        );
    }

    #[test]
    fn a_fence_protects_status_shaped_text_inside_it() {
        // Showing the user code that contains a status line must not hide it.
        assert_eq!(
            kinds(&["```", "[Goal stopped: x]", "```", "[Goal stopped: y]"]),
            vec![
                LineKind::Assistant,
                LineKind::Assistant,
                LineKind::Assistant,
                LineKind::Notice
            ]
        );
    }

    #[test]
    fn kind_does_not_depend_on_where_a_window_starts() {
        // The regression this whole module exists for: classification used to
        // run per frame over the visible window with its state reset at the
        // window's first line, so a line's kind changed while scrolling.
        // Classifying once, at entry, makes the assertion below expressible —
        // it could not be written at all before.
        let all = ["› go", "", "⚙ Bash(ls)", "  │ a", "", "reply"];
        let full = kinds(&all);
        for cut in 0..all.len() {
            let mut c = Classifier::new();
            // Replaying the prefix restores the fold state that the window
            // renderer used to throw away.
            for l in &all[..cut] {
                c.classify(l);
            }
            for (i, l) in all[cut..].iter().enumerate() {
                assert_eq!(
                    c.classify(l),
                    full[cut + i],
                    "line {} differs at cut {cut}",
                    cut + i
                );
            }
        }
    }

    #[test]
    fn an_empty_line_does_not_end_the_block() {
        // If blanks became the `prev`, every blank line in a reply would start a
        // fresh assistant bubble — one label row per paragraph.
        assert_eq!(
            kinds(&["reply", "", "still reply"]),
            vec![
                LineKind::Assistant,
                LineKind::Assistant,
                LineKind::Assistant
            ]
        );
    }

    #[test]
    fn blocks_split_on_kind_and_cover_every_row() {
        // Blocks must tile the buffer exactly: a gap would drop a line, and an
        // overlap would draw one twice.
        let rows = rows_of(&["› go", "", "⚙ Bash(ls)", "  │ a", "", "reply"]);
        let b = blocks(&rows);
        // The blank at index 4 inherits the tool above it, so it belongs to that
        // block; only the model's text starts a new one. Blanks carry no content
        // and are dropped by the layout, so which side of the boundary they land
        // on does not show.
        assert_eq!(
            b.iter()
                .map(|b| (b.start, b.end, b.kind))
                .collect::<Vec<_>>(),
            vec![
                (0, 2, LineKind::User),
                (2, 5, LineKind::Tool),
                (5, 6, LineKind::Assistant),
            ]
        );
        let mut at = 0;
        for block in &b {
            assert_eq!(block.start, at, "blocks must be contiguous");
            at = block.end;
        }
        assert_eq!(at, rows.len());
    }

    /// Rows tagged with the turn they belong to.
    fn turn_rows(spec: &[(u32, &[&str])]) -> VecDeque<Row> {
        let mut out = VecDeque::new();
        for (turn, lines) in spec {
            let mut c = Classifier::new();
            for t in *lines {
                out.push_back(Row::new(*t, c.classify(t), *turn));
            }
        }
        out
    }

    fn caption(_stat: Option<&TurnStat>, tools: usize) -> String {
        format!("{tools} tool calls")
    }

    /// Collapsed row texts. Bound to a local so the returned `Row`s outlive the
    /// call — `collapse` returns owned rows, but the iterator borrows them.
    fn collapsed(rows: &VecDeque<Row>, turns: &Turns, open: Option<u32>) -> Vec<String> {
        collapse(rows, turns, open, &caption)
            .into_iter()
            .map(|r| r.text)
            .collect()
    }

    #[test]
    fn a_closed_turn_keeps_its_prompt_its_reply_and_a_caption() {
        // The whole point of the view: the process is gone, the outcome and the
        // fact that work happened are not.
        let rows = turn_rows(&[(
            1,
            &[
                "› fix the scroll bug",
                "",
                "I'll look at the render path.",
                "⚙ Read(ui.rs)",
                "  │ fn draw() {",
                "Found it: the window is cut in source lines.",
            ],
        )]);
        let mut turns = Turns::default();
        turns.open(1);
        turns.close(8200, 1200, 0);

        let got = collapsed(&rows, &turns, None);
        // The blank after the prompt comes along: blank rows inside a kept block
        // are paragraph separators, so dropping them here would merge paragraphs
        // in the reply. The layout discards the ones at a block's edges.
        assert_eq!(
            got,
            vec![
                "› fix the scroll bug",
                "",
                "Found it: the window is cut in source lines.",
                "1 tool calls"
            ]
        );
    }

    #[test]
    fn an_open_turn_keeps_every_reply_it_has_so_far() {
        // Streamed text must not disappear when a tool call arrives mid-turn.
        let rows = turn_rows(&[(
            1,
            &[
                "› go",
                "",
                "Reading the file first.",
                "⚙ Read(ui.rs)",
                "  │ fn draw() {",
            ],
        )]);
        let mut turns = Turns::default();
        turns.open(1);

        let got = collapsed(&rows, &turns, Some(1));
        assert_eq!(got, vec!["› go", "", "Reading the file first."]);
        assert!(
            !got.iter().any(|t| t.contains("tool calls")),
            "no caption until the turn ends"
        );
    }

    #[test]
    fn a_trailing_status_line_does_not_hide_the_reply() {
        // `[Goal finished: …]` lands after the answer, so a naive trailing scan
        // would find no reply and show the turn as process only.
        let rows = turn_rows(&[(
            1,
            &["› go", "", "All done.", "[Goal finished: 3 iterations]"],
        )]);
        let mut turns = Turns::default();
        turns.open(1);
        turns.close(10, 1, 0);

        let got = collapsed(&rows, &turns, None);
        assert_eq!(
            got,
            vec![
                "› go",
                "",
                "All done.",
                "[Goal finished: 3 iterations]",
                "0 tool calls"
            ]
        );
    }

    #[test]
    fn an_error_survives_the_collapse() {
        // Hiding the one line that says something broke is the worst thing a
        // view built to hide things can do.
        let rows = turn_rows(&[(1, &["› go", "", "working…", "✗ connection timed out"])]);
        let mut turns = Turns::default();
        turns.open(1);
        turns.close(10, 1, 0);

        let got = collapsed(&rows, &turns, None);
        assert!(
            got.iter().any(|t| t.contains("connection timed out")),
            "{got:?}"
        );
    }

    #[test]
    fn process_blocks_are_dropped_but_every_turn_is_kept() {
        let rows = turn_rows(&[
            (1, &["› one", "", "⚙ Bash(ls)", "  │ a", "first answer"]),
            (2, &["› two", "", "second answer"]),
        ]);
        let mut turns = Turns::default();
        turns.open(1);
        turns.close(10, 1, 0);
        turns.open(2);
        turns.close(10, 1, 0);

        let got = collapsed(&rows, &turns, None);
        assert_eq!(
            got,
            vec![
                "› one",
                "",
                "first answer",
                "1 tool calls",
                "› two",
                "",
                "second answer",
                "0 tool calls"
            ]
        );
    }

    #[test]
    fn a_replayed_turn_without_figures_still_collapses() {
        // Window fetches carry no timing, so there is no TurnStat to consult —
        // treating that as "still running" would leave all restored history
        // expanded while live turns collapsed.
        let rows = turn_rows(&[(9, &["› restored", "", "⚙ Read(x)", "  │ y", "old answer"])]);
        let turns = Turns::default();

        let got = collapsed(&rows, &turns, None);
        assert_eq!(got, vec!["› restored", "", "old answer", "1 tool calls"]);
    }

    #[test]
    fn turns_close_once_and_keep_their_figures() {
        let mut t = Turns::default();
        t.open(1);
        assert!(!t.get(1).expect("turn").closed);
        t.close(1200, 40, 0);
        assert!(t.get(1).expect("turn").closed);
        assert_eq!(t.get(1).expect("turn").ms, Some(1200));
        // A second close must not restamp a finished turn
        t.close(9999, 99, 0);
        assert_eq!(t.get(1).expect("turn").ms, Some(1200));
    }

    #[test]
    fn turns_are_dropped_with_the_rows_they_describe() {
        let mut t = Turns::default();
        for id in 1..=5 {
            t.open(id);
            t.close(10, 1, 0);
        }
        t.retain_from(4);
        assert_eq!(t.len(), 2);
        assert!(t.get(3).is_none());
        assert!(t.get(5).is_some());
    }

    #[test]
    fn wrapping_counts_columns_not_characters() {
        assert_eq!(wrap_body("中文输入", 6), vec!["中文输", "入"]);
        assert_eq!(body_row_count(&["中文输入", "abc"], 6), 3);
    }

    #[test]
    fn the_user_marker_is_stripped_but_other_text_is_untouched() {
        assert_eq!(strip_user_marker("› hello"), "hello");
        assert_eq!(strip_user_marker("›hello"), "hello");
        assert_eq!(strip_user_marker("plain"), "plain");
    }
}
