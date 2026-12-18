//! 模型设置表单：`/model setup` 的弹窗。
//!
//! # 这个弹窗为什么不自己写文件
//!
//! TUI 是纯客户端：它不依赖 `modu-cli`，所以拿不到 `ModelStore`，也从不解析
//! `~/.modu/models.json`；而 `modu-tui` 连的可能是另一台机器上的 `modu-server`——它本机
//! 那份文件根本不是后端在用的。凭据归后端，这个表单只做两件事：把用户填的七格拼成一个
//! [`ModelProfileView`] 交给后端（`Op::SaveModel`），把后端回来的清单显示出来。API-key
//! 模式显示七格；Codex 订阅模式只显示档名、认证渠道和登录动作，固定的端点参数不让用户
//! 误改。
//!
//! # 预填规则（与 REPL 同一条）
//!
//! `name` 命中某个档或预设时，**没被用户碰过**的格子按它填。REPL 的 `/model setup` 就是
//! 这么问的：先问 name，后面每一问的默认值都来自那个档/预设。区别只在这里能回头改。
//!
//! 名字改成不匹配的值时**不清空**已经填好的格子：用户手改到一半的名字不该把 URL 一起
//! 抹掉，而剩下的格子他自己看得见、改得动。

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use modu_protocol::{ModelProfileView, ModelRowView, SessionId};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};

use crate::composer::char_width;
use crate::theme::Theme;

/// 七格的下标。顺序就是 Tab 的顺序。
pub const NAME: usize = 0;
pub const AUTH_MODE: usize = 1;
pub const BASE_URL: usize = 2;
pub const PROTOCOL: usize = 3;
pub const MODEL: usize = 4;
pub const WINDOW: usize = 5;
pub const API_KEY: usize = 6;
pub const FIELD_COUNT: usize = 7;

pub const LABELS: [&str; FIELD_COUNT] = [
    "name",
    "auth channel",
    "base URL",
    "protocol",
    "model id",
    "context window",
    "API key",
];

/// Codex subscription profiles have one supported endpoint shape. Keep these
/// defaults in the form too, so switching an existing API-key profile cannot
/// accidentally carry its old URL/model into a subscription profile.
const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
const CODEX_MODEL: &str = "gpt-5.3-codex";
const CODEX_PROTOCOL: &str = "responses";
const CODEX_CONTEXT_WINDOW: &str = "200000";

/// Authentication channels offered by the configuration page.
///
/// Keep this as a small toggle rather than free text: a typo in the wire value
/// would otherwise silently fall back to API-key authentication.
const AUTH_MODES: [&str; 2] = ["api_key", "codex_subscription"];

/// 协议的取值域，而且前端不引用 `Protocol`（那在 `modu-provider` 里，
/// TUI 不该为了两个字符串把它和 reqwest 一起拖进来）。
///
/// 做成开关而不是自由文本：`Protocol::parse` 对认不出来的字符串**静默**回落到
/// anthropic，写错一个字母就变成一个看不出来的坑。
const PROTOCOLS: [&str; 3] = ["anthropic", "openai", "responses"];

/// 按回车之后要做什么。
///
/// `handle_key` 是纯函数（不碰 chrome、不发 op），所以它把"用户要提交"这件事**返回**给
/// 调用方，由 `run.rs` 去发 —— 测试因此能走和用户完全一样的那条路。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupAction {
    /// 还在编辑，什么都没发生。
    Editing,
    /// 收掉弹窗（Esc）。
    Cancel,
    /// 提交这一份（已经校验过）。
    Save(ModelProfileView),
    /// 在表单外暂时交还终端，运行交互式 `codex login`。
    Login,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupForm {
    /// 开表单时抓的那个会话。**不在提交时现取**：用户可能中途切了标签，而这次编辑是
    /// 冲着原来那个会话去的。
    pub session: SessionId,
    /// 编辑模式固定档案身份，不把改名误当作新建。
    editing: bool,
    pub fields: [String; FIELD_COUNT],
    /// 每格的光标：**字符**下标，不是字节——中文与 emoji 要能正常编辑。
    cursor: [usize; FIELD_COUNT],
    /// 高亮的那一格。
    pub sel: usize,
    /// 被用户碰过的格子：碰过之后就不再被 `name` 的重填覆盖。
    touched: [bool; FIELD_COUNT],
    /// 这一格是**预填**进去的：用户一旦开始打字就整格换掉，而不是接在后面。
    ///
    /// 表单打开时 `name` 是按后端给的那个档起好头的（最常见的用法就是给已有的档补一把
    /// key），其余格子也跟着填好了。但用户要是想新建一个档，他会直接把名字敲进去——接着
    /// 写的结局是 `deepseekwork`。所以预填按"已经选中"处理：第一次输入先清空。
    ///
    /// 只对**输入**（打字、粘贴）这样，退格不算：想改一个字符的人按退格，期望是少一个
    /// 字符，不是整格清空。
    replace_on_type: [bool; FIELD_COUNT],
    /// 后端给的清单。可能比表单晚到（表单先开、清单在路上），所以 `set_rows` 会把没被
    /// 碰过的格子再填一次。
    rows: Vec<ModelRowView>,
    /// 提交中：已经发出去、在等后端回话。此时只有 Esc 有用。
    pub saving: bool,
    /// 登录进程即将接管终端。调用方负责实际运行命令并在返回后清掉它。
    pub login_running: bool,
    /// 校验失败或后端回话里的错误。显示在表单里，而不是把人赶出去。
    pub error: Option<String>,
}

