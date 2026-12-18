//! Subscription failover pool setup modal (`/pool setup`).
//!
//! Pure TUI client state: never touches `~/.modu/models.json` directly. Builds a
//! [`ModelGroupView`] and hands it to the backend via `Op::SaveModelGroup`.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use modu_protocol::{GroupRouteView, ModelGroupView, ModelRowView, SessionId};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};

use crate::composer::char_width;
use crate::theme::Theme;

pub const NAME: usize = 0;
pub const APIS: usize = 1;
pub const MODELS: usize = 2;
pub const STRATEGY: usize = 3;
pub const COOLDOWN: usize = 4;
pub const FIELD_COUNT: usize = 5;

pub const LABELS: [&str; FIELD_COUNT] = [
    "pool name",
    "API profiles",
    "model combo",
    "strategy",
    "cooldown (s)",
];

const STRATEGIES: [&str; 2] = ["sticky", "priority"];
const DEFAULT_COOLDOWN: &str = "1800";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolSetupAction {
    Editing,
    Cancel,
    Save(ModelGroupView),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSetupForm {
    pub session: SessionId,
    editing: bool,
    pub fields: [String; FIELD_COUNT],
    cursor: [usize; FIELD_COUNT],
    pub sel: usize,
    touched: [bool; FIELD_COUNT],
    replace_on_type: [bool; FIELD_COUNT],
    available_profiles: Vec<ModelRowView>,
    existing_groups: Vec<ModelGroupView>,
    pub saving: bool,
    pub error: Option<String>,
}

impl PoolSetupForm {
    pub fn new(session: SessionId) -> Self {
        let mut fields: [String; FIELD_COUNT] = Default::default();
        fields[STRATEGY] = STRATEGIES[0].to_string();
        fields[COOLDOWN] = DEFAULT_COOLDOWN.to_string();
        let mut cursor = [0; FIELD_COUNT];
        cursor[STRATEGY] = fields[STRATEGY].chars().count();
        cursor[COOLDOWN] = fields[COOLDOWN].chars().count();
        Self {
            session,
            editing: false,
            fields,
            cursor,
            sel: NAME,
            touched: [false; FIELD_COUNT],
            replace_on_type: [false; FIELD_COUNT],
            available_profiles: Vec::new(),
            existing_groups: Vec::new(),
            saving: false,
            error: None,
        }
    }

    pub fn edit(session: SessionId, group: ModelGroupView) -> Self {
        let mut form = Self::new(session);
        form.editing = true;
        form.fields[NAME] = group.name.clone();
        form.fields[APIS] = group
            .routes
            .iter()
            .map(|r| match &r.model {
                Some(m) => format!("{}@{m}", r.profile),
                None => r.profile.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        form.fields[MODELS].clear();
        form.fields[STRATEGY] = if group.strategy.eq_ignore_ascii_case("priority") {
            "priority".to_string()
        } else {
            "sticky".to_string()
        };
        form.fields[COOLDOWN] = group.cooldown_secs.max(1).to_string();
        for i in 0..FIELD_COUNT {
            form.cursor[i] = form.fields[i].chars().count();
            form.touched[i] = true;
        }
        form.sel = APIS;
        form
    }

    pub fn set_context(&mut self, profiles: Vec<ModelRowView>, groups: Vec<ModelGroupView>) {
        self.available_profiles = profiles
            .into_iter()
            .filter(|r| r.saved && !r.name.starts_with("codex:"))
            .collect();
        self.existing_groups = groups;
        if !self.touched[NAME] && self.fields[NAME].trim().is_empty() {
            self.fields[NAME] = "opencode-go-pool".to_string();
            self.cursor[NAME] = self.fields[NAME].chars().count();
            self.replace_on_type[NAME] = true;
        }
        if !self.touched[APIS] && self.fields[APIS].trim().is_empty() {
            let suggested: Vec<String> = self
                .available_profiles
                .iter()
                .filter(|r| r.ready)
                .take(3)
                .map(|r| r.name.clone())
                .collect();
            if !suggested.is_empty() {
                self.fields[APIS] = suggested.join(", ");
                self.cursor[APIS] = self.fields[APIS].chars().count();
                self.replace_on_type[APIS] = true;
            }
        }
        self.prefill_from_group();
    }

    pub fn set_error(&mut self, message: impl Into<String>) {
        self.saving = false;
        self.error = Some(message.into());
    }

    pub fn modal_height(&self) -> u16 {
        16
    }

    fn strategy(&self) -> &'static str {
        if self.fields[STRATEGY]
            .trim()
            .eq_ignore_ascii_case("priority")
        {
            "priority"
        } else {
            "sticky"
        }
    }

    fn prefill_from_group(&mut self) {
        let name = self.fields[NAME].trim();
        let Some(existing) = self
            .existing_groups
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(name))
            .cloned()
        else {
            return;
        };
        let apis = existing
            .routes
            .iter()
            .map(|r| match &r.model {
                Some(m) => format!("{}@{m}", r.profile),
                None => r.profile.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        for (field, value) in [
            (APIS, apis),
            (STRATEGY, existing.strategy),
            (COOLDOWN, existing.cooldown_secs.to_string()),
        ] {
            if !self.touched[field] {
                self.fields[field] = value;
                self.cursor[field] = self.fields[field].chars().count();
                self.replace_on_type[field] = true;
            }
        }
    }

    pub fn preview_routes(&self) -> Vec<GroupRouteView> {
        let apis: Vec<String> = self.fields[APIS]
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let models: Vec<String> = self.fields[MODELS]
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        if models.is_empty() {
            for raw in apis {
                let (profile, model) = match raw.split_once('@') {
                    Some((p, m)) => (
                        p.trim().to_string(),
                        (!m.trim().is_empty()).then(|| m.trim().to_string()),
                    ),
                    None => (raw, None),
                };
                if profile.is_empty() {
                    continue;
                }
                let key = (
                    profile.to_ascii_lowercase(),
                    model.as_deref().unwrap_or("").to_ascii_lowercase(),
                );
                if seen.insert(key) {
                    out.push(GroupRouteView { profile, model });
                }
            }
        } else {
            for model in &models {
                for raw in &apis {
                    let profile = raw.split_once('@').map(|(p, _)| p).unwrap_or(raw).trim();
                    if profile.is_empty() {
                        continue;
                    }
                    let key = (profile.to_ascii_lowercase(), model.to_ascii_lowercase());
                    if seen.insert(key) {
                        out.push(GroupRouteView {
                            profile: profile.to_string(),
                            model: Some(model.clone()),
                        });
                    }
                }
            }
        }
        out
    }

    pub fn group(&self) -> Result<ModelGroupView, String> {
        let name = self.fields[NAME].trim();
        if name.is_empty() {
            return Err("a subscription pool needs a name".into());
        }
        let routes = self.preview_routes();
        if routes.is_empty() {
            return Err("enter at least one saved API profile name".into());
        }
        let cooldown_secs: u64 = self.fields[COOLDOWN]
            .trim()
            .parse()
            .map_err(|_| "cooldown must be a positive number of seconds (e.g. 1800)".to_string())?;
        if cooldown_secs == 0 {
            return Err("cooldown must be greater than zero seconds".into());
        }
        Ok(ModelGroupView {
            name: name.to_string(),
            total_count: routes.len(),
            ready_count: routes.len(),
            routes,
            cooldown_secs,
            strategy: self.strategy().to_string(),
            active: false,
            switches: 0,
            runtime_routes: Vec::new(),
        })
    }

    fn byte(&self, field: usize) -> usize {
        self.fields[field]
            .char_indices()
            .nth(self.cursor[field])
            .map(|(i, _)| i)
            .unwrap_or(self.fields[field].len())
    }

    fn clear_if_prefilled(&mut self, field: usize) {
        if std::mem::take(&mut self.replace_on_type[field]) {
            self.fields[field].clear();
            self.cursor[field] = 0;
        }
    }

    fn insert_char(&mut self, field: usize, c: char) {
        self.clear_if_prefilled(field);
        let at = self.byte(field);
        self.fields[field].insert(at, c);
        self.cursor[field] += 1;
    }

    fn backspace(&mut self, field: usize) {
        if self.cursor[field] == 0 {
            return;
        }
        let end = self.byte(field);
        let start = self.fields[field]
            .char_indices()
            .nth(self.cursor[field] - 1)
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.fields[field].replace_range(start..end, "");
        self.cursor[field] -= 1;
    }

    fn delete_forward(&mut self, field: usize) {
        let len = self.fields[field].chars().count();
        if self.cursor[field] >= len {
            return;
        }
        let start = self.byte(field);
        let end = self.fields[field]
            .char_indices()
            .nth(self.cursor[field] + 1)
            .map(|(i, _)| i)
            .unwrap_or(self.fields[field].len());
        self.fields[field].replace_range(start..end, "");
    }

    pub fn paste(&mut self, text: &str) {
        if (self.editing && self.sel == NAME) || self.sel == STRATEGY {
            return;
        }
        let cleaned: String = text.chars().filter(|c| *c != '\r' && *c != '\n').collect();
        let field = self.sel;
        self.clear_if_prefilled(field);
        for c in cleaned.chars() {
            self.insert_char(field, c);
        }
        self.touched[field] = true;
        if field == NAME {
            self.prefill_from_group();
        }
    }

    pub fn handle(&mut self, code: KeyCode, ctrl: bool) -> PoolSetupAction {
        let modifiers = if ctrl {
            KeyModifiers::CONTROL
        } else {
            KeyModifiers::NONE
        };
        self.handle_key(KeyEvent::new(code, modifiers))
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PoolSetupAction {
        if key.kind == KeyEventKind::Release {
            return PoolSetupAction::Editing;
        }
        if key.code == KeyCode::Esc {
            return PoolSetupAction::Cancel;
        }
        if self.saving {
            return PoolSetupAction::Editing;
        }
        self.error = None;
        let field = self.sel;
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('s' | 'S'))
        {
            return match self.group() {
                Ok(group) => {
                    self.saving = true;
                    PoolSetupAction::Save(group)
                }
                Err(msg) => {
                    self.error = Some(msg);
                    PoolSetupAction::Editing
                }
            };
        }
        if self.editing
            && field == NAME
            && matches!(
                key.code,
                KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
            )
        {
            return PoolSetupAction::Editing;
        }
        match key.code {
            KeyCode::Enter => {
                if field == COOLDOWN {
                    return match self.group() {
                        Ok(group) => {
                            self.saving = true;
                            PoolSetupAction::Save(group)
                        }
                        Err(msg) => {
                            self.error = Some(msg);
                            PoolSetupAction::Editing
                        }
                    };
                }
                self.sel = (self.sel + 1) % FIELD_COUNT;
            }
            KeyCode::Tab | KeyCode::Down => self.sel = (self.sel + 1) % FIELD_COUNT,
            KeyCode::BackTab | KeyCode::Up => {
                self.sel = (self.sel + FIELD_COUNT - 1) % FIELD_COUNT;
            }
            KeyCode::Left | KeyCode::Right if field == STRATEGY => {
                let next = if self.strategy() == "sticky" {
                    "priority"
                } else {
                    "sticky"
                };
                self.fields[STRATEGY] = next.to_string();
                self.cursor[STRATEGY] = next.chars().count();
                self.touched[STRATEGY] = true;
            }
            KeyCode::Left => self.cursor[field] = self.cursor[field].saturating_sub(1),
            KeyCode::Right => {
                let len = self.fields[field].chars().count();
                self.cursor[field] = (self.cursor[field] + 1).min(len);
            }
            KeyCode::Home => self.cursor[field] = 0,
            KeyCode::End => self.cursor[field] = self.fields[field].chars().count(),
            KeyCode::Backspace => {
                if field != STRATEGY {
                    self.backspace(field);
                    self.touched[field] = true;
                }
            }
            KeyCode::Delete => {
                if field != STRATEGY {
                    self.delete_forward(field);
                    self.touched[field] = true;
                }
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL) && field != STRATEGY =>
            {
                self.insert_char(field, c);
                self.touched[field] = true;
                if field == NAME {
                    self.prefill_from_group();
                }
            }
            _ => {}
        }
        PoolSetupAction::Editing
    }

    pub fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let theme = Theme::NIGHT;
        let label_width = LABELS.iter().map(|l| l.len()).max().unwrap_or(0) + 2;
        let mut lines = Vec::new();
        for (field, label) in LABELS.iter().enumerate() {
            let focused = field == self.sel;
            if field == STRATEGY {
                let value = if self.strategy() == "sticky" {
                    "sticky (stay on active route until limit · best KV cache)"
                } else {
                    "priority (prefer earlier route once cooldown expires)"
                };
                let spans = vec![
                    Span::styled(
                        format!(
                            "{} {:<label_width$}",
                            if focused { "▌" } else { " " },
                            label
                        ),
                        if focused {
                            theme.accent_bold()
                        } else {
                            theme.muted()
                        },
                    ),
                    Span::styled(
                        value,
                        if focused {
                            theme.text().add_modifier(Modifier::BOLD)
                        } else {
                            theme.text()
                        },
                    ),
                    Span::styled("  (←/→)", theme.muted()),
                ];
                lines.push(Line::from(spans));
                continue;
            }
            let room = width.saturating_sub(label_width + 2);
            let (text, cursor_col) = window_of(
                &self.fields[field].chars().collect::<Vec<_>>(),
                self.cursor[field],
                room,
            );
            let mut spans = vec![Span::styled(
                format!(
                    "{} {:<label_width$}",
                    if focused { "▌" } else { " " },
                    label
                ),
                if focused {
                    theme.accent_bold()
                } else {
                    theme.muted()
                },
            )];
            let chars: Vec<char> = text.chars().collect();
            let mut col = 0usize;
            for c in &chars {
                let cw = char_width(*c);
                if cursor_col >= col && cursor_col < col + cw {
                    spans.push(Span::styled(
                        c.to_string(),
                        theme.text().add_modifier(Modifier::REVERSED),
                    ));
                } else {
                    spans.push(Span::styled(c.to_string(), theme.text()));
                }
                col += cw;
            }
            if cursor_col >= col {
                spans.push(Span::styled(
                    " ",
                    theme.text().add_modifier(Modifier::REVERSED),
                ));
            }
            lines.push(Line::from(spans));
        }

        lines.push(Line::raw(""));
        let preview: Vec<String> = self
            .preview_routes()
            .into_iter()
            .map(|r| match r.model {
                Some(m) => format!("{}@{m}", r.profile),
                None => r.profile,
            })
            .collect();
        if !preview.is_empty() {
            lines.push(Line::styled(
                format!("  routes ({}): {}", preview.len(), preview.join(" → ")),
                theme.ok(),
            ));
        } else {
            lines.push(Line::styled(
                "  routes: enter comma-separated saved profiles (optional profile@model)",
                theme.muted(),
            ));
        }

        if let Some(error) = &self.error {
            lines.push(Line::styled(format!("  ✗ {error}"), theme.accent_bold()));
        } else if self.saving {
            lines.push(Line::styled("  saving & activating…", theme.muted()));
        } else {
            let names: Vec<String> = self
                .available_profiles
                .iter()
                .map(|r| {
                    if r.ready {
                        r.name.clone()
                    } else {
                        format!("{} (no key)", r.name)
                    }
                })
                .collect();
            let hint = if names.is_empty() {
                "no saved API profiles yet — run `/model setup` first".to_string()
            } else {
                format!("saved APIs: {}", names.join(" · "))
            };
            lines.push(Line::styled(format!("  {hint}"), theme.muted()));
        }
        lines.push(Line::styled(
            "  blank model combo = use each profile's model · fill models to expand APIs × models",
            theme.muted(),
        ));
        lines.push(Line::styled(
            "  Tab next · ←/→ strategy · Ctrl+S / Enter on last field save & use · Esc cancel",
            theme.muted(),
        ));
        lines
    }
}

fn window_of(chars: &[char], cursor: usize, width: usize) -> (String, usize) {
    if width == 0 {
        return (String::new(), 0);
    }
    let mut start = cursor.min(chars.len());
    let mut used = 0usize;
    while start > 0 {
        let w = char_width(chars[start - 1]).max(1);
        if used + w + 1 > width {
            break;
        }
        used += w;
        start -= 1;
    }
    let mut text = String::new();
    let mut col = 0usize;
    let mut cursor_col = None;
    for (i, c) in chars.iter().enumerate().skip(start) {
        let w = char_width(*c).max(1);
        if col + w > width {
            break;
        }
        if i == cursor {
            cursor_col = Some(col);
        }
        text.push(*c);
        col += w;
    }
    (text, cursor_col.unwrap_or(col))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_setup_expands_api_and_model_combinations_and_saves() {
        let mut form = PoolSetupForm::new(1);
        form.sel = NAME;
        form.paste("opencode-go-combo");
        form.sel = APIS;
        form.paste("opencode-go-1, opencode-go-2");
        form.sel = MODELS;
        form.paste("deepseek-v4.1-flash, glm-5");
        form.sel = STRATEGY;
        form.handle(KeyCode::Right, false);
        form.sel = COOLDOWN;
        let action = form.handle(KeyCode::Enter, false);
        match action {
            PoolSetupAction::Save(group) => {
                assert_eq!(group.name, "opencode-go-combo");
                assert_eq!(group.strategy, "priority");
                assert_eq!(group.cooldown_secs, 1800);
                let labels: Vec<String> = group
                    .routes
                    .iter()
                    .map(|r| format!("{}@{}", r.profile, r.model.as_deref().unwrap_or("")))
                    .collect();
                assert_eq!(
                    labels,
                    vec![
                        "opencode-go-1@deepseek-v4.1-flash",
                        "opencode-go-2@deepseek-v4.1-flash",
                        "opencode-go-1@glm-5",
                        "opencode-go-2@glm-5",
                    ]
                );
            }
            other => panic!("expected Save, got {other:?}"),
        }
    }

    #[test]
    fn pool_setup_accepts_direct_profile_and_at_model_routes() {
        let mut form = PoolSetupForm::new(1);
        form.sel = NAME;
        form.paste("mixed");
        form.sel = APIS;
        form.paste("go-1, go-2@glm-5, deepseek");
        let group = form.group().unwrap();
        assert_eq!(group.routes.len(), 3);
        assert_eq!(group.routes[0].profile, "go-1");
        assert_eq!(group.routes[0].model, None);
        assert_eq!(group.routes[1].profile, "go-2");
        assert_eq!(group.routes[1].model.as_deref(), Some("glm-5"));
        assert_eq!(group.routes[2].profile, "deepseek");
        assert_eq!(group.routes[2].model, None);
    }
}
