//! Lightweight markdown → ratatui spans.
//!
//! No tree-sitter: Grok Build's pager also avoids a grammar runtime so the
//! TUI stays inside the memory budget. Block rules are line-oriented;
//! inline rules cover the markers models actually emit.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use crate::theme::{Theme, mix};

#[derive(Debug, Clone, Copy)]
pub struct MdStyle {
    pub text: Style,
    pub bold: Style,
    pub italic: Style,
    pub strike: Style,
    pub code: Style,
    pub code_block: Style,
    pub heading: Style,
    pub list: Style,
    pub link: Style,
    pub quote: Style,
    pub border: Style,
    pub syn_keyword: Style,
    pub syn_string: Style,
    pub syn_number: Style,
}

impl MdStyle {
    /// `accent` is the **block's** colour — the same one its title uses.
    ///
    /// It used to be read straight off the theme, which was fine while every
    /// block was the same purple. The moment one block turned green, a reply
    /// would have carried purple headings, purple list bullets and a purple
    /// code tint on a green surface: not a palette, two widgets spliced
    /// together. Passed in, one block's markdown follows that block.
    pub fn new(th: Theme, fg: Color, bg: Color, accent: Color) -> Self {
        let base = Style::default().fg(fg).bg(bg);
        Self {
            text: base,
            bold: base.add_modifier(Modifier::BOLD),
            italic: base.add_modifier(Modifier::ITALIC),
            strike: base.add_modifier(Modifier::CROSSED_OUT).fg(th.muted),
            code: Style::default()
                .fg(mix(fg, accent, 0.55))
                .bg(mix(bg, accent, 0.12))
                .add_modifier(Modifier::ITALIC),
            code_block: Style::default()
                .fg(mix(fg, accent, 0.75))
                .bg(mix(bg, accent, 0.16)),
            heading: Style::default()
                .fg(accent)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
            list: Style::default().fg(accent).bg(bg),
            link: Style::default()
                .fg(accent)
                .bg(bg)
                .add_modifier(Modifier::UNDERLINED),
            quote: Style::default()
                .fg(th.muted)
                .bg(bg)
                .add_modifier(Modifier::ITALIC),
            border: Style::default().fg(th.border).bg(bg),
            syn_keyword: Style::default().fg(th.syn_keyword).bg(bg),
            syn_string: Style::default().fg(th.syn_string).bg(bg),
            syn_number: Style::default().fg(th.syn_number).bg(bg),
        }
    }
}

/// The visible columns occupied by one link on one rendered row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRange {
    pub start: usize,
    pub end: usize,
    pub target: String,
}

pub struct RenderedRow {
    pub spans: Vec<Span<'static>>,
    pub links: Vec<LinkRange>,
}

#[derive(Debug, Clone)]
struct RichSpan {
    span: Span<'static>,
    target: Option<Arc<str>>,
}

impl RichSpan {
    fn styled(content: impl Into<std::borrow::Cow<'static, str>>, style: Style) -> Self {
        Self {
            span: Span::styled(content, style),
            target: None,
        }
    }

    fn linked(
        content: impl Into<std::borrow::Cow<'static, str>>,
        style: Style,
        target: String,
    ) -> Self {
        Self {
            span: Span::styled(content, style),
            target: Some(Arc::from(target)),
        }
    }
}

impl Deref for RichSpan {
    type Target = Span<'static>;
    fn deref(&self) -> &Self::Target {
        &self.span
    }
}

impl DerefMut for RichSpan {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.span
    }
}

/// Render markdown `src` into wrapped rows of spans, each ≤ `width` columns.
pub fn render(src: &str, width: usize, md: MdStyle) -> Vec<Vec<Span<'static>>> {
    render_with_links(src, width, md)
        .into_iter()
        .map(|row| row.spans)
        .collect()
}

pub fn render_with_links(src: &str, width: usize, md: MdStyle) -> Vec<RenderedRow> {
    render_rich(src, width, md)
        .into_iter()
        .map(|row| {
            let mut spans = Vec::with_capacity(row.len());
            let mut links: Vec<LinkRange> = Vec::new();
            let mut column = 0;
            for rich in row {
                let end = column + unicode_width::UnicodeWidthStr::width(rich.content.as_ref());
                if let Some(target) = &rich.target
                    && end > column
                {
                    if let Some(last) = links.last_mut()
                        && last.end == column
                        && last.target == target.as_ref()
                    {
                        last.end = end;
                    } else {
                        links.push(LinkRange {
                            start: column,
                            end,
                            target: target.to_string(),
                        });
                    }
                }
                spans.push(rich.span);
                column = end;
            }
            RenderedRow { spans, links }
        })
        .collect()
}

fn render_rich(src: &str, width: usize, md: MdStyle) -> Vec<Vec<RichSpan>> {
    let mut rows = Vec::new();
    let mut para: Vec<&str> = Vec::new();

    let flush_para = |para: &mut Vec<&str>, rows: &mut Vec<Vec<RichSpan>>| {
        if para.is_empty() {
            return;
        }
        let joined = para.join(" ");
        para.clear();
        rows.extend(wrap_spans(parse_inline(&joined, md), width));
    };

    // Indexed rather than `for`, because a table is only a table once the
    // *next* line is seen: a row of pipes on its own is just text that happens
    // to contain pipes, and rendering it as a table would mangle it.
    let lines: Vec<&str> = src.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let raw = lines[i];
        i += 1;
        let line = raw.trim_end();
        if let Some(rest) = line.trim_start().strip_prefix("```") {
            flush_para(&mut para, &mut rows);
            let lang = rest.trim();
            let mut block_lines = Vec::new();
            let mut closed = false;
            while i < lines.len() {
                let raw_code = lines[i].trim_end();
                i += 1;
                if raw_code.trim_start().starts_with("```") {
                    closed = true;
                    break;
                }
                block_lines.push(raw_code);
            }
            rows.extend(render_code_block(lang, &block_lines, closed, width, md));
            continue;
        }
        if line.trim().is_empty() {
            flush_para(&mut para, &mut rows);
            rows.push(vec![RichSpan::styled(" ", md.text)]);
            continue;
        }
        if let Some(head) = table_row(line)
            && let Some(align) = lines.get(i).and_then(|l| table_separator(l))
            && align.len() == head.len()
        {
            flush_para(&mut para, &mut rows);
            i += 1; // the separator is consumed, not rendered
            let mut body = Vec::new();
            while let Some(cells) = lines.get(i).and_then(|l| table_row(l)) {
                body.push(cells);
                i += 1;
            }
            rows.extend(render_table(&head, &align, &body, width, md));
            continue;
        }
        if let Some(rest) = heading(line) {
            flush_para(&mut para, &mut rows);
            rows.extend(wrap_spans(parse_inline(rest, md_heading(md)), width));
            continue;
        }
        if let Some((mark, rest)) = list_item(line) {
            flush_para(&mut para, &mut rows);
            let mut spans = vec![RichSpan::styled(format!("{mark} "), md.list)];
            spans.extend(parse_inline(rest, md));
            rows.extend(wrap_spans(spans, width));
            continue;
        }
        if let Some(rest) = line.strip_prefix("> ") {
            flush_para(&mut para, &mut rows);
            let mut spans = vec![RichSpan::styled("│ ", md.quote)];
            spans.extend(parse_inline(rest, md_quote(md)));
            rows.extend(wrap_spans(spans, width));
            continue;
        }
        para.push(line.trim());
    }
    flush_para(&mut para, &mut rows);
    if rows.is_empty() {
        rows.push(vec![RichSpan::styled(" ", md.text)]);
    }
    rows
}