impl SetupForm {
    pub fn new(session: SessionId) -> Self {
        Self {
            session,
            editing: false,
            fields: Default::default(),
            cursor: [0; FIELD_COUNT],
            sel: NAME,
            touched: [false; FIELD_COUNT],
            replace_on_type: [false; FIELD_COUNT],
            rows: Vec::new(),
            saving: false,
            login_running: false,
            error: None,
        }
    }

    pub fn edit(session: SessionId, row: ModelRowView) -> Self {
        let mut form = Self::new(session);
        form.set_rows(vec![row]);
        form.editing = true;
        form.touched = [true; FIELD_COUNT];
        form.sel = AUTH_MODE;
        form
    }

    /// 后端把清单送来了。空清单是**正常**的（老后端不认这条 op），此时表单就是空的，
    /// 用户手填——不假装知道什么。
    pub fn set_rows(&mut self, rows: Vec<ModelRowView>) {
        self.rows = rows;
        // 名字还空着（用户没打字，清单先到）时，按当前在用的档起一个头；一台全新的机器
        // 上没有"在用的档"，就用第一个预设。REPL 的 `preset_hint` 是同一条规矩。
        if !self.touched[NAME] && self.fields[NAME].trim().is_empty() {
            let seed = self
                .rows
                .iter()
                .find(|r| r.active)
                .or_else(|| self.rows.first())
                .map(|r| r.name.clone());
            if let Some(name) = seed {
                self.fields[NAME] = name;
                self.cursor[NAME] = self.fields[NAME].chars().count();
                self.replace_on_type[NAME] = true;
            }
        }
        self.prefill();
    }

    pub fn set_error(&mut self, message: impl Into<String>) {
        self.saving = false;
        self.login_running = false;
        self.error = Some(message.into());
    }

    pub fn value(&self, field: usize) -> &str {
        &self.fields[field]
    }

    /// Subscription mode deliberately has a smaller, action-oriented dialog:
    /// the endpoint details are fixed implementation defaults, not settings
    /// the user should edit.
    pub fn modal_height(&self) -> u16 {
        if self.is_codex_subscription() { 12 } else { 16 }
    }

