//! Queued-message strip: what is waiting to be sent, drawn just above the composer.
//!
//! # Why it is a strip and not a count
//!
//! Queued messages used to be invisible: the composer title carried `N queued`
//! and the text itself only existed behind `Ctrl+L`. So "I typed three things
//! while it was working" looked identical to "I typed nothing", and the way to
//! find out was a key nobody had a reason to press. Every queued message now
//! takes a row of its own, says `queued`, and carries its position — the state
//! of the queue is readable without touching anything.

use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};

use crate::{agent_strip::fit, app::App, theme::Theme};

/// Rows the strip will spend, however long the queue is.
///
/// Three: the queue is shown *next to* the plan and the agents, and a long queue
/// that eats the transcript is a worse trade than a `+N more` row that says how
/// much is left.
pub const MAX_ROWS: usize = 3;

fn items(app: &App) -> Option<&std::collections::VecDeque<crate::app::Queued>> {
    let tab = app.active_tab()?;
    (!tab.queued.is_empty()).then_some(&tab.queued)
}

/// Rows the strip wants, capped by the caller's budget.
pub fn height(app: &App, max_height: u16) -> u16 {
    let Some(queue) = items(app) else {
        return 0;
    };
    queue.len().min(MAX_ROWS).min(max_height as usize) as u16
}

pub fn draw(frame: &mut Frame<'_>, area: Rect, app: &App) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let theme = Theme::NIGHT;
    let Some(queue) = items(app) else {
        return;
    };
    let paused = app.active_tab().is_some_and(|tab| tab.queue_paused);
    let total = queue.len();
    // 最后一行让给"还有多少条"——把剩余的条数说清楚，比多显示一条正文有用。
    let shown = queue.len().min(area.height as usize);
    let (visible, more) = if total > shown {
        (shown.saturating_sub(1), total - shown + 1)
    } else {
        (shown, 0)
    };
    // 状态词自己就是一种告示：琥珀色 `queued` 是"等回合结束就发"，压暗的 `paused`
    // 是"发了回合也压着不发"（Esc 打断之后就是这个状态）。
    let (label, color) = if paused {
        ("paused", theme.muted)
    } else {
        ("queued", theme.warn)
    };
    for (index, item) in queue.iter().take(visible).enumerate() {
        // 记号列固定 3 格，与子代理条、todo 条对齐：⏳ 占两格。
        let mark = if paused { "⏸" } else { "⏳" };
        let pad = if unicode_width::UnicodeWidthStr::width(mark) < 2 {
            " "
        } else {
            ""
        };
        let head = format!("{mark}{pad} {label} {}/{}  ", index + 1, total);
        let text_w = (area.width as usize)
            .saturating_sub(unicode_width::UnicodeWidthStr::width(head.as_str()));
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(format!("{mark}{pad} "), Style::default().fg(color)),
                Span::styled(
                    format!("{label} {}/{}", index + 1, total),
                    Style::default().fg(color),
                ),
                Span::raw("  "),
                Span::styled(fit(&item.shown, text_w), Style::default().fg(theme.text)),
            ])),
            Rect::new(area.x, area.y + index as u16, area.width, 1),
        );
    }
    if more > 0 {
        frame.render_widget(
            // 提示就写在这一行上：队列长到要折叠的时候，用户正盯着的就是这里，
            // 而"插队"这个动作只有在这条队列非空时才有意义。
            Paragraph::new(format!(
                "… {more} more queued · Ctrl+L to edit · Ctrl+Enter sends now"
            ))
            .style(Style::default().fg(theme.muted)),
            Rect::new(area.x, area.y + area.height - 1, area.width, 1),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn app_with_queue(texts: &[&str], paused: bool) -> App {
        let mut app = App::new();
        app.open_tab(1, "session 1");
        let tab = app.tab_for_mut(1).unwrap();
        for text in texts {
            tab.queued.push_back(crate::app::Queued {
                shown: (*text).into(),
                attachments: Vec::new(),
            });
        }
        tab.queue_paused = paused;
        app
    }

    fn screen(app: &App, width: u16, height: u16) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        term.draw(|f| draw(f, f.area(), app)).expect("draw");
        let buf = term.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buf.cell((x, y)).map_or(" ", |c| c.symbol()))
                    .collect()
            })
            .collect()
    }

    /// TestBackend 里一个汉字占一格、后面跟一个空格格，按内容比对先去空格。
    fn flat(s: &str) -> String {
        s.chars().filter(|c| *c != ' ').collect()
    }

    #[test]
    fn every_queued_message_gets_a_row_that_says_queued() {
        let app = app_with_queue(&["先跑测试", "再改文档"], false);
        assert_eq!(height(&app, 5), 2);
        let rows = screen(&app, 60, 2);
        assert!(flat(&rows[0]).contains("queued1/2"), "{:?}", rows[0]);
        assert!(flat(&rows[0]).contains("先跑测试"), "{:?}", rows[0]);
        assert!(flat(&rows[1]).contains("queued2/2"), "{:?}", rows[1]);
        assert!(flat(&rows[1]).contains("再改文档"), "{:?}", rows[1]);
    }

    #[test]
    fn a_long_queue_folds_into_a_count_instead_of_eating_the_transcript() {
        let app = app_with_queue(&["一", "二", "三", "四", "五"], false);
        assert_eq!(height(&app, 9), MAX_ROWS as u16);
        let rows = screen(&app, 60, 3);
        assert!(flat(&rows[0]).contains("queued1/5"), "{:?}", rows[0]);
        assert!(flat(&rows[1]).contains("queued2/5"), "{:?}", rows[1]);
        assert!(flat(&rows[2]).contains("3morequeued"), "{:?}", rows[2]);
    }

    #[test]
    fn a_paused_queue_says_paused() {
        // Esc 打断之后队列是压住的：说了"queued"却不发，比不说更糟。
        let app = app_with_queue(&["等会儿发"], true);
        let rows = screen(&app, 60, 1);
        assert!(flat(&rows[0]).contains("paused1/1"), "{:?}", rows[0]);
    }

    #[test]
    fn an_empty_queue_takes_no_rows_at_all() {
        let app = app_with_queue(&[], false);
        assert_eq!(height(&app, 9), 0);
        let rows = screen(&app, 40, 1);
        assert!(rows[0].trim().is_empty(), "{:?}", rows[0]);
    }
}
