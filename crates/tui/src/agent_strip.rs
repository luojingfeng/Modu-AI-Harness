//! Compact, persistent per-child progress rows above the composer.
//!
//! 子代理与 TODO 使用同一套紧凑条带：状态记号固定、标题只保留总进度，
//! 让用户先看到“谁在动”，再决定是否打开完整任务面板。
use crate::{
    app::App,
    subagent::{Row, SubagentStatus},
    theme::Theme,
};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};

/// 面板上下两条边框占的行数。
const BORDER_ROWS: u16 = 2;

/// 画得出一个框的最小高度：上框 + 一行内容 + 下框。
///
/// 低于这个高度就整个让位，不画无框的残影——条带从此是个「面板」，半截形态
/// 和用户要的样子对不上；布局预算耗尽时本来也会给它 0。
const MIN_BOX_ROWS: u16 = 3;

pub fn height(app: &App, max_height: u16) -> u16 {
    // 树不丢行（构建时没有任何一行被丢掉），所以行数就是这一屏的条数，
    // 不必为了数一遍先按同一套规则再筛一次。
    let rows = app.subagent_tree().len() as u16;
    if rows == 0 || max_height < MIN_BOX_ROWS {
        return 0;
    }
    // **先算「含边框」的总行数再夹**。反过来（先 `min` 内容行、再加 2）会让每一档
    // 预算都超报 2 行，条带就把输入框挤下去了。
    rows.saturating_add(BORDER_ROWS).min(max_height)
}