    fn auth_mode(&self) -> &'static str {
        let current = self.fields[AUTH_MODE].trim().to_ascii_lowercase();
        AUTH_MODES
            .iter()
            .find(|mode| **mode == current)
            .copied()
            .unwrap_or(AUTH_MODES[0])
    }

    fn is_codex_subscription(&self) -> bool {
        self.auth_mode() == "codex_subscription"
    }

    /// The backend includes a Codex preset in every model listing. Its
    /// readiness is calculated by the backend that owns the credential cache,
    /// so this works for both embedded `modu` and a separate `modu-server`.
    fn codex_login_ready(&self) -> bool {
        self.rows
            .iter()
            .any(|row| row.auth_mode.eq_ignore_ascii_case("codex_subscription") && row.ready)
    }

    fn apply_codex_defaults(&mut self) {
        let model = self
            .matching_row()
            .filter(|row| row.auth_mode.eq_ignore_ascii_case("codex_subscription"))
            .map(|row| row.model.clone())
            .filter(|model| !model.trim().is_empty())
            .unwrap_or_else(|| CODEX_MODEL.to_string());
        for (field, value) in [
            (BASE_URL, CODEX_BASE_URL),
            (PROTOCOL, CODEX_PROTOCOL),
            (MODEL, model.as_str()),
            (WINDOW, CODEX_CONTEXT_WINDOW),
        ] {
            self.fields[field] = value.to_string();
            self.cursor[field] = value.chars().count();
            self.touched[field] = true;
            self.replace_on_type[field] = false;
        }
    }

    fn set_auth_mode(&mut self, mode: &'static str) {
        self.fields[AUTH_MODE] = mode.to_string();
        self.cursor[AUTH_MODE] = mode.chars().count();
        self.touched[AUTH_MODE] = true;
        self.replace_on_type[AUTH_MODE] = false;
        if mode == "codex_subscription" {
            // A bearer token belongs to the subscription auth cache, never to this
            // form or the model profile. Switching channels must not leave a
            // typed API key visible to a later save.
            self.fields[API_KEY].clear();
            self.cursor[API_KEY] = 0;
            self.replace_on_type[API_KEY] = false;
            self.apply_codex_defaults();
        }
    }

    /// 与 `name` 对上的那一行（档或预设），没有就是 `None`。
    pub fn matching_row(&self) -> Option<&ModelRowView> {
        let name = self.fields[NAME].trim();
        self.rows.iter().find(|r| r.name.eq_ignore_ascii_case(name))
    }

    /// 这一格是不是空的、又有没有存过 key——用来显示 "[saved · enter to keep]"。
    ///
    /// 空 key 在这里**不是**"要清掉它"，而是"别动"：后端也是这么读的
    /// （`ModelProfileView::api_key` 的注释）。
    fn keeps_saved_key(&self) -> bool {
        !self.is_codex_subscription()
            && self.fields[API_KEY].is_empty()
            && self
                .matching_row()
                .is_some_and(|r| r.auth_mode != "codex_subscription" && r.ready)
    }

    fn protocol(&self) -> &'static str {
        let current = self.fields[PROTOCOL].trim().to_ascii_lowercase();
        PROTOCOLS
            .iter()
            .find(|p| **p == current)
            .copied()
            .unwrap_or(PROTOCOLS[0])
    }

    /// `name` 命中某个档/预设时，把没被碰过的格子按它填。
    fn prefill(&mut self) {
        if self.is_codex_subscription() {
            self.apply_codex_defaults();
            return;
        }
        let Some(row) = self.matching_row().cloned() else {
            return;
        };
        for (field, value) in [
            (AUTH_MODE, row.auth_mode.clone()),
            (BASE_URL, row.base_url.clone()),
            (MODEL, row.model.clone()),
            (WINDOW, row.context_window.to_string()),
            (PROTOCOL, row.protocol.clone()),
        ] {
            if !self.touched[field] {
                self.fields[field] = value;
                self.cursor[field] = self.fields[field].chars().count();
                self.replace_on_type[field] = true;
            }
        }
    }

    /// 校验并拼出要发出去的那一份。不通过时**表单不关**，把原因留在里面。
    pub fn profile(&self) -> Result<ModelProfileView, String> {
        let name = self.fields[NAME].trim();
        if name.is_empty() {
            return Err("a profile needs a name".into());
        }
        let base_url = if self.is_codex_subscription() {
            CODEX_BASE_URL
        } else {
            self.fields[BASE_URL].trim()
        };
        let model = if self.is_codex_subscription() {
            let model = self.fields[MODEL].trim();
            if model.is_empty() { CODEX_MODEL } else { model }
        } else {
            self.fields[MODEL].trim()
        };
        let window_value = if self.is_codex_subscription() {
            CODEX_CONTEXT_WINDOW
        } else {
            self.fields[WINDOW].trim()
        };
        if base_url.is_empty() {
            return Err(format!("`{name}` needs a base URL"));
        }
        if model.is_empty() {
            return Err(format!("`{name}` needs a model id"));
        }
        // 窗口宁可挡下来，也不要像 REPL 那样静默换成 20 万：用户敲进去的数被悄悄改掉，
        // 事后谁也看不出来。
        let window: u64 = window_value.parse().map_err(|_| {
            "context window must be a number in tokens (for example 200000)".to_string()
        })?;
        if window == 0 {
            return Err("context window must be greater than zero".into());
        }
        let auth_mode = self.auth_mode();
        let protocol = if auth_mode == "codex_subscription" {
            // The subscription endpoint speaks the Responses wire. Do
            // not let a stale protocol value create a profile that looks like
            // a subscription but sends Anthropic/OpenAI Chat Completions.
            "responses"
        } else {
            self.protocol()
        };
        Ok(ModelProfileView {
            name: name.to_string(),
            base_url: base_url.to_string(),
            api_key: if auth_mode == "codex_subscription" {
                String::new()
            } else {
                self.fields[API_KEY].trim().to_string()
            },
            model: model.to_string(),
            protocol: protocol.to_string(),
            context_window: window,
            auth_mode: auth_mode.to_string(),
        })
    }

    fn byte(&self, field: usize) -> usize {
        self.fields[field]
            .char_indices()
            .nth(self.cursor[field])
            .map(|(i, _)| i)
            .unwrap_or(self.fields[field].len())
    }

    /// 预填的那一格在第一次输入时整格换掉（见 `replace_on_type`）。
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

    /// 粘贴。**整段插进去**，不折叠成空格——密钥、URL 都是整段粘进来的，而
    /// "把换行换成空格"会让一段多行粘贴变成一个看着正常、其实改过的值。
    pub fn paste(&mut self, text: &str) {
        if (self.editing && self.sel == NAME)
            || (self.sel == API_KEY && self.is_codex_subscription())
        {
            return;
        }
        let cleaned: String = text.chars().filter(|c| *c != '\r' && *c != '\n').collect();
        let field = self.sel;
        self.clear_if_prefilled(field);
        // 按字符逐个插，光标才跟得上（`insert_char` 每次都重算字节下标）。
        for c in cleaned.chars() {
            self.insert_char(field, c);
        }
        self.touched[field] = true;
        if field == NAME {
            self.prefill();
        }
    }

    fn move_field(&mut self, delta: isize) {
        let visible = if self.is_codex_subscription() {
            vec![NAME, AUTH_MODE, API_KEY]
        } else {
            (0..FIELD_COUNT).collect()
        };
        let current = visible
            .iter()
            .position(|field| *field == self.sel)
            .unwrap_or(0);
        let next = (current as isize + delta).rem_euclid(visible.len() as isize) as usize;
        self.sel = visible[next];
    }

    /// 事件循环那一侧的形状：它手上只有 `code` 与"按没按 ctrl"两样。
    pub fn handle(&mut self, code: KeyCode, ctrl: bool) -> SetupAction {
        let modifiers = if ctrl {
            crossterm::event::KeyModifiers::CONTROL
        } else {
            crossterm::event::KeyModifiers::NONE
        };
        self.handle_key(KeyEvent::new(code, modifiers))
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SetupAction {
        if key.kind == KeyEventKind::Release {
            return SetupAction::Editing;
        }
        if key.code == KeyCode::Esc {
            return SetupAction::Cancel;
        }
        // 发出去之后就不再编辑了：这一份正在后端落盘，再改一个字节，屏幕上显示的与
        // 存下来的就不是同一份。
        if self.saving || self.login_running {
            return SetupAction::Editing;
        }
        self.error = None;
        let field = self.sel;
        if self.editing
            && field == NAME
            && matches!(
                key.code,
                KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
            )
        {
            return SetupAction::Editing;
        }
        match key.code {
            KeyCode::Enter => {
                if field == API_KEY {
                    if self.is_codex_subscription() && !self.codex_login_ready() {
                        self.login_running = true;
                        return SetupAction::Login;
                    }
                    return match self.profile() {
                        Ok(profile) => {
                            self.saving = true;
                            SetupAction::Save(profile)
                        }
                        Err(message) => {
                            self.error = Some(message);
                            SetupAction::Editing
                        }
                    };
                }
                self.move_field(1);
            }
            KeyCode::Tab | KeyCode::Down => self.move_field(1),
            KeyCode::BackTab | KeyCode::Up => self.move_field(-1),
            // 认证与协议那两格：左右是**切换取值**，不是挪光标（它们是开关，没有更细的
            // 位置可挪）。其余格子左右就是挪光标。
            KeyCode::Left | KeyCode::Right if field == AUTH_MODE => {
                let next = match (
                    AUTH_MODES.iter().position(|mode| *mode == self.auth_mode()),
                    key.code,
                ) {
                    (Some(i), KeyCode::Left) => (i + AUTH_MODES.len() - 1) % AUTH_MODES.len(),
                    (Some(i), _) => (i + 1) % AUTH_MODES.len(),
                    (None, _) => 0,
                };
                self.set_auth_mode(AUTH_MODES[next]);
            }
            KeyCode::Left | KeyCode::Right if field == PROTOCOL => {
                let next = match (
                    PROTOCOLS.iter().position(|p| *p == self.protocol()),
                    key.code,
                ) {
                    (Some(i), KeyCode::Left) => (i + PROTOCOLS.len() - 1) % PROTOCOLS.len(),
                    (Some(i), _) => (i + 1) % PROTOCOLS.len(),
                    (None, _) => 0,
                };
                self.fields[PROTOCOL] = PROTOCOLS[next].to_string();
                self.cursor[PROTOCOL] = self.fields[PROTOCOL].chars().count();
                self.touched[PROTOCOL] = true;
            }
            KeyCode::Left => self.cursor[field] = self.cursor[field].saturating_sub(1),
            KeyCode::Right => {
                let len = self.fields[field].chars().count();
                self.cursor[field] = (self.cursor[field] + 1).min(len);
            }
            KeyCode::Home => self.cursor[field] = 0,
            KeyCode::End => self.cursor[field] = self.fields[field].chars().count(),
            KeyCode::Backspace => {
                if field != AUTH_MODE && !(field == API_KEY && self.is_codex_subscription()) {
                    self.backspace(field);
                }
                self.touched[field] = true;
            }
            KeyCode::Delete => {
                if field != AUTH_MODE && !(field == API_KEY && self.is_codex_subscription()) {
                    self.delete_forward(field);
                }
                self.touched[field] = true;
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL)
                    && field != AUTH_MODE
                    && !(field == API_KEY && self.is_codex_subscription()) =>
            {
                self.insert_char(field, c);
                self.touched[field] = true;
                if field == NAME {
                    self.prefill();
                }
            }
            _ => {}
        }
        SetupAction::Editing
    }

    /// 表单正文：一格一行 + 认证说明 + 提示 + 错误 + 键位。
    ///
    /// 单独一个函数、只吃一个 `width`，是为了能断言"密钥打码了没有""提示写了没有"——
    /// 这些是用户能看见的全部，靠肉眼看终端截图去验太贵。
    pub fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let theme = Theme::NIGHT;
        let label_width = LABELS.iter().map(|l| l.len()).max().unwrap_or(0) + 2;
        let mut lines = Vec::new();
        for (field, label) in LABELS.iter().enumerate() {
            if self.is_codex_subscription() && !matches!(field, NAME | AUTH_MODE | API_KEY) {
                continue;
            }
            let focused = field == self.sel;
            if field == AUTH_MODE {
                let value = if self.is_codex_subscription() {
                    "Codex subscription"
                } else {
                    "API key"
                };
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
                spans.push(Span::styled(
                    value,
                    if focused {
                        theme.text().add_modifier(Modifier::BOLD)
                    } else {
                        theme.text()
                    },
                ));
                spans.push(Span::styled("  (←/→ to switch)", theme.muted()));
                lines.push(Line::from(spans));
                continue;
            }
            if field == API_KEY && self.is_codex_subscription() {
                let connected = self.codex_login_ready();
                let button = if self.login_running {
                    "[ Logging in… ]"
                } else if connected {
                    "[ Use existing login ]"
                } else {
                    "[ Login ]"
                };
                let mut spans = vec![Span::styled(
                    format!(
                        "{} {:<label_width$}",
                        if focused { "▌" } else { " " },
                        "login"
                    ),
                    if focused {
                        theme.accent_bold()
                    } else {
                        theme.muted()
                    },
                )];
                spans.push(Span::styled(
                    button,
                    if self.login_running {
                        theme.muted()
                    } else if connected {
                        theme.ok().add_modifier(Modifier::BOLD)
                    } else {
                        theme.accent_bold()
                    },
                ));
                spans.push(Span::styled(
                    if connected {
                        "  existing Codex login detected; reuse it"
                    } else {
                        "  opens Codex login in this terminal"
                    },
                    theme.muted(),
                ));
                lines.push(Line::from(spans));
                continue;
            }
            let secret = field == API_KEY;
            let room = width.saturating_sub(label_width + 2);
            let (text, cursor_col) = window_of(
                &self.fields[field].chars().collect::<Vec<_>>(),
                self.cursor[field],
                room,
                secret,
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
            // 光标画成反色的那一格（在末尾就是一个反色的空格）。
            let chars: Vec<char> = text.chars().collect();
            let mut col = 0usize;
            for c in chars.iter() {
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
            if focused && field == API_KEY && self.keeps_saved_key() {
                spans.push(Span::styled("  [saved · enter keeps it]", theme.muted()));
            }
            lines.push(Line::from(spans));
        }
        lines.push(Line::raw(""));
        if let Some(error) = &self.error {
            lines.push(Line::styled(format!("  ✗ {error}"), theme.accent_bold()));
        } else if self.saving {
            lines.push(Line::styled("  saving…", theme.muted()));
        } else {
            // 可填的名字：预设与已存的档都在这儿，省得去别处查。
            let names: Vec<String> = self
                .rows
                .iter()
                .map(|r| {
                    if r.saved {
                        format!("{}*", r.name)
                    } else {
                        r.name.clone()
                    }
                })
                .collect();
            // 这一行按弹窗宽度裁剪：名字多的时候它会被切掉尾巴，所以把最要紧的东西放前面，
            // 括号里的解释放最后（切掉的必须是解释，不是名字）。
            let hint = if self.editing {
                "Editing: name locked · blank key keeps saved key · save also activates".to_string()
            } else if names.is_empty() {
                "name it, fill in the rest — the backend saves it".to_string()
            } else {
                format!("name one of: {}   (* saved)", names.join(" · "))
            };
            lines.push(Line::styled(format!("  {hint}"), theme.muted()));
        }
        if self.is_codex_subscription() {
            lines.push(Line::styled(
                "  Codex credentials are detected from CODEX_HOME/auth.json; bearer tokens never enter this profile.",
                theme.muted(),
            ));
        }
        lines.push(Line::styled(
            if self.is_codex_subscription() {
                "  Tab next · ←/→ switch auth · Enter login/use · Esc cancel"
            } else {
                "  Tab next · ←/→ move (auth/protocol: toggle) · Enter next/save · Esc cancel"
            },
            theme.muted(),
        ));
        lines
    }
}

/// 一格值的显示窗口：按**终端列宽**裁剪（CJK 占两列），并保证光标在窗口里。
///
/// 返回显示出来的文本与光标在其中的列号。密钥在这里换成圆点——这块屏幕会一直留在终端
/// 上（不像 REPL 那样滚过去），而肩膀后面、截图里都有它。长度照实显示，用户还能看出
/// 自己粘进去的是不是一整段。
fn window_of(chars: &[char], cursor: usize, width: usize, secret: bool) -> (String, usize) {
    let shown: Vec<char> = if secret {
        vec!['•'; chars.len()]
    } else {
        chars.to_vec()
    };
    if width == 0 {
        return (String::new(), 0);
    }
    // 从光标往回数，留一列给光标自己。
    let mut start = cursor.min(shown.len());
    let mut used = 0usize;
    while start > 0 {
        let w = char_width(shown[start - 1]).max(1);
        if used + w + 1 > width {
            break;
        }
        used += w;
        start -= 1;
    }
    let mut text = String::new();
    let mut col = 0usize;
    let mut cursor_col = None;
    for (i, c) in shown.iter().enumerate().skip(start) {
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
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn row(
        name: &str,
        model: &str,
        url: &str,
        protocol: &str,
        window: u64,
        ready: bool,
    ) -> ModelRowView {
        ModelRowView {
            name: name.into(),
            base_url: url.into(),
            model: model.into(),
            protocol: protocol.into(),
            context_window: window,
            auth_mode: "api_key".into(),
            ready,
            saved: ready,
            active: false,
        }
    }

    fn presets() -> Vec<ModelRowView> {
        vec![
            row(
                "deepseek",
                "deepseek-flash",
                "https://api.deepseek.com/anthropic",
                "anthropic",
                670_000,
                false,
            ),
            row(
                "openai",
                "gpt-4.1",
                "https://api.openai.com/v1",
                "openai",
                128_000,
                false,
            ),
        ]
    }

    fn codex_row(ready: bool) -> ModelRowView {
        let mut row = row(
            "codex-subscription",
            "gpt-5.3-codex",
            "https://chatgpt.com/backend-api/codex",
            "responses",
            200_000,
            ready,
        );
        row.auth_mode = "codex_subscription".into();
        row
    }

    #[test]
    fn editing_prefills_and_locks_identity_without_exposing_a_key() {
        let row = presets().remove(0);
        let mut form = SetupForm::edit(7, row.clone());
        assert_eq!(form.value(NAME), row.name);
        assert_eq!(form.value(MODEL), row.model);
        assert_eq!(form.value(API_KEY), "");
        form.sel = NAME;
        typed(&mut form, "renamed");
        form.paste("other");
        form.handle(KeyCode::Backspace, false);
        form.handle(KeyCode::Delete, false);
        assert_eq!(form.value(NAME), row.name);
        form.set_rows(Vec::new());
        assert_eq!(form.value(MODEL), row.model);
        assert_eq!(form.profile().unwrap().name, row.name);
    }

    fn typed(form: &mut SetupForm, text: &str) {
        for c in text.chars() {
            form.handle_key(key(KeyCode::Char(c)));
        }
    }

    fn filled() -> SetupForm {
        let mut form = SetupForm::new(7);
        form.set_rows(presets());
        typed(&mut form, "deepseek");
        form
    }

    #[test]
    fn a_name_that_matches_a_row_fills_the_untouched_fields() {
        let form = filled();
        assert_eq!(form.value(NAME), "deepseek");
        assert_eq!(form.value(BASE_URL), "https://api.deepseek.com/anthropic");
        assert_eq!(form.value(MODEL), "deepseek-flash");
        assert_eq!(form.value(PROTOCOL), "anthropic");
        assert_eq!(form.value(WINDOW), "670000");
    }

    #[test]
    fn codex_subscription_has_a_real_channel_in_the_setup_form() {
        let mut form = SetupForm::new(7);
        form.set_rows(vec![codex_row(true)]);
        assert_eq!(form.value(AUTH_MODE), "codex_subscription");
        assert_eq!(form.value(PROTOCOL), "responses");
        assert_eq!(
            form.value(BASE_URL),
            "https://chatgpt.com/backend-api/codex"
        );
        assert_eq!(form.value(MODEL), "gpt-5.3-codex");

        form.sel = API_KEY;
        typed(&mut form, "this-must-not-be-stored");
        assert_eq!(
            form.value(API_KEY),
            "",
            "subscription credentials come from codex login"
        );
        let SetupAction::Save(profile) = form.handle_key(key(KeyCode::Enter)) else {
            panic!("a complete Codex profile should save");
        };
        assert_eq!(profile.auth_mode, "codex_subscription");
        assert_eq!(profile.protocol, "responses");
        assert!(profile.api_key.is_empty());

        let printed: String = form
            .lines(120)
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.to_string())
            .collect();
        assert!(printed.contains("saving…"), "{printed}");
        assert!(printed.contains("bearer tokens never enter"), "{printed}");
    }

    #[test]
    fn codex_setup_reuses_an_existing_login_without_running_login_again() {
        let mut rows = presets();
        rows.push(codex_row(true));
        let mut form = SetupForm::new(7);
        form.set_rows(rows);
        typed(&mut form, "deepseek");
        form.sel = AUTH_MODE;
        form.handle_key(key(KeyCode::Right));

        assert_eq!(
            form.value(BASE_URL),
            "https://chatgpt.com/backend-api/codex"
        );
        assert_eq!(form.value(MODEL), "gpt-5.3-codex");
        assert_eq!(form.value(PROTOCOL), "responses");
        assert_eq!(form.value(WINDOW), "200000");

        let printed: String = form
            .lines(120)
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.to_string())
            .collect();
        assert!(printed.contains("[ Use existing login ]"), "{printed}");
        assert!(!printed.contains("base URL"), "{printed}");
        assert!(!printed.contains("protocol"), "{printed}");
        assert!(!printed.contains("model id"), "{printed}");
        assert!(!printed.contains("context window"), "{printed}");
        assert!(!printed.contains("api.deepseek.com"), "{printed}");

        form.sel = API_KEY;
        let SetupAction::Save(profile) = form.handle_key(key(KeyCode::Enter)) else {
            panic!("an existing Codex login should be reused instead of launching login");
        };
        assert_eq!(profile.name, "deepseek");
        assert_eq!(profile.base_url, "https://chatgpt.com/backend-api/codex");
        assert_eq!(profile.model, "gpt-5.3-codex");
        assert_eq!(profile.protocol, "responses");
        assert!(profile.api_key.is_empty());
    }

    #[test]
    fn codex_setup_preserves_the_currently_selected_discovered_model() {
        let mut row = codex_row(true);
        row.model = "gpt-5.6-sol".into();
        let mut form = SetupForm::new(7);
        form.set_rows(vec![row]);
        assert_eq!(form.value(NAME), "codex-subscription");
        assert_eq!(form.value(MODEL), "gpt-5.6-sol");

        form.sel = API_KEY;
        let SetupAction::Save(profile) = form.handle_key(key(KeyCode::Enter)) else {
            panic!("an existing Codex login should save the selected model");
        };
        assert_eq!(profile.model, "gpt-5.6-sol");
    }

    #[test]
    fn codex_setup_exposes_a_login_action_when_no_login_is_detected() {
        let mut form = SetupForm::new(7);
        form.set_rows(vec![codex_row(false)]);
        form.sel = API_KEY;
        let printed: String = form
            .lines(120)
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.to_string())
            .collect();
        assert!(printed.contains("[ Login ]"), "{printed}");

        assert_eq!(form.handle_key(key(KeyCode::Enter)), SetupAction::Login);
    }

    #[test]
    fn switching_to_codex_subscription_clears_an_api_key_and_forces_responses() {
        let mut form = filled();
        form.sel = API_KEY;
        typed(&mut form, "placeholder-never-persist");
        form.sel = AUTH_MODE;
        form.handle_key(key(KeyCode::Right));
        assert_eq!(form.value(AUTH_MODE), "codex_subscription");
        assert_eq!(form.value(API_KEY), "");
        assert_eq!(form.profile().unwrap().protocol, "responses");
    }

    #[test]
    fn a_field_the_user_touched_is_not_overwritten_by_a_later_name() {
        // 先把 URL 改成自己的网关，再把名字改成预设名——改过的 URL 不能被冲掉。
        let mut form = SetupForm::new(7);
        form.set_rows(presets());
        form.sel = BASE_URL;
        typed(&mut form, "https://gateway.internal/anthropic");
        form.sel = NAME;
        typed(&mut form, "openai");
        assert_eq!(form.value(BASE_URL), "https://gateway.internal/anthropic");
        // 没碰过的格子照常跟着名字走。
        assert_eq!(form.value(MODEL), "gpt-4.1");
        assert_eq!(form.value(PROTOCOL), "openai");
    }

    #[test]
    fn typing_over_a_prefilled_name_replaces_it_instead_of_appending() {
        // 表单打开时名字是按在用的那个档起好头的（给已有档补 key 是最常见的用法）。
        // 但想新建一个档的人会直接把名字敲进去——接着写的结局是 `deepseekwork`。
        let mut form = SetupForm::new(7);
        form.set_rows(presets());
        assert_eq!(form.value(NAME), "deepseek");
        typed(&mut form, "work");
        assert_eq!(form.value(NAME), "work");
        assert_eq!(
            form.value(BASE_URL),
            "https://api.deepseek.com/anthropic",
            "其余格子留在原地，可改"
        );
        // 退格**不**整格清空：想改一个字符的人期望的是少一个字符。
        let mut form = SetupForm::new(7);
        form.set_rows(presets());
        form.sel = WINDOW;
        form.handle_key(key(KeyCode::Backspace));
        assert_eq!(form.value(WINDOW), "67000");
    }

    #[test]
    fn the_list_arriving_late_still_fills_the_form() {
        // 表单先开、清单后到（清单是一次往返）。用户已经打了名字，剩下的格子要补上。
        let mut form = SetupForm::new(7);
        typed(&mut form, "openai");
        assert_eq!(form.value(BASE_URL), "", "nothing to fill from yet");
        form.set_rows(presets());
        assert_eq!(form.value(BASE_URL), "https://api.openai.com/v1");
        assert_eq!(form.value(MODEL), "gpt-4.1");
    }

    #[test]
    fn a_fresh_form_seeds_the_name_from_the_backend() {
        // 全新机器：没有任何存过的档，名字起成第一个预设（REPL 的 preset_hint 同义）。
        let mut form = SetupForm::new(7);
        form.set_rows(presets());
        assert_eq!(form.value(NAME), "deepseek");
        assert_eq!(form.value(MODEL), "deepseek-flash");
        // 在用的那个优先于"第一个"。
        let mut rows = presets();
        rows[1].active = true;
        let mut form = SetupForm::new(7);
        form.set_rows(rows);
        assert_eq!(form.value(NAME), "openai");
    }

    #[test]
    fn enter_walks_the_fields_and_saves_on_the_last_one() {
        let mut form = filled();
        form.sel = API_KEY;
        typed(&mut form, "placeholder-test");
        let action = form.handle_key(key(KeyCode::Enter));
        match action {
            SetupAction::Save(profile) => {
                assert_eq!(profile.name, "deepseek");
                assert_eq!(profile.api_key, "placeholder-test");
                assert_eq!(profile.protocol, "anthropic");
                assert_eq!(profile.context_window, 670_000);
                assert_eq!(profile.base_url, "https://api.deepseek.com/anthropic");
            }
            other => panic!("expected Save, got {other:?}"),
        }
        // 提交之后表单进入 saving 态：再敲键不改内容（后端正在存这一份）。
        typed(&mut form, "x");
        assert_eq!(form.value(API_KEY), "placeholder-test");
        assert!(form.saving);
    }

    #[test]
    fn enter_in_the_middle_only_moves_on() {
        let mut form = filled();
        assert_eq!(form.sel, NAME);
        assert_eq!(form.handle_key(key(KeyCode::Enter)), SetupAction::Editing);
        assert_eq!(form.sel, AUTH_MODE);
        assert!(
            form.error.is_none(),
            "walking the fields is not a validation failure"
        );
    }

    #[test]
    fn a_bad_window_keeps_the_form_open_and_says_why() {
        let mut form = filled();
        form.sel = WINDOW;
        form.handle_key(key(KeyCode::Backspace));
        typed(&mut form, "x");
        form.sel = API_KEY;
        assert_eq!(form.handle_key(key(KeyCode::Enter)), SetupAction::Editing);
        assert!(!form.saving, "it must not be sent");
        let error = form.error.clone().expect("an error");
        assert!(error.contains("window"), "{error}");
        // 改回一个数就能存。
        form.sel = WINDOW;
        for _ in 0..form.value(WINDOW).chars().count() {
            form.handle_key(key(KeyCode::Backspace));
        }
        typed(&mut form, "128000");
        form.sel = API_KEY;
        assert!(matches!(
            form.handle_key(key(KeyCode::Enter)),
            SetupAction::Save(_)
        ));
        // 0 也不行：那是"没有窗口"，不是"默认窗口"。
        let mut form = filled();
        form.sel = WINDOW;
        for _ in 0..form.value(WINDOW).chars().count() {
            form.handle_key(key(KeyCode::Backspace));
        }
        typed(&mut form, "0");
        form.sel = API_KEY;
        assert_eq!(form.handle_key(key(KeyCode::Enter)), SetupAction::Editing);
        assert!(
            form.error.as_deref().unwrap().contains("greater than zero"),
            "{:?}",
            form.error
        );
    }

    #[test]
    fn a_missing_name_or_url_is_named_in_the_error() {
        let mut form = SetupForm::new(1);
        form.sel = API_KEY;
        let SetupAction::Editing = form.handle_key(key(KeyCode::Enter)) else {
            panic!("an empty form must not save");
        };
        assert!(form.error.as_deref().unwrap().contains("name"));

        let mut form = SetupForm::new(1);
        typed(&mut form, "work");
        form.sel = MODEL;
        typed(&mut form, "m");
        form.sel = WINDOW;
        typed(&mut form, "1000");
        form.sel = API_KEY;
        assert_eq!(form.handle_key(key(KeyCode::Enter)), SetupAction::Editing);
        assert!(
            form.error.as_deref().unwrap().contains("base URL"),
            "{:?}",
            form.error
        );
    }

    #[test]
    fn escape_cancels_without_saving() {
        let mut form = filled();
        assert_eq!(form.handle_key(key(KeyCode::Esc)), SetupAction::Cancel);
        assert!(!form.saving);
    }

    #[test]
    fn the_protocol_field_is_a_three_value_toggle() {
        // 自由文本在这里是个坑：`Protocol::parse` 认不出来的会**静默**变成 anthropic。
        let mut form = filled();
        form.sel = PROTOCOL;
        form.handle_key(key(KeyCode::Right));
        assert_eq!(form.value(PROTOCOL), "openai");
        form.handle_key(key(KeyCode::Right));
        assert_eq!(form.value(PROTOCOL), "responses");
        form.handle_key(key(KeyCode::Left));
        assert_eq!(form.value(PROTOCOL), "openai");
        // 手打一个不认识的值时，发出去的仍是三个合法值之一。
        typed(&mut form, "zzz");
        assert_eq!(form.profile().unwrap().protocol, "anthropic");
    }

    #[test]
    fn the_key_is_masked_on_screen_but_travels_whole() {
        let mut form = filled();
        form.sel = API_KEY;
        typed(&mut form, "placeholder-live-1234");
        let printed: String = form
            .lines(100)
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.to_string())
            .collect();
        assert!(
            !printed.contains("placeholder-live-1234"),
            "a key on screen is a key in a screenshot:\n{printed}"
        );
        assert!(printed.contains("••••"), "{printed}");
        assert_eq!(form.profile().unwrap().api_key, "placeholder-live-1234");
    }

    #[test]
    fn an_empty_key_says_it_will_keep_the_saved_one() {
        // 用户改一个已经存过的档时，key 格子必然是空的（前端拿不到密钥）。空着提交是
        // **保留**那一把，不是清掉——屏幕上得说清楚。
        let mut form = SetupForm::new(7);
        form.set_rows(vec![row("work", "m", "https://x", "anthropic", 1000, true)]);
        assert_eq!(form.value(NAME), "work");
        form.sel = API_KEY;
        let printed: String = form
            .lines(100)
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.to_string())
            .collect();
        assert!(printed.contains("enter keeps it"), "{printed}");
        assert_eq!(
            form.profile().unwrap().api_key,
            "",
            "empty travels as empty; the backend keeps the saved one"
        );
    }

    #[test]
    fn a_pasted_key_lands_whole_in_the_focused_field() {
        let mut form = filled();
        form.sel = API_KEY;
        form.paste("placeholder-abc\n");
        assert_eq!(
            form.value(API_KEY),
            "placeholder-abc",
            "the newline is dropped, not turned into a space"
        );
        assert_eq!(form.profile().unwrap().api_key, "placeholder-abc");
    }

    #[test]
    fn wide_characters_travel_and_edit_by_character() {
        let mut form = SetupForm::new(1);
        form.sel = NAME;
        typed(&mut form, "网关");
        assert_eq!(form.value(NAME), "网关");
        form.handle_key(key(KeyCode::Backspace));
        assert_eq!(form.value(NAME), "网");
        let (text, col) = window_of(&"网关".chars().collect::<Vec<_>>(), 2, 10, false);
        assert_eq!(text, "网关");
        assert_eq!(col, 4, "two CJK characters occupy four columns");
    }
}