fn md_heading(md: MdStyle) -> MdStyle {
    let mut h = md;
    h.text = md.heading;
    h.bold = md.heading;
    h
}

fn md_quote(md: MdStyle) -> MdStyle {
    let mut q = md;
    q.text = md.quote;
    q
}

fn heading(line: &str) -> Option<&str> {
    let t = line.trim_start();
    let hashes = t.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        t.get(hashes..)?.strip_prefix(' ')
    } else {
        None
    }
}

fn list_item(line: &str) -> Option<(&str, &str)> {
    let t = line.trim_start();
    for mark in ["- ", "* ", "• "] {
        if let Some(rest) = t.strip_prefix(mark) {
            return Some(("•", rest));
        }
    }
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0
        && t.as_bytes().get(digits) == Some(&b'.')
        && t.as_bytes().get(digits + 1) == Some(&b' ')
    {
        return Some(("•", &t[digits + 2..]));
    }
    None
}

/// Which way a column's cells lean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Center,
    Right,
}

/// Split a table row into cells, or `None` if the line is not one.
///
/// Requires a leading `|`: without that, any sentence containing two pipes
/// would become a one-row table and be reflowed beyond recognition.
fn table_row(line: &str) -> Option<Vec<String>> {
    let t = line.trim();
    let inner = t.strip_prefix('|')?;
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let cells: Vec<String> = inner.split('|').map(|c| c.trim().to_string()).collect();
    (!cells.is_empty()).then_some(cells)
}

/// Parse the `|---|:--:|` line that makes the row above it a header.
fn table_separator(line: &str) -> Option<Vec<Align>> {
    let cells = table_row(line)?;
    let mut out = Vec::with_capacity(cells.len());
    for c in &cells {
        let body = c.trim_matches(':');
        // At least one dash: `|:|` is a header row that happens to be empty,
        // not a separator, and treating it as one swallows the row.
        if body.is_empty() || !body.bytes().all(|b| b == b'-') {
            return None;
        }
        out.push(match (c.starts_with(':'), c.ends_with(':')) {
            (true, true) => Align::Center,
            (false, true) => Align::Right,
            _ => Align::Left,
        });
    }
    Some(out)
}

/// Column widths that fit `avail`, starting from what the content wants.
///
/// Widening a narrow column to fill the pane is deliberately **not** done:
/// `| 方向 | 说明 |` with a paragraph in the second cell is the common case,
/// and stretching the first to half the pane would push the second off it.
fn column_widths(want: &[usize], avail: usize) -> Vec<usize> {
    const MIN: usize = 3;
    let mut w = want.to_vec();
    // Shrink the widest column first, repeatedly: taking the space from the
    // widest loses the least information per column narrowed, and taking it
    // from a narrow one can push it under the minimum immediately.
    while w.iter().sum::<usize>() > avail {
        let Some(i) = (0..w.len()).max_by_key(|&i| w[i]) else {
            break;
        };
        if w[i] <= MIN {
            break;
        }
        w[i] -= 1;
    }
    w
}

/// 一格文字**可见**占几列。
///
/// 表格里的一格是正文：`**BUSL 1.1**` 上屏是加粗的 `BUSL 1.1`，那两个星号是标记，
/// 不占列。宽度按可见文字算，否则列会被标记撑宽、右边框被推出屏幕——而屏幕上的字
/// 明明没那么多。
fn visible_width(text: &str, md: MdStyle) -> usize {
    parse_inline(text, md)
        .iter()
        .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
        .sum()
}

/// 把一格切成"不许再劈开"的单元：一个词，或者一整段行内代码。
///
/// 行内代码里可以有空格（`` `git commit` ``），按空格切就会把它拆成两截、样式也
/// 断在半路；整段当一个单元，它才要么整段在这行、要么整个挪到下一行。
fn cell_tokens(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        // A Markdown link is one token even when its label contains spaces.
        // Splitting `[Example Docs](...)` at the space used to print the raw
        // markup in narrow table cells and lose the destination entirely.
        if rest.starts_with('[')
            && let Some(label_end) = rest.find("](")
            && let Some(url_end) = rest[label_end + 2..].find(')')
        {
            let end = label_end + 2 + url_end + 1;
            out.push(&rest[..end]);
            rest = rest[end..].trim_start();
            continue;
        }
        if let Some(body) = rest.strip_prefix('`')
            && let Some(end) = body.find('`')
        {
            out.push(&rest[..end + 2]); // 含首尾两个反引号
            rest = body[end + 1..].trim_start();
            continue;
        }
        // 没配对的（模型漏了收尾反引号）不是代码，按普通词切：它会作为一个词整体
        // 参与折行，反引号原样留在屏上——段落那边（`parse_inline`）就是这么处理的，
        // 两条路径不能各说各话。
        // 唯一的例外是它恰好落在词的末尾（`` `RSALv2``）：那就是普通字符。
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        out.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    out
}

/// 看**可见宽度**要不要换行（`wrap_spans` 之后才知道每行多宽，但它已经切好行了，
/// 这里换成按单元自己算）。
fn unit_width(spans: &[RichSpan]) -> usize {
    spans
        .iter()
        .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
        .sum()
}

