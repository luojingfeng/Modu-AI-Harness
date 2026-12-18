//! Todo list strip: the model's plan, drawn like the subagent rows.
//!
//! # Why this is parsed from text instead of a protocol event
//!
//! The plan already reaches every front end as the `UpdatePlan` tool's own
//! rendered text (`modu_core::Plan::render`), streamed on the same text channel
//! as the subagent lifecycle lines. A structured event would mean touching the
//! protocol, both backends and their tests to carry something the text already
//! carries in full — and the text is what a *human* reads in the transcript, so
//! the strip and the transcript cannot disagree about the list.
//!
//! The trade is a parser that has to stay in step with the renderer. Two things
//! keep that honest: the header's `(done/total)` count is checked against the
//! number of items parsed, and a block that does not match is **ignored**
//! (keeping the previous list) rather than shown half-built.

use std::time::Instant;

use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};

use crate::{
    app::{App, TabState},
    theme::Theme,
};

/// One plan item, as the model wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoItem {
    pub step: String,
    pub status: TodoStatus,
    /// 这一项是什么时候开始执行的——转圈的速度就是从这里来的。
    /// 解析不带时间戳，所以状态从别处变成 `InProgress` 时由调用方补上。
    pub since: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

impl TodoStatus {
    /// 清单使用固定的三个记号：○ 待执行、● 执行中、✓ 已完成。
    ///
    /// 字形不随时间旋转；运行时只让圆点颜色呼吸，保持清单可扫读。
    fn mark(self, _elapsed: std::time::Duration, _running: bool) -> &'static str {
        match self {
            TodoStatus::Pending => "○",
            TodoStatus::InProgress => "●",
            TodoStatus::Completed => "✓",
        }
    }
}

/// 空闲却还有没做完的项时，条带顶上多出来的那行说明。
///
/// 没有它，用户看到的是"一个不转的记号 + 空荡荡的屏幕"，得自己推断发生了什么。
/// 有它就是一句实话：回合结束了，计划没做完。
const UNFINISHED_NOTE: &str = "计划未完成 · 回合已结束";

/// Parse the plan block out of streamed text.
///
/// `None` means "no complete block here" — the caller keeps what it had. A
/// half-arrived block (a split delta) must not blank the list.
pub fn parse(text: &str) -> Option<Vec<(String, TodoStatus)>> {
    let mut items: Vec<(String, TodoStatus)> = Vec::new();
    let mut expected: Option<usize> = None;
    for raw in text.lines() {
        let line = raw.trim_end();
        if let Some(rest) = line.strip_prefix("Todo list (") {
            // A new header starts a new block; anything before it was a leftover.
            items.clear();
            expected = Some(total_of(rest)?);
            continue;
        }
        // 头部之前的内容不属于清单（同一个 sink 里可能还有别的输出）：跳过。
        let Some(total) = expected else {
            continue;
        };
        // 数够了就是够了：**后面的一行属于别的东西**。真实的流里，渲染好的清单
        // 后面紧跟着这个工具的结果行（`│ todo list updated: …`），把它当成"清单
        // 里出现了非法条目"会让整块作废——清单在屏幕上、条带却空着。
        if items.len() == total {
            continue;
        }
        let trimmed = line.trim_start();
        let Some((_, after)) = trimmed.split_once(". ") else {
            // 条目读到一半就断了：整块作废，继续显示上一版清单。
            if !trimmed.is_empty() {
                return None;
            }
            continue;
        };
        // 记号整体取到 `]` 为止，**不能**按第一个空格切：`[ ]` 里本来就有一个空格，
        // 按空格切会把待执行项读成 "[" 而整块作废。
        let close = after.find(']')?;
        let status = match &after[..=close] {
            "[x]" => TodoStatus::Completed,
            "[▶]" => TodoStatus::InProgress,
            "[ ]" => TodoStatus::Pending,
            _ => return None,
        };
        items.push((after[close + 1..].trim().to_string(), status));
    }
    match expected {
        Some(total) if total == items.len() && !items.is_empty() => Some(items),
        _ => None,
    }
}

/// `1/3 done)` → `3`.
fn total_of(rest: &str) -> Option<usize> {
    let (_, tail) = rest.split_once('/')?;
    let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok().filter(|n| *n > 0)
}