/// 每层「已结束 / 总数」，从第一层（`agent #1`）排到最深一层。
///
/// 层级取 `Row::label` 的**段数**（`1-1-1` 是 3 段），不是 `agent.depth`。屏幕上给
/// 用户读的就是这个编号，按 label 数才能保证标题里的「第三层」和编号带三段的那些
/// 行对得上——`indent()` 读 `depth`、`name()` 读 `label`，父代理被淘汰时两者会分叉
/// （孩子变新根，`label` 变 `1` 而 `depth` 仍是 3）。
///
/// `Failed` 计入分子：这一栏回答的是「还有没有在跑的」，所以「已结束」= 非 `Running`。
/// 失败本身由行上的 ❌ 表达，不必让数字替它说话。
///
/// 现在是**每帧从当前树现算**，所以 `MAX_SUBAGENTS` 淘汰最老的已结束代理时，分子
/// 可能倒退。这样换来的是标题和框里画出的行永远一致；另存一个累计计数器会让标题
/// 与可见行对不上，那更糟。
pub fn depth_counts(tree: &[Row<'_>]) -> Vec<(usize, usize)> {
    let mut levels: Vec<(usize, usize)> = Vec::new();
    for row in tree {
        // `1` → 0 段 → 第 0 层；`1-1-1` → 2 段 → 第 2 层。
        let level = row.label.matches('-').count();
        if levels.len() <= level {
            levels.resize(level + 1, (0, 0));
        }
        levels[level].1 += 1;
        if row.agent.status != SubagentStatus::Running {
            levels[level].0 += 1;
        }
    }
    levels
}

/// Legacy per-level progress summary, retained for the tasks-pane tests.
#[cfg(test)]
fn level_summary(tree: &[Row<'_>]) -> String {
    depth_counts(tree)
        .iter()
        .map(|(done, total)| format!("{done}/{total}"))
        .collect::<Vec<_>>()
        .join(",")
}

pub fn panel_height(app: &App, max_height: u16, collapsed: bool) -> u16 {
    if collapsed {
        u16::from(!app.subagent_tree().is_empty()).min(max_height)
    } else {
        height(app, max_height)
    }
}

pub fn draw_panel(frame: &mut Frame<'_>, area: Rect, app: &App, collapsed: bool) {
    if !collapsed {
        draw(frame, area, app);
        return;
    }
    if area.height == 0 {
        return;
    }
    let agents = app.subagent_tree();
    let done = agents
        .iter()
        .filter(|row| row.agent.status != SubagentStatus::Running)
        .count();
    let title = format!(" SUBAGENTS · {done}/{} ", agents.len());
    frame.render_widget(Paragraph::new(title).style(Theme::NIGHT.ok()), area);
}

pub fn draw(frame: &mut Frame<'_>, area: Rect, app: &App) {
    draw_at(frame, area, app, std::time::Instant::now());
}

fn draw_at(frame: &mut Frame<'_>, area: Rect, app: &App, now: std::time::Instant) {
    // 一行一个节点，**按树的顺序**：父在前，它的孩子紧跟其后。所以 `1-1`、`1-2`
    // 出现在 `1` 和 `2` 之间，而不是按它们出生的先后排到整条列表的末尾。
    let agents = app.subagent_tree();
    if agents.is_empty() || area.height < MIN_BOX_ROWS || area.width < 3 {
        return;
    }
    let theme = Theme::NIGHT;
    let done = agents
        .iter()
        .filter(|row| row.agent.status != SubagentStatus::Running)
        .count();
    let block = crate::ui::compact_panel_block(
        Span::styled(format!(" SUBAGENTS · {done}/{} ", agents.len()), theme.ok()),
        theme,
    );
    let inner = crate::ui::compact_panel_inner(area);
    frame.render_widget(block, area);
    crate::ui::draw_compact_panel_rail(frame, area, theme.ok);
    // 内容一律按 `inner` 算，不能再按 `area`：否则第一行会画到上边框上、截断行会
    // 画到下边框上。`inner.height` 至少是 1（上面已挡掉 height < 3）。
    let truncated = agents.len() > inner.height as usize;
    let visible = if truncated {
        inner.height.saturating_sub(1) as usize
    } else {
        agents.len()
    };
    // 按完整标签预留列宽，所有可见行共用列边界；列间留白不能依赖右对齐填充。
    let metrics: Vec<_> = agents
        .iter()
        .take(visible)
        .map(|node| {
            (
                node.agent.elapsed_label(),
                format!("{} tok", compact_tokens(node.agent.tokens)),
            )
        })
        .collect();
    let elapsed_width = metrics
        .iter()
        .map(|(time, _)| time.len())
        .max()
        .unwrap_or(0) as u16;
    let token_width = metrics
        .iter()
        .map(|(_, tokens)| tokens.len())
        .max()
        .unwrap_or(0) as u16;
    for (index, node) in agents.iter().take(visible).enumerate() {
        let agent = node.agent;
        let row = Rect::new(inner.x, inner.y + index as u16, inner.width, 1);
        let wide = inner.width >= 48;
        let columns = Layout::horizontal([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(if wide { 2 } else { 0 }),
            Constraint::Length(if wide { elapsed_width } else { 0 }),
            Constraint::Length(if wide { 2 } else { 0 }),
            Constraint::Length(if wide { token_width } else { 0 }),
        ])
        .split(row);
        let color = match agent.status {
            SubagentStatus::Running => {
                theme.breathing_green(now.saturating_duration_since(agent.started))
            }
            SubagentStatus::Done => theme.muted,
            SubagentStatus::Failed => theme.err,
        };
        frame.render_widget(
            Paragraph::new(agent.status.bullet()).style(Style::default().fg(color)),
            columns[0],
        );
        // 名字与主题合成一段，而不是各占一列：主题要**紧跟在名字后面两个字宽**，
        // 而不是对齐到本屏最长的名字之后 —— 列对齐会让 `agent #1` 后面拖出三四格，
        // 读起来就不再是「谁在干什么」而是一张表。
        // 编号与缩进一起说明**归属**：编号 `1-2` 本身写着"1 号派的第二个"，
        // 缩进让这份归属在竖着扫一眼时也看得出来。缩进算进名字这一段的宽度里，
        // 主题仍紧随名字。
        let name = format!("{}{}", node.indent(), node.name());
        let gap = "  ";
        use unicode_width::UnicodeWidthStr;
        let topic_w = (columns[1].width as usize).saturating_sub(name.width() + gap.width());
        // 主题是注解而不是主语：压暗一级，扫视时先看到 `agent #1-2`，需要时再读它。
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(name.clone(), Style::default().fg(theme.text)),
                Span::raw(gap),
                Span::styled(fit(&agent.topic, topic_w), Style::default().fg(theme.muted)),
            ])),
            columns[1],
        );
        if wide {
            frame.render_widget(
                Paragraph::new(metrics[index].0.as_str())
                    .alignment(ratatui::layout::Alignment::Right)
                    .style(Style::default().fg(theme.muted)),
                columns[3],
            );
            frame.render_widget(
                Paragraph::new(metrics[index].1.as_str())
                    .alignment(ratatui::layout::Alignment::Right)
                    .style(Style::default().fg(theme.muted)),
                columns[5],
            );
        }
    }
    if truncated {
        frame.render_widget(
            Paragraph::new(format!("+{} agents · Ctrl+G", agents.len() - visible))
                .style(Style::default().fg(theme.muted)),
            Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1),
        );
    }
}