/// 折行 + 行内样式：一格最终要画的 spans。
///
/// 样式是**逐单元**解析的，不是整格解析后再切：标记（`**`、`` ` ``）的可见宽度是
/// 零，整格解析出来的 spans 已经丢了"这里原来是 `**`"的信息，再想按宽度裁开就只
/// 能在 span 中间下刀——切出来的半截样式比不渲染更难解释。逐单元解析则天然对齐：
/// 每个单元自己就是完整的行内片段。
fn cell_lines_styled(text: &str, width: usize, md: MdStyle) -> Vec<Vec<RichSpan>> {
    let mut rows: Vec<Vec<RichSpan>> = Vec::new();
    let mut row: Vec<RichSpan> = Vec::new();
    let mut used = 0usize;
    for token in cell_tokens(text) {
        // 一个单元比整列还宽（URL、长标识符）时才硬断：不断它就顶出去，
        // 把后面每一列都推歪。
        let token_spans = parse_inline(token, md);
        if unit_width(&token_spans) > width {
            if !row.is_empty() {
                rows.push(std::mem::take(&mut row));
            }
            let mut wrapped = wrap_spans(token_spans, width);
            row = wrapped.pop().unwrap_or_default();
            rows.extend(wrapped);
            used = unit_width(&row);
            continue;
        }
        let tw = unit_width(&token_spans);
        if used > 0 && used + 1 + tw > width {
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
        if used > 0 {
            push_styled(&mut row, RichSpan::styled(" ", md.text));
            used += 1;
        }
        for s in token_spans {
            push_styled(&mut row, s);
        }
        used += tw;
    }
    if !row.is_empty() {
        rows.push(row);
    }
    if rows.is_empty() {
        rows.push(Vec::new());
    }
    rows
}

/// 相邻同样式合并成一个 span，别让一帧里多出几百个碎片。
fn push_styled(row: &mut Vec<RichSpan>, span: RichSpan) {
    if let Some(last) = row.last_mut()
        && last.style == span.style
        && last.target == span.target
    {
        last.content.to_mut().push_str(&span.content);
        return;
    }
    row.push(span);
}

/// 一个格子的对齐补白，整段带样式。
///
/// 单元格的内容是**一串 spans**（行内代码、加粗），不是一个字符串：补白要接在
/// 那串 spans 两端，而不是先把它们拍平成文本——拍平就没有样式了。
fn pad_cell(spans: Vec<RichSpan>, width: usize, align: Align, md: MdStyle) -> Vec<RichSpan> {
    let used: usize = spans
        .iter()
        .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    let slack = width.saturating_sub(used);
    let (left, right) = match align {
        Align::Left => (0, slack),
        Align::Right => (slack, 0),
        Align::Center => (slack / 2, slack - slack / 2),
    };
    let mut out = Vec::with_capacity(spans.len() + 2);
    if left > 0 {
        out.push(RichSpan::styled(" ".repeat(left), md.text));
    }
    out.extend(spans);
    if right > 0 {
        out.push(RichSpan::styled(" ".repeat(right), md.text));
    }
    out
}

/// Render a parsed table as a box-drawn grid.
///
/// Box drawing rather than columns of padded text: without a rule between them,
/// a wrapped cell and the cell below it read as one block, and the reader
/// cannot tell which row they are on.
fn render_table(
    head: &[String],
    align: &[Align],
    body: &[Vec<String>],
    width: usize,
    md: MdStyle,
) -> Vec<Vec<RichSpan>> {
    let cols = head.len();
    // Every column costs a `│`, two spaces of padding and a border cell; the
    // frame adds one more `│` at each end.
    let overhead = cols * 3 + 1;
    if width <= overhead + cols {
        // Too narrow to be a table at all. Falling back to the pipe text would
        // be worse than useless — it is exactly what the reader could not read
        // — so the rows are stacked one cell per line instead.
        let mut out = Vec::new();
        for row in std::iter::once(head).chain(body.iter().map(|r| r.as_slice())) {
            for c in row {
                out.extend(wrap_spans(parse_inline(c, md), width));
            }
        }
        return out;
    }
    let avail = width - overhead;

    // 宽度按**可见**文字算：单元格里的行内标记不占列（见 `visible_width`）。
    let head_md = md_bold(md);
    let mut want: Vec<usize> = (0..cols)
        .map(|i| {
            std::iter::once(&head[i])
                .chain(body.iter().filter_map(|r| r.get(i)))
                .map(|c| visible_width(c, md))
                .max()
                .unwrap_or(0)
        })
        .collect();
    // A long single word still needs the room, or it is cut mid-token.
    for (i, cell) in head.iter().enumerate() {
        want[i] = want[i].max(cell.split_whitespace().map(|w| w.len()).max().unwrap_or(0));
    }
    let widths = column_widths(&want, avail);

    let rule = |left: char, mid: char, right: char| -> Vec<RichSpan> {
        let mut s = String::new();
        s.push(left);
        for (i, w) in widths.iter().enumerate() {
            s.push_str(&"─".repeat(w + 2));
            s.push(if i + 1 == cols { right } else { mid });
        }
        vec![RichSpan::styled(s, md.list)]
    };

    let mut out = vec![rule('┌', '┬', '┐')];
    let push_row = |cells: &[String], out: &mut Vec<Vec<RichSpan>>, md: MdStyle| {
        let wrapped: Vec<Vec<Vec<RichSpan>>> = (0..cols)
            .map(|i| {
                cell_lines_styled(
                    cells.get(i).map(String::as_str).unwrap_or(""),
                    widths[i],
                    md,
                )
            })
            .collect();
        let h = wrapped.iter().map(Vec::len).max().unwrap_or(1);
        for r in 0..h {
            let mut spans = vec![RichSpan::styled("│".to_string(), md.list)];
            for (i, lines) in wrapped.iter().enumerate() {
                spans.push(RichSpan::styled(" ".to_string(), md.text));
                let line = lines.get(r).cloned().unwrap_or_default();
                spans.extend(pad_cell(line, widths[i], align[i], md));
                spans.push(RichSpan::styled(" ".to_string(), md.text));
                spans.push(RichSpan::styled("│".to_string(), md.list));
            }
            out.push(spans);
        }
    };
    push_row(head, &mut out, head_md);
    out.push(rule('├', '┼', '┤'));
    for row in body {
        push_row(row, &mut out, md);
    }
    out.push(rule('└', '┴', '┘'));
    out
}

fn md_bold(md: MdStyle) -> MdStyle {
    let mut b = md;
    b.text = md.bold;
    b
}

/// 这一串 `_` 到底算不算强调标记。
///
/// CommonMark：**词内的下划线不是强调**（`*` 不受这条限制）。`some_ident`、
/// `GOAL_STATUS:` 里的 `_` 前面就是字母，那是标识符的一部分——把它当标记吃掉，
/// 屏幕上就成了 `someident`，等于篡改正在给人看的代码。
///
/// 两条都要：左边是词的开头（或另一个标记之后），**或者**我们正开着一层同名的强调
/// （那它就是那个合上的标记）。少了后半条，`_x_` 的合下划线认不出来，一行都会斜下去；
/// 少了前半条，`snake_case_` 这种词尾多打的下划线会把后面整行变成斜体——而它前面
/// 根本没有开着的强调。
fn underscore_is_marker(chars: &[char], i: usize, inside: bool) -> bool {
    let opens = !i.checked_sub(1).is_some_and(|j| chars[j].is_alphanumeric());
    opens || inside
}

fn parse_inline(src: &str, md: MdStyle) -> Vec<RichSpan> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut buf = String::new();
    let mut bold = false;
    let mut italic = false;
    let mut strike = false;

    let flush =
        |buf: &mut String, out: &mut Vec<RichSpan>, bold: bool, italic: bool, strike: bool| {
            if buf.is_empty() {
                return;
            }
            let mut st = md.text;
            if bold {
                st = md.bold;
            }
            if italic {
                st = st.add_modifier(Modifier::ITALIC);
            }
            if strike {
                st = md.strike;
            }
            out.push(RichSpan::styled(std::mem::take(buf), st));
        };

    while i < chars.len() {
        let c = chars[i];
        // 反引号要**成对**才是行内代码。缺收尾那个（模型抄许可证名时常写成
        // `` `RSALv2``）就按字面留着：早先这里找不到收尾符也照样吞掉反引号、
        // 后面整段染成代码色——屏幕上于是出现一个屏幕上根本没写过的代码样式，
        // 而那个反引号人间蒸发了。宁可留一个不好看的反引号，也不能改字。
        let closes =
            |from: usize| -> Option<usize> { (from..chars.len()).find(|&j| chars[j] == '`') };
        if c == '`' {
            if let Some(end) = closes(i + 1) {
                flush(&mut buf, &mut out, bold, italic, strike);
                let code: String = chars[i + 1..end].iter().collect();
                out.push(RichSpan::styled(format!(" {code} "), md.code));
                i = end + 1;
                continue;
            }
            buf.push(c);
            i += 1;
            continue;
        }
        if c == '[' {
            if let Some((label, url, next)) = parse_link(&chars, i) {
                flush(&mut buf, &mut out, bold, italic, strike);
                if !url.is_empty() {
                    out.push(RichSpan::linked(label, md.link, url.clone()));
                    out.push(RichSpan::styled(" ", md.text));
                    out.push(RichSpan::linked(url.clone(), md.link, url));
                } else {
                    out.push(RichSpan::styled(label, md.text));
                }
                i = next;
                continue;
            }
        }
        if let Some((target, next)) = bare_link(&chars, i) {
            flush(&mut buf, &mut out, bold, italic, strike);
            out.push(RichSpan::linked(target.clone(), md.link, target));
            i = next;
            continue;
        }
        if chars[i..].starts_with(&['*', '*'])
            || (chars[i..].starts_with(&['_', '_']) && underscore_is_marker(&chars, i, bold))
        {
            flush(&mut buf, &mut out, bold, italic, strike);
            bold = !bold;
            i += 2;
            continue;
        }
        if c == '*' || (c == '_' && underscore_is_marker(&chars, i, italic)) {
            flush(&mut buf, &mut out, bold, italic, strike);
            italic = !italic;
            i += 1;
            continue;
        }
        if chars[i..].starts_with(&['~', '~']) {
            flush(&mut buf, &mut out, bold, italic, strike);
            strike = !strike;
            i += 2;
            continue;
        }
        // 一串下划线要**整体**定性：先吃前一个、再单独判后一个的话，后者会看到"前面是
        // 下划线（不是字母）"而把自己当成分隔符——同一串里前半个是字符、后半个是标记，
        // 说不通（`a__b` 早先就漏成一个 `_`）。
        if c == '_' {
            while i < chars.len() && chars[i] == '_' {
                buf.push(chars[i]);
                i += 1;
            }
            continue;
        }
        buf.push(c);
        i += 1;
    }
    flush(&mut buf, &mut out, bold, italic, strike);
    out
}