/// 清单是不是已经**全部完成**。
///
/// 全部完成之后它就不再是"计划"了：下一条消息发出去时条带要把它收走，而不是
/// 一直占着输入框上方那几行。没做完的（有 pending 或 in_progress）不受影响——
/// 那是还在用的计划。
pub fn all_done(items: &[TodoItem]) -> bool {
    !items.is_empty() && items.iter().all(|i| i.status == TodoStatus::Completed)
}

/// 面板上下两条边框占的行数。
const BORDER_ROWS: u16 = 2;

/// 画得出一个框的最小高度：上框 + 一行内容 + 下框。
///
/// 低于这个高度就整个让位，不画无框的残影。
const MIN_BOX_ROWS: u16 = 3;

/// Expanded TODO strip ceiling (10 content rows + 2 borders) so an overgrown
/// plan never swallows half the terminal viewport.
const MAX_EXPANDED_BOX_ROWS: u16 = 12;

enum DisplayRow<'a> {
    Summary(usize),
    Item(&'a TodoItem),
}

/// Collapse older completed milestones when a long list has many completed items
/// ahead of unfinished work, keeping the latest 2 completed + all active items.
/// Short lists (<= 8 items) render verbatim.
fn compact_rows(items: &[TodoItem]) -> Vec<DisplayRow<'_>> {
    if items.len() <= 8 {
        return items.iter().map(DisplayRow::Item).collect();
    }
    let completed_total = items
        .iter()
        .filter(|i| i.status == TodoStatus::Completed)
        .count();
    let has_unfinished = completed_total < items.len();
    if !has_unfinished || completed_total <= 3 {
        return items.iter().map(DisplayRow::Item).collect();
    }
    // Keep the last 2 completed items for recent context, plus every non-completed item.
    let keep_recent_done = 2usize;
    let collapse_done = completed_total - keep_recent_done;
    let mut rows = Vec::with_capacity(items.len() - collapse_done + 1);
    rows.push(DisplayRow::Summary(collapse_done));
    let mut skipped = 0usize;
    for item in items {
        if item.status == TodoStatus::Completed && skipped < collapse_done {
            skipped += 1;
            continue;
        }
        rows.push(DisplayRow::Item(item));
    }
    rows
}

/// Rows the strip wants, capped by the caller's budget.
pub fn height(app: &App, max_height: u16) -> u16 {
    let Some(items) = current(app) else {
        return 0;
    };
    if max_height < MIN_BOX_ROWS {
        return 0;
    }
    // **先算「含边框」的总行数再夹**：反过来（先夹内容行、再加 2 行边框）会让每一档
    // 预算都超报 2 行，条带就把输入框挤下去。老写法 `min(预算 - note) + note` 在预算
    // 为 0 时就已经是这个毛病（空闲且计划未完成时 note = 1，返回 1 > 预算 0）。
    let rows = u16::try_from(compact_rows(items).len()).unwrap_or(u16::MAX);
    let want = rows + u16::from(unfinished_and_idle(app, items)) + BORDER_ROWS;
    want.min(MAX_EXPANDED_BOX_ROWS).min(max_height)
}

/// 计划没做完、而回合已经结束了。
///
/// 正是那个"看着像卡住"的组合：记号不动了（或者说以前还在转），条带却没有任何
/// 一句话解释为什么停了。
fn unfinished_and_idle(app: &App, items: &[TodoItem]) -> bool {
    let running = app.active_tab().is_some_and(|tab| {
        matches!(
            tab.state(),
            TabState::Streaming | TabState::AwaitingApproval
        )
    });
    !running && items.iter().any(|i| i.status == TodoStatus::InProgress)
}

fn current(app: &App) -> Option<&Vec<TodoItem>> {
    let session = app.active_tab().map(|tab| tab.session)?;
    app.todos(session).filter(|items| !items.is_empty())
}

/// The strip: one row per item, in the model's own order.
pub fn panel_height(app: &App, max_height: u16, collapsed: bool) -> u16 {
    if collapsed {
        u16::from(current(app).is_some()).min(max_height)
    } else {
        height(app, max_height)
    }
}

/// Hit-test region for the top-right `×` close button on the TODO strip.
///
/// Covers `" × ┐"` (4 columns on the top row) when the strip is wide enough
/// to display both the title and close glyph without colliding.
pub fn close_button_rect(area: Rect) -> Option<Rect> {
    if area.height == 0 || area.width < 12 {
        return None;
    }
    let w = 4u16.min(area.width);
    Some(Rect::new(area.right().saturating_sub(w), area.y, w, 1))
}

