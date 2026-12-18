//! Keyboard-first preference picker; independent from permission decisions.
use crate::theme::Theme;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use modu_protocol::{QuestionAnswer, QuestionPrompt};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Clear, Paragraph},
};

#[derive(Debug, Clone)]
pub struct QuestionDialog {
    pub request_id: u64,
    pub prompt: QuestionPrompt,
    pub current: usize,
    focused: Vec<usize>,
    selected: Vec<Vec<usize>>,
    /// Typed answers of free-text questions (MCP elicitation fields).
    texts: Vec<String>,
    scroll: usize,
    manual_scroll: bool,
    pub error: Option<String>,
}

impl QuestionDialog {
    pub fn new(request_id: u64, prompt: QuestionPrompt) -> Result<Self, String> {
        if !(1..=3).contains(&prompt.questions.len())
            || prompt
                .questions
                .iter()
                .any(|q| !q.text && !(2..=9).contains(&q.options.len()))
        {
            return Err("Questions need 1–3 items and 2–9 options each".into());
        }
        let n = prompt.questions.len();
        Ok(Self {
            request_id,
            prompt,
            current: 0,
            focused: vec![0; n],
            selected: vec![Vec::new(); n],
            texts: vec![String::new(); n],
            scroll: 0,
            manual_scroll: false,
            error: None,
        })
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<QuestionAnswer> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let count = self.prompt.questions[self.current].options.len().max(1);
        if !matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            self.manual_scroll = false;
        }
        // A text question takes the keyboard: letters, digits and Space are
        // the answer, not shortcuts.
        if self.prompt.questions[self.current].text {
            match key.code {
                KeyCode::Char(c) => {
                    self.texts[self.current].push(c);
                    self.error = None;
                    return None;
                }
                KeyCode::Backspace => {
                    self.texts[self.current].pop();
                    return None;
                }
                KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End => return None,
                _ => {}
            }
        }
        match key.code {
            KeyCode::Esc => {
                return Some(QuestionAnswer {
                    selections: Vec::new(),
                    cancelled: true,
                    texts: Vec::new(),
                });
            }
            KeyCode::Tab | KeyCode::Right => {
                self.current = (self.current + 1) % self.prompt.questions.len();
                self.scroll = 0;
            }
            KeyCode::BackTab | KeyCode::Left => {
                self.current =
                    (self.current + self.prompt.questions.len() - 1) % self.prompt.questions.len();
                self.scroll = 0;
            }
            KeyCode::Down => self.focused[self.current] = (self.focused[self.current] + 1) % count,
            KeyCode::Up => {
                self.focused[self.current] = (self.focused[self.current] + count - 1) % count
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(4);
                self.manual_scroll = true;
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(4);
                self.manual_scroll = true;
            }
            KeyCode::Home => self.focused[self.current] = 0,
            KeyCode::End => self.focused[self.current] = count - 1,
            KeyCode::Char(' ') => self.toggle(),
            KeyCode::Char(c @ '1'..='9') => {
                let i = (c as u8 - b'1') as usize;
                if i < count {
                    self.focused[self.current] = i;
                    self.toggle();
                }
            }
            KeyCode::Enter => {
                let missing = self
                    .selected
                    .iter()
                    .enumerate()
                    .position(|(i, s)| s.is_empty() && !self.prompt.questions[i].text);
                if let Some(missing) = missing {
                    self.current = missing;
                    self.scroll = 0;
                    self.error = Some("Select at least one option · Space / 1–9".into());
                } else {
                    return Some(QuestionAnswer {
                        selections: self.selected.clone(),
                        cancelled: false,
                        texts: self.texts.clone(),
                    });
                }
            }
            _ => {}
        }
        None
    }

    fn toggle(&mut self) {
        let i = self.focused[self.current];
        let selected = &mut self.selected[self.current];
        if !self.prompt.questions[self.current].multi_select {
            selected.clear();
            selected.push(i);
        } else if let Some(pos) = selected.iter().position(|v| *v == i) {
            selected.remove(pos);
        } else {
            selected.push(i);
            selected.sort_unstable();
        }
        self.error = None;
    }

    /// Draw the dialog above the composer.
    ///
    /// `composer` is the input box's rect: the dialog is anchored to its top edge
    /// and only centred **left-right**. Sitting in the middle of the screen put
    /// the question where the user's eyes were not — they are looking at the
    /// prompt they just typed and at the reply above it, so the box that blocks
    /// them belongs at the bottom of that column.
    pub fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, composer: Rect) {
        if area.width < 4 || area.height < 4 {
            return;
        }
        let theme = Theme::NIGHT;
        let width = area.width.min(88);
        let question = &self.prompt.questions[self.current];
        let body_width = width.saturating_sub(2).max(1) as usize;
        let content_rows = wrap(&question.question, body_width).len()
            + 2
            + question
                .options
                .iter()
                .enumerate()
                .map(|(i, option)| {
                    wrap(&format!("> [x] {}. {}", i + 1, option.label), body_width).len()
                        + if option.description.is_empty() {
                            0
                        } else {
                            wrap(&format!("      {}", option.description), body_width).len()
                        }
                })
                .sum::<usize>();
        let wanted = area
            .height
            .min(26)
            .min((content_rows + 5).min(u16::MAX as usize) as u16);
        // 上下位置：贴着输入框上沿往上长，整屏居中会让它跑到用户视线之外。
        // 上方空间不够时（小窗口）退回到「有多少用多少」，而不是盖住输入框。
        let room = composer.y.saturating_sub(area.y).max(4);
        let height = wanted.min(room).min(area.height);
        let popup = Rect::new(
            area.x + (area.width - width) / 2,
            composer.y.saturating_sub(height).max(area.y),
            width,
            height,
        );
        frame.render_widget(Clear, popup);
        // A child asking is named, so the user knows whose question it is.
        let who = self
            .prompt
            .agent
            .as_ref()
            .map(|a| format!(" · agent #{} asks", a.id))
            .unwrap_or_default();
        let title = format!(
            " Your choice · {}/{}{who} ",
            self.current + 1,
            self.prompt.questions.len()
        );
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(theme.border_focus))
            .style(Style::default().bg(theme.surface).fg(theme.text));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if inner.height < 2 {
            return;
        }
        let footer_height = if inner.height >= 6 { 3 } else { 1 };
        let body = Rect::new(inner.x, inner.y, inner.width, inner.height - footer_height);
        let footer = Rect::new(inner.x, inner.y + body.height, inner.width, footer_height);
        let question = &self.prompt.questions[self.current];
        let mut lines: Vec<Line<'static>> = Vec::new();
        for text in wrap(&question.question, body.width as usize) {
            lines.push(Line::styled(
                text,
                Style::default().add_modifier(Modifier::BOLD),
            ));
        }
        lines.push(Line::styled(
            if question.text {
                "Type your answer"
            } else if question.multi_select {
                "Choose one or more"
            } else {
                "Choose one"
            },
            Style::default().fg(theme.muted),
        ));
        lines.push(Line::raw(""));
        if question.text {
            for text in wrap(
                &format!("› {}▏", self.texts[self.current]),
                body.width as usize,
            ) {
                lines.push(Line::styled(
                    text,
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ));
            }
        }
        let mut focused_start = 0;
        let mut focused_end = 0;
        for (i, option) in question.options.iter().enumerate() {
            let focused = i == self.focused[self.current];
            if focused {
                focused_start = lines.len();
            }
            let marker = if self.selected[self.current].contains(&i) {
                "[x]"
            } else {
                "[ ]"
            };
            let text = format!(
                "{} {} {}. {}",
                if focused { ">" } else { " " },
                marker,
                i + 1,
                option.label
            );
            let style = if focused {
                Style::default()
                    .fg(theme.text)
                    .bg(theme.accent_dim)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text)
            };
            for text in wrap(&text, body.width as usize) {
                lines.push(Line::styled(text, style));
            }
            if !option.description.is_empty() {
                for text in wrap(&format!("    {}", option.description), body.width as usize) {
                    lines.push(Line::styled(text, Style::default().fg(theme.text)));
                }
            }
            if focused {
                focused_end = lines.len();
            }
        }
        let visible = body.height as usize;
        if !self.manual_scroll && focused_start < self.scroll {
            self.scroll = focused_start;
        }
        if !self.manual_scroll && focused_end > self.scroll + visible {
            self.scroll = focused_end.saturating_sub(visible).min(focused_start);
        }
        self.scroll = self.scroll.min(lines.len().saturating_sub(visible));
        frame.render_widget(
            Paragraph::new(lines).scroll((self.scroll.min(u16::MAX as usize) as u16, 0)),
            body,
        );
        let help = if footer_height == 1 {
            "↑↓ Space · Enter submit · Esc cancel".to_string()
        } else {
            format!(
                "{}\n{}\nTab next · Enter send · Esc cancel",
                self.error.as_deref().unwrap_or(""),
                if question.text {
                    "type · Backspace delete · PgUp/Dn scroll"
                } else {
                    "↑↓ move · Space select · PgUp/Dn scroll"
                }
            )
        };
        frame.render_widget(
            Paragraph::new(help).style(Style::default().fg(if self.error.is_some() {
                theme.warn
            } else {
                theme.text
            })),
            footer,
        );
    }
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for c in text.chars() {
        if c == '\n' {
            lines.push(std::mem::take(&mut line));
            used = 0;
            continue;
        }
        if c.is_control() {
            continue;
        }
        let w = c.width().unwrap_or(0);
        if used + w > width && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        line.push(c);
        used += w;
    }
    lines.push(line);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dialog(multi: bool) -> QuestionDialog {
        let prompt = serde_json::from_value(serde_json::json!({"questions":[{"id":"q","question":"Select destination","options":(0..9).map(|i|serde_json::json!({"label":format!("Option {i}"),"description":"Details"})).collect::<Vec<_>>(),"multi_select":multi}]})).unwrap();
        QuestionDialog::new(7, prompt).unwrap()
    }
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }
    #[test]
    fn enter_requires_explicit_choice_and_multiselect_keeps_choices() {
        let mut d = dialog(true);
        assert!(d.handle_key(key(KeyCode::Enter)).is_none());
        d.handle_key(key(KeyCode::Char(' ')));
        d.handle_key(key(KeyCode::Down));
        d.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(
            d.handle_key(key(KeyCode::Enter)).unwrap().selections,
            vec![vec![0, 1]]
        );
    }
    #[test]
    fn single_select_replaces_and_escape_cancels() {
        let mut d = dialog(false);
        d.handle_key(key(KeyCode::Char('1')));
        d.handle_key(key(KeyCode::Char('9')));
        assert_eq!(
            d.handle_key(key(KeyCode::Enter)).unwrap().selections,
            vec![vec![8]]
        );
        assert!(d.handle_key(key(KeyCode::Esc)).unwrap().cancelled);
    }
    #[test]
    fn the_dialog_sits_above_the_composer_and_is_only_centred_left_right() {
        // 用户的要求：弹窗不要整屏居中——左右居中，上下贴在聊天输入框上方。
        // 小弹窗才算得出「贴在上方」：内容多的弹窗会把上方空间用满，
        // 那时标题贴在屏幕顶端是**对的**，不是居中。
        let prompt = serde_json::from_value(serde_json::json!({"questions":[{"id":"q","question":"Pick one","options":[{"label":"A"},{"label":"B"}],"multi_select":false}]})).unwrap();
        let mut d = QuestionDialog::new(7, prompt).unwrap();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        let composer = Rect::new(0, 27, 100, 3);
        terminal.draw(|f| d.draw(f, f.area(), composer)).unwrap();
        let buf = terminal.backend().buffer();
        let row = |y: u16| (0..100).map(|x| buf[(x, y)].symbol()).collect::<String>();
        let title_y = (0..30)
            .find(|y| row(*y).contains("Your choice"))
            .expect("the dialog must be drawn");
        // 下半屏：老实现放在 (30-h)/2 ≈ 10 行，那是屏幕中间
        assert!(
            title_y > 15,
            "must not sit in the middle of the screen: y={title_y}"
        );
        let bottom_y = (0..30)
            .rev()
            .find(|y| row(*y).contains('└'))
            .expect("bottom border");
        assert_eq!(
            bottom_y,
            composer.y - 1,
            "bottom edge must rest on the composer's top"
        );
        // 左右仍然居中：88 宽在 100 里，左边框落在 x=6
        assert_eq!(
            row(bottom_y).find('└'),
            Some(6),
            "left-right centring must survive"
        );
    }

    #[test]
    fn final_option_is_visible_in_small_terminal() {
        let mut d = dialog(false);
        d.handle_key(key(KeyCode::End));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(44, 14)).unwrap();
        let composer = Rect::new(0, 14 - 3, 44, 3);
        terminal.draw(|f| d.draw(f, f.area(), composer)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(text.contains("Option 8"), "{text}");
    }
    #[test]
    fn tab_preserves_selections_between_questions() {
        let mut d = dialog(false);
        let mut q = d.prompt.questions[0].clone();
        q.id = "second".into();
        d.prompt.questions.push(q);
        let mut d = QuestionDialog::new(8, d.prompt).unwrap();
        d.handle_key(key(KeyCode::Char('2')));
        d.handle_key(key(KeyCode::Tab));
        d.handle_key(key(KeyCode::Char('3')));
        assert_eq!(
            d.handle_key(key(KeyCode::Enter)).unwrap().selections,
            vec![vec![1], vec![2]]
        );
    }
    #[test]
    fn text_questions_take_typing_and_may_be_left_empty() {
        let prompt = serde_json::from_value(serde_json::json!({"questions":[
            {"id":"name","question":"Project name","options":[],"text":true},
            {"id":"ok","question":"Proceed?","options":[{"label":"Yes"},{"label":"No"}]}
        ]}))
        .unwrap();
        let mut d = QuestionDialog::new(1, prompt).unwrap();
        for c in "a1 b".chars() {
            assert!(d.handle_key(key(KeyCode::Char(c))).is_none());
        }
        d.handle_key(key(KeyCode::Backspace));
        d.handle_key(key(KeyCode::Tab));
        assert!(
            d.handle_key(key(KeyCode::Enter)).is_none(),
            "the choice still needs an answer"
        );
        d.handle_key(key(KeyCode::Char('1')));
        let a = d.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(a.texts, vec!["a1 ".to_string(), String::new()]);
        assert_eq!(a.selections[1], vec![0]);
    }
}