fn parse_link(chars: &[char], start: usize) -> Option<(String, String, usize)> {
    // [label](url)
    if chars.get(start) != Some(&'[') {
        return None;
    }
    let mut i = start + 1;
    let mut label = String::new();
    while i < chars.len() && chars[i] != ']' {
        label.push(chars[i]);
        i += 1;
    }
    if chars.get(i) != Some(&']') || chars.get(i + 1) != Some(&'(') {
        return None;
    }
    i += 2;
    let mut url = String::new();
    while i < chars.len() && chars[i] != ')' {
        url.push(chars[i]);
        i += 1;
    }
    if chars.get(i) != Some(&')') {
        return None;
    }
    let url = url.trim();
    let url = url
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(url);
    Some((label, url.to_string(), i + 1))
}

fn bare_link(chars: &[char], start: usize) -> Option<(String, usize)> {
    if start > 0 && !chars[start - 1].is_whitespace() && !"(<[".contains(chars[start - 1]) {
        return None;
    }
    let rest = &chars[start..];
    let is_link = rest.starts_with(&['h', 't', 't', 'p', 's', ':', '/', '/'])
        || rest.starts_with(&['h', 't', 't', 'p', ':', '/', '/'])
        || rest.starts_with(&['f', 'i', 'l', 'e', ':', '/', '/'])
        || rest.starts_with(&['m', 'a', 'i', 'l', 't', 'o', ':'])
        || rest.starts_with(&['.', '/'])
        || rest.starts_with(&['.', '.', '/'])
        || rest.starts_with(&['~', '/'])
        || (rest.first() == Some(&'/') && rest.len() > 1 && rest[1] != '/');
    if !is_link {
        return None;
    }
    let mut end = start;
    while end < chars.len()
        && !chars[end].is_whitespace()
        && !"<>\"'`，。；！？,;".contains(chars[end])
    {
        end += 1;
    }
    while end > start && ",.;:!?)]}，。；：！？".contains(chars[end - 1]) {
        end -= 1;
    }
    if end <= start + 2 {
        return None;
    }
    Some((chars[start..end].iter().collect(), end))
}