/// Whether a mouse click inside `area` landed on the top-right `×` close mark.
pub fn is_close_hit(area: Rect, point: ratatui::layout::Position) -> bool {
    close_button_rect(area).is_some_and(|r| r.contains(point))
}

pub fn draw_panel(frame: &mut Frame<'_>, area: Rect, app: &App, collapsed: bool) {
    draw_panel_themed(frame, area, app, collapsed, Theme::NIGHT);
}

pub fn draw_panel_themed(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    collapsed: bool,
    theme: Theme,
) {
    if !collapsed {
        draw_at_themed(frame, area, app, std::time::Instant::now(), theme);
        return;
    }
    if area.height == 0 {
        return;
    }
    let Some(items) = current(app) else {
        return;
    };
    let done = items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    let title = format!(" TODO · {done}/{} ", items.len());
    let close = " × ";
    let title_w = unicode_width::UnicodeWidthStr::width(title.as_str());
    let close_w = unicode_width::UnicodeWidthStr::width(close);
    let total_w = area.width as usize;
    if close_button_rect(area).is_some() && title_w + 1 + close_w <= total_w {
        let gap = total_w - title_w - close_w;
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(title, theme.ok()),
                Span::raw(" ".repeat(gap)),
                Span::styled(close, Style::default().fg(theme.border).bg(theme.bg)),
            ])),
            area,
        );
    } else {
        frame.render_widget(Paragraph::new(title).style(theme.ok()), area);
    }
}

pub fn draw(frame: &mut Frame<'_>, area: Rect, app: &App) {
    draw_at(frame, area, app, std::time::Instant::now());
}

fn draw_at(frame: &mut Frame<'_>, area: Rect, app: &App, now: std::time::Instant) {
    draw_at_themed(frame, area, app, now, Theme::NIGHT);
}