/// 按显示宽度截断并加省略号。子代理条与 todo 条共用一份，避免两处
/// 各写一遍宽度计算而在中文/emoji 上各错一半。
pub(crate) fn fit(name: &str, width: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    let clean: String = name.chars().filter(|c| !c.is_control()).collect();
    if clean.width() <= width {
        return clean;
    }
    if width == 0 {
        return String::new();
    }
    let mut used = 0;
    let mut text = String::new();
    for c in clean.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width - 1 {
            break;
        }
        text.push(c);
        used += w;
    }
    text.push('…');
    text
}

fn compact_tokens(tokens: u64) -> String {
    if tokens < 1000 {
        return tokens.to_string();
    }
    let mut value = tokens as f64;
    for unit in ["k", "M", "B", "T", "Q", "E"] {
        value /= 1000.0;
        if value < 999.95 || unit == "E" {
            return if value >= 99.95 {
                format!("{value:.0}{unit}")
            } else {
                format!("{value:.1}{unit}")
            };
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn app() -> App {
        let mut app = App::new();
        app.open_tab(1, "parent");
        for id in 1..=5 {
            app.ingest_delta(1, &format!("[subagent #{id} started | worker {id}]\n"));
            let agent = app.subagent_mut(id).unwrap();
            agent.tokens = 1234;
        }
        app.ingest_delta(1, "[subagent #2 finished | 1250 tokens this turn]\n");
        app.subagent_mut(3).unwrap().status = SubagentStatus::Failed;
        app
    }
    #[test]
    fn breathing_dot_changes_color_without_moving_text() {
        use ratatui::{Terminal, backend::TestBackend};
        use std::time::{Duration, Instant};
        let mut app = App::new();
        app.open_tab(1, "test");
        app.ingest_delta(1, "[subagent #1 started | worker]\n");
        let now = Instant::now();
        let mut terminal = Terminal::new(TestBackend::new(40, 8)).unwrap();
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
        for state in [SubagentStatus::Done, SubagentStatus::Failed] {
            app.subagent_mut(1).unwrap().status = state;
            app.subagent_mut(1).unwrap().finished = Some(now);
            let first = render(&app, 0);
            let second = render(&app, 1200);
            assert_eq!(first, second, "停止后不得继续呼吸");
        }
    }

    #[test]
    fn metrics_keep_a_gap_and_complete_token_units_on_every_row() {
        use std::time::{Duration, Instant};
        let mut app = app();
        let started = Instant::now();
        for (id, seconds, tokens) in [
            (1, 85, 25_500),
            (2, 31, 12_100),
            (3, 94, 34_100),
            (4, 19, 3_800),
            (5, 360_000, u64::MAX),
        ] {
            let agent = app.subagent_mut(id).unwrap();
            agent.started = started;
            agent.finished = Some(started + Duration::from_secs(seconds));
            agent.tokens = tokens;
            agent.topic = "很长的任务说明".repeat(40);
        }
        for width in [54, 80, 200] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 7)).unwrap();
            terminal.draw(|f| draw(f, f.area(), &app)).unwrap();
            let buffer = terminal.backend().buffer();
            for (y, token) in [
                (1, "25.5k tok"),
                (2, "12.1k tok"),
                (3, "34.1k tok"),
                (4, "3.8k tok"),
                (5, "18.4E tok"),
            ] {
                let row = (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>();
                let agent = app.subagent_mut(y as u64).unwrap();
                let time = agent.elapsed_label();
                let token_at = row
                    .find(token)
                    .unwrap_or_else(|| panic!("missing {token}: {row}"));
                let time_end = row
                    .find(&time)
                    .unwrap_or_else(|| panic!("missing {time}: {row}"))
                    + time.len();
                assert!(
                    token_at >= time_end + 2,
                    "metrics need a two-cell gap: {row}"
                );
                assert!(row[time_end..token_at].chars().all(|c| c == ' '), "{row}");
            }
        }
    }

    #[test]
    fn shows_five_rows_with_aligned_status_duration_and_tokens() {
        let app = app();
        assert_eq!(height(&app, 10), 7, "5 行内容 + 上下两条边框");
        // 面板是一个框：第 0 行是上边框，内容从第 1 行起。
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(65, 7)).unwrap();
        terminal.draw(|f| draw(f, f.area(), &app)).unwrap();
        let b = terminal.backend().buffer();
        for y in 1..=5 {
            let row = (0..65).map(|x| b[(x, y)].symbol()).collect::<String>();
            assert!(row.contains(&format!("worker {y}")), "{row}");
            assert!(row.contains("1.2k"), "{row}");
        }
        let all = b.content.iter().map(|c| c.symbol()).collect::<String>();
        assert!(all.contains("✓"));
        assert!(all.contains("×"));
        assert!(all.contains("●"));
        assert!(!all.contains("Running"), "状态文字由固定记号承担");
    }

    #[test]
    fn each_row_reads_agent_n_then_its_task_topic() {
        // 用户要的一行是 `agent#1 任务主题`：名字在前，主题紧跟其后，
        // 每一行都能自己说明「谁在干什么」，不必回头翻 scrollback。
        let app = app();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 7)).unwrap();
        terminal.draw(|f| draw(f, f.area(), &app)).unwrap();
        let b = terminal.backend().buffer();
        for y in 1..=5 {
            let row = (0..80).map(|x| b[(x, y)].symbol()).collect::<String>();
            let id = y;
            let name_at = row
                .find(&format!("agent #{id}"))
                .unwrap_or_else(|| panic!("{row}"));
            let topic_at = row
                .find(&format!("worker {id}"))
                .unwrap_or_else(|| panic!("{row}"));
            assert!(name_at < topic_at, "topic must follow the name: {row}");
        }
    }

    #[test]
    fn the_topic_sits_exactly_two_character_widths_after_the_name() {
        // 用户要的读法：名字后面空**两个字宽**就是主题。用 `#1` 和它的孙子 `#1-1-1`
        // 对比——名字长度差着好几格，主题到名字的距离必须一样；主题列对齐（老做法）
        // 会让短的后面多出好几格，那读起来是表格，不是「谁在干什么」。
        let mut app = App::new();
        app.open_tab(1, "parent");
        app.ingest_delta(1, "[subagent #1 started d1 | worker 1]\n");
        app.ingest_delta(1, "[subagent #2 started d2 p1 | worker 2]\n");
        app.ingest_delta(1, "[subagent #3 started d3 p2 | worker 3]\n");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 5)).unwrap();
        terminal.draw(|f| draw(f, f.area(), &app)).unwrap();
        let b = terminal.backend().buffer();
        // 行号 +1：第 0 行让给上边框。
        for (y, name, id) in [
            (1_u16, "agent #1", 1),
            (2, "agent #1-1", 2),
            (3, "agent #1-1-1", 3),
        ] {
            let row = (0..90).map(|x| b[(x, y)].symbol()).collect::<String>();
            let topic = format!("worker {id}");
            let name_at = row.find(name).unwrap_or_else(|| panic!("{row}"));
            let topic_at = row.find(&topic).unwrap_or_else(|| panic!("{row}"));
            assert_eq!(
                topic_at - (name_at + name.chars().count()),
                2,
                "exactly two character widths between name and topic: {row}"
            );
        }
    }

    #[test]
    fn a_childs_row_sits_between_its_parent_and_the_next_root() {
        // 用户要的读法：谁派出来的，它的行就在谁下面。`1-1`、`1-2` 出现在 `1`
        // 和 `2` 中间——按出生先后排的话，它们会落到整条列表的末尾去。
        let mut app = App::new();
        app.open_tab(1, "parent");
        app.ingest_delta(1, "[subagent #1 started d1 | 老大]\n");
        app.ingest_delta(1, "[subagent #2 started d1 | 老二]\n");
        // 老二虽然先出生，但它是 1 号派出来的，得排在 1 号下面
        app.ingest_delta(1, "[subagent #3 started d2 p1 | 老大的第一个]\n");
        app.ingest_delta(1, "[subagent #4 started d3 p3 | 老大的第一个的]\n");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 6)).unwrap();
        terminal.draw(|f| draw(f, f.area(), &app)).unwrap();
        let b = terminal.backend().buffer();
        // 第 0 行是上边框、第 5 行是下边框，四行内容在 1..=4。
        let rows: Vec<String> = (1..5)
            .map(|y| (0..80).map(|x| b[(x, y)].symbol()).collect::<String>())
            .collect();
        assert!(rows[0].contains("agent #1 "), "{}", rows[0]);
        assert!(rows[1].contains("agent #1-1 "), "{}", rows[1]);
        assert!(rows[2].contains("agent #1-1-1 "), "{}", rows[2]);
        assert!(rows[3].contains("agent #2 "), "{}", rows[3]);
    }

    #[test]
    fn an_agent_without_a_topic_still_shows_its_name() {
        // 老格式的 started 行没有主题，名字不能跟着一起消失。
        let mut app = App::new();
        app.open_tab(1, "parent");
        app.ingest_delta(1, "[subagent #1 started]\n");
        // 60×3 是能画出一个框的最小高度（上框 + 1 行内容 + 下框）。
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 3)).unwrap();
        terminal.draw(|f| draw(f, f.area(), &app)).unwrap();
        let b = terminal.backend().buffer();
        let row = (0..60).map(|x| b[(x, 1)].symbol()).collect::<String>();
        assert!(row.contains("agent #1"), "{row}");
    }

    #[test]
    fn a_box_that_cannot_fit_draws_nothing_rather_than_a_borderless_remnant() {
        // 面板从此是个「框」：高度连 3 行都不到时整个让位，不画半截无框的行。
        // 高度函数也必须同意这一点——不然布局会为一条根本不画的条带留出空间。
        let app = app();
        assert_eq!(height(&app, 0), 0);
        assert_eq!(height(&app, 2), 0);
        assert_eq!(height(&app, 3), 3, "刚好放得下：上框 + 1 行内容 + 下框");
        for h in [1_u16, 2] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, h)).unwrap();
            terminal.draw(|f| draw(f, f.area(), &app)).unwrap();
            let b = terminal.backend().buffer();
            let all = (0..h)
                .flat_map(|y| (0..60).map(move |x| (x, y)))
                .map(|(x, y)| b[(x, y)].symbol())
                .collect::<String>();
            assert!(
                !all.contains('╭') && !all.contains('│'),
                "{h} 行放不下框，不该画边框：{all:?}"
            );
        }
    }

    #[test]
    fn the_title_counts_settled_over_total_for_each_level() {
        // 用户要的 `Subagents (X/Y,N/M,Q/Z…)`：第一层一对、第二层一对……
        // `Failed` 计入分子——这一栏回答的是「还有没有在跑的」，失败由行上的 ❌ 表达。
        let mut app = App::new();
        app.open_tab(1, "parent");
        app.ingest_delta(1, "[subagent #1 started d1 | 甲]\n");
        app.ingest_delta(1, "[subagent #2 started d1 | 乙]\n");
        app.ingest_delta(1, "[subagent #3 started d1 | 丙]\n");
        app.ingest_delta(1, "[subagent #4 started d2 p1 | 甲的孙子]\n");
        app.ingest_delta(1, "[subagent #5 started d2 p1 | 甲的另一个孙子]\n");
        app.subagent_mut(1).unwrap().status = SubagentStatus::Done;
        app.subagent_mut(2).unwrap().status = SubagentStatus::Failed;
        // 3 号留在 Running；5 号也 Done。
        app.subagent_mut(5).unwrap().status = SubagentStatus::Done;

        let tree = app.subagent_tree();
        assert_eq!(
            depth_counts(&tree),
            vec![(2, 3), (1, 2)],
            "第一层 2/3（1 Done + 1 Failed + 1 Running），第二层 1/2"
        );
        assert_eq!(level_summary(&tree), "2/3,1/2");
    }

    #[test]
    fn narrow_unicode_names_do_not_overwrite_metric_columns() {
        let mut app = app();
        app.subagent_mut(1).unwrap().topic = "中文超长代理名称测试".repeat(5);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(24, 6)).unwrap();
        terminal.draw(|f| draw(f, f.area(), &app)).unwrap();
        let b = terminal.backend().buffer();
        // 首行是上边框，第一行内容在第 1 行。
        let row = (0..24).map(|x| b[(x, 1)].symbol()).collect::<String>();
        assert!(row.contains("agent #1"), "{row}");
        assert!(
            !row.contains("1.2k"),
            "窄屏隐藏 token 列，避免覆盖主题：{row}"
        );
        assert!(!row.contains("0s"), "窄屏隐藏耗时列，避免覆盖主题：{row}");
        assert_eq!(height(&app, 3), 3, "预算只给 3 行时，面板就只要 3 行");
    }
}