fn wrap_spans(spans: Vec<RichSpan>, width: usize) -> Vec<Vec<RichSpan>> {
    if width == 0 {
        return vec![spans];
    }
    let mut rows = Vec::new();
    let mut row: Vec<RichSpan> = Vec::new();
    let mut w = 0usize;
    for span in spans {
        let style = span.style;
        let target = span.target.clone();
        for ch in span.content.chars() {
            let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
            if w + cw > width && w > 0 {
                rows.push(std::mem::take(&mut row));
                w = 0;
            }
            if let Some(last) = row.last_mut()
                && last.style == style
                && last.target == target
            {
                last.content.to_mut().push(ch);
            } else {
                row.push(RichSpan {
                    span: Span::styled(ch.to_string(), style),
                    target: target.clone(),
                });
            }
            w += cw;
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    if rows.is_empty() {
        rows.push(Vec::new());
    }
    rows
}

/// Render a fenced code block inside a closed, width-fitted rounded frame
/// (`╭───╮` / `│  1 ... │` / `╰───╯`) where wrapped continuation rows stay
/// aligned inside the gutter and right border.
fn render_code_block(
    lang: &str,
    code_lines: &[&str],
    closed: bool,
    width: usize,
    md: MdStyle,
) -> Vec<Vec<RichSpan>> {
    let should_highlight = !lang.is_empty()
        && !matches!(
            lang.to_ascii_lowercase().as_str(),
            "text" | "txt" | "plain" | "plaintext" | "log" | "out" | "output"
        );
    let num_w = code_lines.len().max(1).to_string().len().max(2);
    // Left gutter: `│ ` (2) + `{no:>num_w}` + ` ` (1). Right border: ` │` (2).
    let gutter_w = 2 + num_w + 1;
    let right_w = 2usize;
    let max_inner = width.saturating_sub(gutter_w + right_w).max(1);

    // Pre-wrap every logical code line inside `max_inner` so we know the exact
    // visual width of the widest row before drawing the closed frame.
    let mut wrapped: Vec<(Option<usize>, Vec<RichSpan>, usize)> = Vec::new();
    let mut max_row_w = 0usize;
    for (idx, &raw_line) in code_lines.iter().enumerate() {
        let line_no = idx + 1;
        let spans = if raw_line.is_empty() {
            vec![RichSpan::styled(" ", md.code_block)]
        } else if should_highlight {
            highlight_code_line(raw_line, md)
        } else {
            vec![RichSpan::styled(raw_line.to_string(), md.code_block)]
        };
        let parts = wrap_spans(spans, max_inner);
        for (sub_idx, part) in parts.into_iter().enumerate() {
            let row_w: usize = part
                .iter()
                .map(|s| unicode_width::UnicodeWidthStr::width(s.span.content.as_ref()))
                .sum();
            max_row_w = max_row_w.max(row_w);
            wrapped.push((if sub_idx == 0 { Some(line_no) } else { None }, part, row_w));
        }
    }

    let lang_w = unicode_width::UnicodeWidthStr::width(lang);
    let min_box_w = if lang.is_empty() {
        24usize
    } else {
        // `╭─ <lang> ─╮` = 3 + lang_w + 2 + 1
        (lang_w + 6).max(24)
    };
    let box_w = (gutter_w + max_row_w + right_w)
        .max(min_box_w)
        .min(width.max(gutter_w + right_w + 1));
    let inner_w = box_w.saturating_sub(gutter_w + right_w);

    let mut out = Vec::with_capacity(wrapped.len() + 2);

    // Top border: `╭─ lang ───╮` or `╭─────────╮`
    let top_row = if lang.is_empty() {
        vec![RichSpan::styled(
            format!("╭{}╮", "─".repeat(box_w.saturating_sub(2))),
            md.border,
        )]
    } else if box_w >= lang_w + 6 {
        let dashes = box_w - lang_w - 5;
        vec![
            RichSpan::styled("╭─ ", md.border),
            RichSpan::styled(lang.to_string(), md.list.add_modifier(Modifier::BOLD)),
            RichSpan::styled(format!(" {}╮", "─".repeat(dashes)), md.border),
        ]
    } else {
        vec![RichSpan::styled(
            format!("╭{}╮", "─".repeat(box_w.saturating_sub(2))),
            md.border,
        )]
    };
    out.push(top_row);

    // Body rows with aligned line numbers, hanging continuation gutter, and closed right border.
    let blank_num = " ".repeat(num_w + 1);
    let pad_style = md.code_block;
    let gutter_style = md.quote.bg(md.code_block.bg.unwrap_or(Color::Reset));
    for (line_no, part, row_w) in wrapped {
        let mut row = Vec::with_capacity(part.len() + 4);
        row.push(RichSpan::styled("│ ", md.border));
        match line_no {
            Some(n) => row.push(RichSpan::styled(format!("{n:>num_w$} "), gutter_style)),
            None => row.push(RichSpan::styled(blank_num.clone(), gutter_style)),
        }
        row.extend(part);
        let pad = inner_w.saturating_sub(row_w);
        if pad > 0 {
            row.push(RichSpan::styled(" ".repeat(pad), pad_style));
        }
        row.push(RichSpan::styled(" │", md.border));
        out.push(row);
    }

    // Bottom border: `╰─────────╯` (omitted while still streaming an unclosed fence).
    if closed {
        out.push(vec![RichSpan::styled(
            format!("╰{}╯", "─".repeat(box_w.saturating_sub(2))),
            md.border,
        )]);
    }

    out
}

/// Lightweight single-pass syntax highlighter for Markdown fenced code blocks.
///
/// Reuses `MdStyle` colors (zero external crates) to distinguish line comments,
/// quoted strings, numbers, and common programming keywords from plain code.
fn highlight_code_line(line: &str, md: MdStyle) -> Vec<RichSpan> {
    if line.trim().is_empty() {
        return vec![RichSpan::styled(" ", md.code_block)];
    }
    let bg = md.code_block.bg.unwrap_or(Color::Reset);
    let kw_style = md.syn_keyword.bg(bg);
    let comment_style = md.quote.bg(bg);
    let str_style = md.syn_string.bg(bg);
    let num_style = md.syn_number.bg(bg);

    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut plain_start = 0usize;

    let flush_plain = |out: &mut Vec<RichSpan>, start: usize, end: usize| {
        if end > start {
            out.push(RichSpan::styled(
                line[start..end].to_string(),
                md.code_block,
            ));
        }
    };

    while i < bytes.len() {
        let rest = &line[i..];
        // Line comment (`//` or `#` outside strings).
        if rest.starts_with("//") || (rest.starts_with('#') && !rest.starts_with("#[")) {
            flush_plain(&mut out, plain_start, i);
            out.push(RichSpan::styled(rest.to_string(), comment_style));
            out.push(RichSpan::styled(" ", md.code_block));
            return out;
        }
        // Quoted string literal.
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let mut j = i + 1;
            let mut esc = false;
            while j < bytes.len() {
                if esc {
                    esc = false;
                } else if bytes[j] == b'\\' {
                    esc = true;
                } else if bytes[j] == quote {
                    j += 1;
                    break;
                }
                j += 1;
            }
            flush_plain(&mut out, plain_start, i);
            out.push(RichSpan::styled(line[i..j].to_string(), str_style));
            i = j;
            plain_start = j;
            continue;
        }
        // Identifier or keyword.
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let mut j = i + 1;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let word = &line[i..j];
            if is_code_keyword(word) {
                flush_plain(&mut out, plain_start, i);
                out.push(RichSpan::styled(word.to_string(), kw_style));
                plain_start = j;
            }
            i = j;
            continue;
        }
        // Numeric literal.
        if bytes[i].is_ascii_digit()
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let mut j = i + 1;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'.' || bytes[j] == b'_')
            {
                j += 1;
            }
            flush_plain(&mut out, plain_start, i);
            out.push(RichSpan::styled(line[i..j].to_string(), num_style));
            i = j;
            plain_start = j;
            continue;
        }
        let ch_len = rest.chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }
    flush_plain(&mut out, plain_start, bytes.len());
    out
}