fn draw_at_themed(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    now: std::time::Instant,
    theme: Theme,
) {
    let Some(items) = current(app) else {
        return;
    };
    if area.height < MIN_BOX_ROWS || area.width < 3 {
        return;
    }
    // 标题里的数字**从解析后的条目现算**，不用流里头部那串 `(1/3 done)`——那串只在
    // 解析时用来校验条目数、不保留。现算才能保证标题和框里画出的记号永远一致。
    let done = items
        .iter()
        .filter(|i| i.status == TodoStatus::Completed)
        .count();
    let mut block = crate::ui::compact_panel_block(
        Span::styled(format!(" TODO · {done}/{} ", items.len()), theme.ok()),
        theme,
    );
    if close_button_rect(area).is_some() {
        block = block.title_top(
            Line::from(Span::styled(
                " × ",
                Style::default().fg(theme.border).bg(theme.bg),
            ))
            .right_aligned(),
        );
    }
    let inner = crate::ui::compact_panel_inner(area);
    frame.render_widget(block, area);
    crate::ui::draw_compact_panel_rail(frame, area, theme.ok);

    let running = app.active_tab().is_some_and(|tab| {
        matches!(
            tab.state(),
            TabState::Streaming | TabState::AwaitingApproval
        )
    });
    // 顶部那行（"回合结束了、计划没做完"）先占格，条目再排下去。它只在「提示 + 至少
    // 一行条目」都放得下时才占格，否则会把条目整个挤没、只剩一句解释。
    let note_rows = u16::from(unfinished_and_idle(app, items) && inner.height >= 2);
    if note_rows > 0 {
        frame.render_widget(
            Paragraph::new(format!("! {UNFINISHED_NOTE}")).style(Style::default().fg(theme.warn)),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
    }
    // 不变式：`list.height` 恒 ≥ 1——note 只在 `inner.height ≥ 2` 时占格，而
    // `inner.height ≥ 1`（`area.height < 3` 已提前 return）。
    let list = Rect {
        y: inner.y + note_rows,
        height: inner.height - note_rows,
        ..inner
    };
    let display = compact_rows(items);
    let truncated = display.len() > list.height as usize;
    let visible = if truncated {
        list.height.saturating_sub(1) as usize
    } else {
        display.len()
    };
    for (index, entry) in display.iter().take(visible).enumerate() {
        let row = Rect::new(list.x, list.y + index as u16, list.width, 1);
        let text_w = (list.width as usize).saturating_sub(3);
        match entry {
            DisplayRow::Summary(hidden) => {
                frame.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::styled("✓  ", Style::default().fg(theme.muted)),
                        Span::styled(
                            crate::agent_strip::fit(
                                &format!("{hidden} earlier completed · /todo prune · /todo clear"),
                                text_w,
                            ),
                            Style::default().fg(theme.muted),
                        ),
                    ])),
                    row,
                );
            }
            DisplayRow::Item(item) => {
                let color = match item.status {
                    TodoStatus::InProgress => theme.ok,
                    TodoStatus::Pending => theme.text,
                    TodoStatus::Completed => theme.muted,
                };
                // 记号列固定 3 格：固定记号宽度让每个条目的文字都从同一列开始。
                let elapsed = now.saturating_duration_since(item.since);
                let mark = item.status.mark(elapsed, running);
                // 等待批准、回合结束时不呼吸，避免把未完成误报为仍在执行。
                let dot_color = if item.status == TodoStatus::InProgress
                    && app
                        .active_tab()
                        .is_some_and(|tab| tab.state() == TabState::Streaming)
                {
                    theme.breathing_green(elapsed)
                } else {
                    color
                };
                frame.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::styled(format!("{mark}  "), Style::default().fg(dot_color)),
                        Span::styled(
                            crate::agent_strip::fit(&item.step, text_w),
                            Style::default().fg(color),
                        ),
                    ])),
                    row,
                );
            }
        }
    }
    if truncated {
        // `saturating_sub`：`list.height` 按上面的不变式恒 ≥ 1，这里只是不让一个
        // 将来的改动把「少留一行」变成 debug 下的减法下溢 panic。
        frame.render_widget(
            Paragraph::new(format!("+{} more", display.len() - visible))
                .style(Style::default().fg(theme.muted)),
            Rect::new(
                list.x,
                list.y + list.height.saturating_sub(1),
                list.width,
                1,
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RENDERED: &str =
        "Todo list (1/3 done)\n  1. [x] 读代码\n  2. [▶] 改渲染\n  3. [ ] 补测试\n";

    #[test]
    fn breathing_dot_changes_color_without_moving_text() {
        use ratatui::{Terminal, backend::TestBackend};
        use std::time::{Duration, Instant};
        let mut app = App::new();
        app.open_tab(1, "test");
        app.ingest_delta(
            1,
            "Todo list (1/3 done)\n  1. [x] done\n  2. [▶] work\n  3. [ ] next\n",
        );
        app.set_state(1, TabState::Streaming);
        let now = Instant::now();
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();
        let mut render = |app: &App, offset| {
            terminal
                .draw(|f| draw_at(f, f.area(), app, now + Duration::from_millis(offset)))
                .unwrap();
            terminal.backend().buffer().clone()
        };
        let first = render(&app, 0);
        let second = render(&app, 1200);
        let dot = first
            .content
            .iter()
            .position(|c| c.symbol() == "●")
            .unwrap();
        assert_ne!(
            first.content[dot].fg, second.content[dot].fg,
            "运行绿点应随时间呼吸"
        );
        for (index, (a, b)) in first.content.iter().zip(&second.content).enumerate() {
            assert_eq!(a.symbol(), b.symbol(), "动画不得改变字符或布局");
            if index != dot && !a.symbol().trim().is_empty() {
                assert_eq!(a.fg, b.fg, "圆点之外的文字保持原色");
            }
        }
        for state in [TabState::Idle, TabState::AwaitingApproval] {
            app.set_state(1, state);
            let first = render(&app, 0);
            let second = render(&app, 1200);
            assert_eq!(first, second, "停止后不得继续呼吸");
        }
    }

    #[test]
    fn a_rendered_plan_parses_into_items_in_order() {
        let items = parse(RENDERED).expect("block parses");
        assert_eq!(items.len(), 3);
        assert_eq!(items[0], ("读代码".to_string(), TodoStatus::Completed));
        assert_eq!(items[1], ("改渲染".to_string(), TodoStatus::InProgress));
        assert_eq!(items[2], ("补测试".to_string(), TodoStatus::Pending));
    }

    #[test]
    fn the_tool_result_line_after_the_list_does_not_invalidate_it() {
        // 真实的流长这样：渲染好的清单后面紧跟着这个工具的结果行。第一版解析把
        // 它当成"清单里有非法条目"整块作废，于是清单在屏幕上、条带却空着。
        let real = "Todo list (1/3 done)\n  1. [x] 读渲染路径与条带布局\n  \
2. [▶] 改 todo 条带的记号与缩进\n  3. [ ] 补测试并渲染一张对照屏\n  \
│ todo list updated: 1/3 done, in progress «改 todo 条带的记号与缩进»\n";
        let items = parse(real).expect("a complete list followed by the tool result still parses");
        assert_eq!(items.len(), 3);
        assert_eq!(items[2].1, TodoStatus::Pending);
    }

    #[test]
    fn a_truncated_block_is_ignored_rather_than_shown_half_built() {
        // 流被切断时**必须**整块作废：显示一个缺了最后一项的清单，比继续显示旧清单更糟。
        let half = "Todo list (1/3 done)\n  1. [x] 读代码\n  2. [▶] 改渲";
        assert_eq!(parse(half), None);
    }

    #[test]
    fn text_without_a_plan_block_is_not_a_plan() {
        assert_eq!(parse("普通回复，没有清单\n"), None);
        assert_eq!(
            parse("Todo list (0/2 done)\n"),
            None,
            "header with no items"
        );
        assert_eq!(
            parse("Todo list (0/0 done)\n"),
            None,
            "an empty list is not a plan"
        );
    }

    #[test]
    fn the_last_block_wins_when_a_delta_carries_two() {
        let two = format!("{RENDERED}Todo list (2/2 done)\n  1. [x] 甲\n  2. [x] 乙\n");
        let items = parse(&two).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].0, "乙");
    }

    #[test]
    fn a_list_counts_as_done_only_when_every_item_is() {
        let mut items = parse("Todo list (2/2 done)\n  1. [x] 甲\n  2. [x] 乙\n")
            .unwrap()
            .into_iter()
            .map(|(step, status)| TodoItem {
                step,
                status,
                since: Instant::now(),
            })
            .collect::<Vec<_>>();
        assert!(all_done(&items));
        items[1].status = TodoStatus::Pending;
        assert!(!all_done(&items), "还有没做完的就不是完成");
        assert!(!all_done(&[]), "空清单不算完成");
    }

    #[test]
    fn the_three_marks_are_stable_and_scan_friendly() {
        let zero = std::time::Duration::ZERO;
        assert_eq!(TodoStatus::Pending.mark(zero, true), "○");
        assert_eq!(TodoStatus::InProgress.mark(zero, true), "●");
        assert_eq!(TodoStatus::Completed.mark(zero, true), "✓");
        assert_eq!(
            TodoStatus::InProgress.mark(std::time::Duration::from_secs(5), false),
            "●",
            "状态记号不应因时间或回合是否运行而跳动"
        );
    }

    #[test]
    fn long_todo_list_collapses_older_completed_items_and_caps_height() {
        let mut app = App::new();
        app.open_tab(1, "test");
        let mut items: Vec<(String, TodoStatus)> = (1..=36)
            .map(|i| (format!("old milestone {i}"), TodoStatus::Completed))
            .collect();
        items.push(("current remaining task".into(), TodoStatus::Pending));
        app.set_plan(1, items);

        // 36 completed + 1 pending collapses to: 1 summary + 2 recent completed + 1 pending = 4 content rows (+2 borders = 6).
        let h = height(&app, 40);
        assert_eq!(
            h, 6,
            "36 old completed items should collapse cleanly, not eat half the screen"
        );

        use ratatui::{Terminal, backend::TestBackend};
        let mut term = Terminal::new(TestBackend::new(80, h)).unwrap();
        term.draw(|f| draw(f, f.area(), &app)).unwrap();
        let buf = term.backend().buffer();
        let screen: String = (0..h)
            .map(|y| (0..80).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen.contains("34 earlier completed"), "{screen}");
        assert!(screen.contains("old milestone 36"), "{screen}");
        assert!(screen.contains("current remaining task"), "{screen}");
        // Top-right close mark `×` is drawn in border color and matches close_button_rect.
        let top_row: String = (0..80).map(|x| buf[(x, 0)].symbol()).collect();
        let x_pos = top_row.find('×').expect("expected top-right × close mark");
        let x_col = unicode_width::UnicodeWidthStr::width(&top_row[..x_pos]) as u16;
        assert_eq!(buf[(x_col, 0)].fg, Theme::NIGHT.border);
        assert!(is_close_hit(
            Rect::new(0, 0, 80, h),
            ratatui::layout::Position::new(x_col, 0)
        ));
        assert!(!is_close_hit(
            Rect::new(0, 0, 80, h),
            ratatui::layout::Position::new(4, 0)
        ));
    }
}