fn is_code_keyword(w: &str) -> bool {
    matches!(
        w,
        "fn" | "let"
            | "mut"
            | "pub"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "use"
            | "mod"
            | "match"
            | "if"
            | "else"
            | "for"
            | "while"
            | "loop"
            | "return"
            | "async"
            | "await"
            | "const"
            | "static"
            | "type"
            | "where"
            | "Self"
            | "self"
            | "true"
            | "false"
            | "def"
            | "class"
            | "import"
            | "from"
            | "func"
            | "package"
            | "go"
            | "defer"
            | "select"
            | "function"
            | "export"
            | "interface"
            | "try"
            | "catch"
            | "throw"
            | "new"
            | "null"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;

    fn md() -> MdStyle {
        let reply_surface = Color::Rgb(20, 34, 30);
        MdStyle::new(
            Theme::NIGHT,
            Theme::NIGHT.text,
            reply_surface,
            Theme::NIGHT.assistant_bar,
        )
    }

    #[test]
    fn the_accents_follow_the_block_not_the_app() {
        // These used to be read straight off the theme, which was invisible
        // while every block was purple. The first block to change colour would
        // have carried the old one's headings, bullets and code tint — a green
        // reply with purple headings is not a palette, it is two widgets
        // spliced together.
        let th = Theme::NIGHT;
        let reply_surface = Color::Rgb(20, 34, 30);
        let user_surface = Color::Rgb(42, 28, 52);
        let reply = MdStyle::new(th, th.text, reply_surface, th.assistant_bar);
        let user = MdStyle::new(th, th.text, user_surface, th.accent);

        assert_eq!(reply.heading.fg, Some(th.assistant_bar));
        assert_eq!(reply.list.fg, Some(th.assistant_bar));
        assert_eq!(user.heading.fg, Some(th.accent));
        assert_ne!(
            reply.heading.fg, user.heading.fg,
            "each block keeps its own accent"
        );

        // Code sits on a tint of **its own** surface. A fixed colour would be a
        // purple rectangle inside a green reply, which is the failure this
        // whole test exists to catch.
        assert_eq!(
            reply.code_block.bg,
            Some(mix(reply_surface, th.assistant_bar, 0.16))
        );
        let Some(Color::Rgb(r, g, b)) = reply.code_block.bg else {
            panic!("expected rgb")
        };
        assert!(
            g > r && g > b,
            "the reply's code block must be green-tinted, got {r},{g},{b}"
        );
    }

    #[test]
    fn mix_interpolates_and_refuses_to_guess() {
        let (a, b) = (Color::Rgb(0, 0, 0), Color::Rgb(100, 200, 50));
        assert_eq!(mix(a, b, 0.0), a);
        assert_eq!(mix(a, b, 1.0), b);
        assert_eq!(mix(a, b, 0.5), Color::Rgb(50, 100, 25));
        // A terminal-indexed colour has no numeric value to interpolate, and
        // inventing one would produce a heading colour nobody can read.
        assert_eq!(mix(Color::Red, b, 0.5), Color::Red);
    }

    fn lines_of(src: &str, width: usize) -> Vec<String> {
        render(src, width, md())
            .iter()
            .map(|r| plain(std::slice::from_ref(r)))
            .collect()
    }

    fn dwidth(s: &str) -> usize {
        unicode_width::UnicodeWidthStr::width(s)
    }

    #[test]
    fn a_table_renders_as_a_closed_box_that_fits_the_width() {
        // Three widths, because the box has to survive its own content: narrow
        // enough to force wrapping, wide enough not to, and in between. A grid
        // that overflows its width shears — every later column shifts and the
        // right border walks off the edge.
        let src = "| 方向 | 具体能做什么 |\n|---|---|\n| MQL | 写 EA / 指标 / 脚本，编译调试 |\n| 回测 | 跑历史回测 |\n";
        for w in [24usize, 40, 78] {
            let lines = lines_of(src, w);
            assert!(lines[0].starts_with('┌'), "w={w}: {}", lines[0]);
            assert!(
                lines.last().unwrap().starts_with('└'),
                "w={w}: {}",
                lines.last().unwrap()
            );
            assert!(
                lines.iter().any(|l| l.starts_with('├')),
                "w={w} has no header rule"
            );
            let first = dwidth(&lines[0]);
            for (i, l) in lines.iter().enumerate() {
                assert!(dwidth(l) <= w, "w={w} row {i} overflows {w}: {l}");
                assert_eq!(dwidth(l), first, "w={w} row {i} is a different width: {l}");
            }
        }
    }

    #[test]
    fn a_row_of_pipes_without_a_separator_is_not_a_table() {
        // The separator is the whole signal. Treating any pipe-containing line
        // as a table reflows ordinary prose — a shell pipeline, a bitwise or —
        // into a grid, which is worse than not supporting tables at all.
        let lines = lines_of("a | b is a pipeline\nand | this too\n", 60);
        assert!(lines.iter().all(|l| !l.starts_with('┌')), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("a | b is a pipeline")),
            "{lines:?}"
        );
    }

    #[test]
    fn a_table_too_narrow_to_box_falls_back_to_stacked_cells() {
        // Below the width where even the borders fit there is no grid to draw.
        // Emitting one anyway would overflow; emitting the raw pipes would be
        // the unreadable thing tables exist to fix.
        let src = "| alpha | beta |\n|---|---|\n| 1 | 2 |\n";
        let lines = lines_of(src, 6);
        assert!(lines.iter().all(|l| !l.starts_with('┌')), "{lines:?}");
        assert!(lines.iter().all(|l| dwidth(l) <= 6), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("alpha")),
            "content must survive: {lines:?}"
        );
    }

    #[test]
    fn a_column_leans_where_the_separator_says() {
        // `:---:` and `---:` are the only alignment syntax markdown has, and
        // ignoring them is not a cosmetic loss: a column of numbers that is not
        // right-aligned cannot be compared by eye, which is most of what a
        // table is for.
        // 量**最终那一段 spans**：单元格现在带着行内样式，补白是接在 spans 两端的，
        // 不再是一个字符串拼接（见 `pad_cell`）。
        let pad = |s: &str, width: usize, align: Align| -> String {
            pad_cell(
                vec![RichSpan::styled(s.to_string(), md().text)],
                width,
                align,
                md(),
            )
            .iter()
            .map(|sp| sp.content.as_ref())
            .collect()
        };
        assert_eq!(pad("a", 5, Align::Left), "a    ");
        assert_eq!(pad("a", 5, Align::Right), "    a");
        assert_eq!(pad("a", 5, Align::Center), "  a  ");
        // Odd slack goes right. Consistent, so a column of centred cells lines
        // up with itself instead of alternating by one.
        assert_eq!(pad("a", 4, Align::Center), " a  ");
        // A cell wider than its column is left alone rather than truncated —
        // `column_widths` is what makes that unreachable, and silently eating
        // text here would hide the day it stops being.
        assert_eq!(pad("abcdef", 3, Align::Right), "abcdef");

        assert_eq!(
            table_separator("|:---|---:|:--:|"),
            Some(vec![Align::Left, Align::Right, Align::Center])
        );
        // `|:|` has no dashes, so it is a header row that happens to be empty —
        // not a separator, and treating it as one swallows the row below.
        assert_eq!(table_separator("|:|"), None);
        assert_eq!(table_separator("no pipes here"), None);
    }

    #[test]
    fn right_aligned_cells_actually_reach_the_rendered_table() {
        // The unit above pins `pad_cell`; this pins that the parser's alignment
        // gets *to* it. A column of numbers must end against its border, all in
        // the same place.
        let lines = lines_of("| n |\n|---:|\n| 1 |\n| 100 |\n", 20);
        let body: Vec<&String> = lines
            .iter()
            .filter(|l| l.starts_with('│') && l.chars().any(|c| c.is_ascii_digit()))
            .collect();
        assert_eq!(body.len(), 2, "two body rows:\n{}", lines.join("\n"));
        for l in body {
            let bar = l.rfind('│').expect("a right border");
            let digit = l.rfind(|c: char| c.is_ascii_digit()).expect("a number");
            assert_eq!(
                digit + 2,
                bar,
                "the number must sit against the border: {l}"
            );
        }
    }

    #[test]
    fn inline_markers_inside_a_table_cell_are_rendered_not_printed() {
        // 表格里的单元格是**正文**，跟段落走同一套行内规则。早先这里是按纯文本塞进去的，
        // 于是 `**BUSL 1.1**` 原样把星号印出来——而模型写表格时用得最多的恰恰是加粗和
        // 行内代码，等于最常见的两种标记在表格里全废。
        let src = "| 协议 | 说明 |\n|---|---|\n| **BUSL 1.1** | 用 `GPL` 的写法 |\n";
        let rows = render(src, 64, md());
        let text = plain(&rows);

        assert!(!text.contains('*'), "星号不许出现在屏幕正文里:\n{text}");
        assert!(!text.contains('`'), "反引号同上:\n{text}");
        // 内容要留住。**不**断言 `"BUSL 1.1"` 是一整串：列宽由最宽的一格决定，
        // 窄终端上这一格会折行，那是对的行为，不是丢字。
        assert!(
            text.contains("BUSL") && text.contains("1.1"),
            "内容本身要留住:\n{text}"
        );

        // 去掉标记还不够——那一格必须是**加粗的那个样式**。只把星号吃掉，
        // 屏幕上就成了两段普通文字，仍然没渲染。
        let bold = md().bold;
        assert!(
            rows.iter()
                .flatten()
                .any(|s| s.content.contains("BUSL") && s.style == bold),
            "BUSL 要以 md.bold 出现:\n{rows:?}"
        );
        let code = md().code;
        assert!(
            rows.iter()
                .flatten()
                .any(|s| s.content.contains("GPL") && s.style == code),
            "GPL 要以 md.code 出现:\n{rows:?}"
        );

        // 标记不占列宽：宽度按**可见**文字算，不然列会被撑爆、边框被推出去。
        for l in &lines_of(src, 64) {
            assert!(dwidth(l) <= 64, "行超宽: {l}");
        }
    }

    #[test]
    fn an_unclosed_backtick_in_a_cell_stays_literal_text() {
        // 模型抄许可证名时常写成 `` `RSALv2``（漏掉收尾的那个反引号）。行内规则对
        // 未闭合的反引号本来就按字面处理（`parse_inline` 只在找到配对时才吃掉它），
        // 单元格这条路径也必须一致——否则那一格会变成代码样式，而屏幕上根本没写
        // 代码；更糟的是它会让补白错位，把边框推歪。
        // 这条钉的是**折行实现**：代码样式化过的那一格，可见宽度会算错。
        let src = "| a | b |\n|---|---|\n| `RSALv2 | 收尾 |\n";
        let lines = lines_of(src, 40);
        assert!(
            lines.iter().any(|l| l.contains("`RSALv2")),
            "未闭合的反引号要原样留着:\n{}",
            lines.join("\n")
        );
        let first = dwidth(&lines[0]);
        for l in &lines {
            assert_eq!(dwidth(l), first, "边框要齐:\n{}", lines.join("\n"));
        }
    }

    #[test]
    fn an_unpaired_backtick_is_literal_text_in_a_paragraph_too() {
        // 表格那条测试走的是单元格路径；行内规则的这条分支在**段落**里同样生效，
        // 两条路径共用 `parse_inline`。缺收尾反引号时：反引号留着、后面不染色。
        let rows = render("`RSALv2 是 Redis 的老协议\n", 60, md());
        let text = plain(&rows);
        assert!(text.contains("`RSALv2"), "反引号要留着，不能被吞:\n{text}");
        assert!(
            !rows.iter().flatten().any(|s| s.style == md().code),
            "没有配对就不是代码，不该有代码样式:\n{rows:?}"
        );
    }

    #[test]
    fn an_inline_code_span_is_one_unbreakable_unit() {
        // 行内代码里可以有空格（`` `git commit --amend` ``）。按空格切就会把它
        // 断成两截：上半行一个没配对的 `` `git ``、下半行一个孤零零的
        // `` share` `` ——两边既不是代码也不是正文。整段行内代码是一个单元。
        assert_eq!(
            cell_tokens("先跑 `git commit --amend` 再推"),
            vec!["先跑", "`git commit --amend`", "再推"]
        );
        // 没配对的反引号按普通词处理（`parse_inline` 也是这么定的）。
        assert_eq!(
            cell_tokens("`RSALv2 是 Redis"),
            vec!["`RSALv2", "是", "Redis"]
        );
    }

    fn plain(rows: &[Vec<Span<'static>>]) -> String {
        rows.iter()
            .map(|r| r.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn bold_and_inline_code_are_stripped_of_markers() {
        let rows = render("**hello** and `x`", 40, md());
        let s = plain(&rows);
        assert!(!s.contains("**"), "{s}");
        assert!(s.contains("hello"), "{s}");
        assert!(s.contains("x"), "{s}");
        let styles: Vec<_> = rows[0].iter().map(|sp| sp.style.add_modifier).collect();
        assert!(
            rows[0]
                .iter()
                .any(|sp| sp.style.add_modifier.contains(Modifier::BOLD)),
            "{styles:?}"
        );
    }

    #[test]
    fn an_underscore_inside_a_word_is_not_emphasis() {
        // 满屏都是 `some_ident`、`GOAL_STATUS:` 的地方把下划线吃掉，是在**篡改正在
        // 给人看的代码**：`a_b_c` 显示成 `abc`，读的人没法知道原来的标识符长什么样。
        // CommonMark 的规矩：词内的 `_` 不是强调（`*` 不受这条限制）。
        assert_eq!(lines_of("a_b_c", 60), vec!["a_b_c"]);
        assert_eq!(
            lines_of("some_ident 与 GOAL_STATUS: COMPLETE", 60),
            vec!["some_ident 与 GOAL_STATUS: COMPLETE"]
        );
        // 词尾多打一个下划线（`snake_case_`）同样不是强调的合：没有开，就无所谓合，
        // 更不能把后面整行变成斜体。
        assert_eq!(
            lines_of("snake_case_ 之后还是正体", 60),
            vec!["snake_case_ 之后还是正体"]
        );

        // 该是强调的地方照旧：词边界上的 `_x_` 仍然是斜体（标记本身不显示）
        let rows = render("_x_ 和 *y*", 60, md());
        assert_eq!(plain(&rows), "x 和 y");
        let italic = |sp: &Span<'static>| sp.style.add_modifier.contains(Modifier::ITALIC);
        assert!(
            rows[0].iter().any(italic),
            "`_x_` 仍然是斜体：{:?}",
            rows[0]
        );
        // 前半段斜体、后半段不斜体：不是"整行一起变了"
        assert!(
            rows[0]
                .iter()
                .filter(|sp| !sp.content.trim().is_empty())
                .any(|sp| !italic(sp)),
            "标记之外的部分不该被带上斜体：{:?}",
            rows[0]
        );

        // 双下划线那条路同样：`__粗__` 还是粗体，`a__b` 还是原样
        let rows = render("__b__ 与 a__b", 60, md());
        assert_eq!(plain(&rows), "b 与 a__b");
        assert!(
            rows[0]
                .iter()
                .any(|sp| sp.style.add_modifier.contains(Modifier::BOLD)),
            "__b__ 仍然是粗体：{:?}",
            rows[0]
        );
    }

    #[test]
    fn lists_and_headings_render() {
        let src = "# Title\n\n- one\n- two";
        let s = plain(&render(src, 40, md()));
        assert!(s.contains("Title"), "{s}");
        assert!(s.contains("•"), "{s}");
        assert!(s.contains("one"), "{s}");
        assert!(!s.contains("# Title"), "{s}");
    }

    #[test]
    fn fenced_code_keeps_body_and_drops_backticks() {
        let src = "```rust\nfn main() {}\n```";
        let s = plain(&render(src, 40, md()));
        assert!(s.contains("fn main() {}"), "{s}");
        assert!(!s.contains("```"), "{s}");
        assert!(s.contains("rust"), "{s}");
    }

    #[test]
    fn clickable_targets_survive_table_wrapping_and_keep_full_destinations() {
        let src = "| 资源 | 说明 |\n|---|---|\n| [文档](https://example.com/very/long/path) | 查看 |\n| [文件](./docs/guide.md) | 打开 |";
        let rows = render_with_links(src, 28, md());
        let links: Vec<_> = rows.iter().flat_map(|row| &row.links).collect();
        assert!(
            links
                .iter()
                .any(|link| link.target == "https://example.com/very/long/path")
        );
        assert!(links.iter().any(|link| link.target == "./docs/guide.md"));
        assert!(links.iter().all(|link| link.end > link.start));
        assert!(links.iter().all(|link| link.end <= 28));
    }

    #[test]
    fn bare_urls_are_clickable_but_code_is_not() {
        let src = "访问 https://example.com/long/path，或者 `https://not-a-link.test`\n```\nhttps://also-not-a-link.test\n```";
        let rows = render_with_links(src, 18, md());
        let targets: Vec<_> = rows
            .iter()
            .flat_map(|row| &row.links)
            .map(|link| link.target.as_str())
            .collect();
        assert!(targets.contains(&"https://example.com/long/path"));
        assert!(!targets.contains(&"https://not-a-link.test"));
        assert!(!targets.contains(&"https://also-not-a-link.test"));
    }

    #[test]
    fn file_links_accept_angle_destinations_and_plain_absolute_paths() {
        let rows = render_with_links(
            "[图纸](</tmp/project files/plan.pdf>) 和 /tmp/plan.pdf",
            60,
            md(),
        );
        let targets: Vec<_> = rows
            .iter()
            .flat_map(|row| &row.links)
            .map(|link| link.target.as_str())
            .collect();
        assert!(
            targets.contains(&"/tmp/project files/plan.pdf"),
            "{targets:?}"
        );
        assert!(targets.contains(&"/tmp/plan.pdf"), "{targets:?}");
    }

    #[test]
    fn table_link_labels_with_spaces_render_without_raw_markdown() {
        let src =
            "| 产品 | 说明 |\n|---|---|\n| [Example Docs](https://example.com/long/path) | 终端 |";
        let rows = render_with_links(src, 32, md());
        let visible = rows
            .iter()
            .flat_map(|row| &row.spans)
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(visible.contains("Example Docs"), "{visible}");
        assert!(!visible.contains("[Example"), "{visible}");
        assert!(
            rows.iter()
                .flat_map(|row| &row.links)
                .any(|link| link.target == "https://example.com/long/path")
        );
    }
}
