#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

use gpui::component::{
    ActiveTheme, Disableable, Root, Sizable, Theme, ThemeMode,
    button::{Button, ButtonVariants},
    input::{InputEvent, InputState, Textarea, TextareaState},
    text::TextView,
};
use gpui::prelude::*;
use gpui::*;
use gpui_kit as gpui;
use modu_app::{
    model::{MAX_SESSIONS, Session, pending_workspace},
    preferences::{Appearance, Preferences},
    transport::{Connection, Update},
};
use modu_protocol::{ApprovalChoice, Event, Op, PlanItemStatus, QuestionAnswer};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

mod brand;
mod conversation;
mod desktop_diff;
mod desktop_history;
mod desktop_status;
mod diff_view;
mod model_settings;
mod removal;
mod settings;
mod ui;

gpui::actions!(
    modu,
    [Quit, Send, Stop, ToggleSidebar, ToggleDetails, NewSession]
);

struct Options {
    endpoint: Option<String>,
    workspace: String,
    theme: Option<Appearance>,
    stress: bool,
    smoke: bool,
    auto_start: bool,
    render_qa: bool,
    narrow_qa: bool,
    status_qa: bool,
}

impl Options {
    fn parse() -> Result<Self, String> {
        let mut out = Self {
            endpoint: None,
            workspace: Preferences::load()
                .workspace
                .filter(|p| std::path::Path::new(p).is_dir())
                .unwrap_or_else(modu_app::runtime::default_workspace),
            theme: None,
            stress: false,
            smoke: false,
            auto_start: false,
            render_qa: false,
            narrow_qa: false,
            status_qa: false,
        };
        let mut demo = false;
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--socket" | "--pipe" => out.endpoint = Some(args.next().ok_or("缺少 endpoint")?),
                "--workspace" => out.workspace = args.next().ok_or("缺少项目路径")?,
                "--theme" => {
                    out.theme = Some(match args.next().as_deref() {
                        Some("light") => Appearance::Light,
                        Some("dark") => Appearance::Dark,
                        Some("system") => Appearance::System,
                        _ => return Err("theme: light|dark|system".into()),
                    })
                }
                "--stress" => out.stress = true,
                "--smoke" => out.smoke = true,
                "--demo" => demo = true,
                "--render-qa" => {
                    demo = true;
                    out.render_qa = true;
                }
                "--qa-narrow" => {
                    demo = true;
                    out.render_qa = true;
                    out.narrow_qa = true;
                }
                "--status-qa" => {
                    demo = true;
                    out.status_qa = true;
                }
                "--help" | "-h" => {
                    println!(
                        "modu-app [--demo] [--socket PATH | --pipe NAME] [--workspace PATH] [--theme light|dark|system] [--stress] [--smoke]\n默认连接真实本地服务，必要时启动同包 modu-server --approvals=ask。--demo 显式启用本地演示。"
                    );
                    std::process::exit(0);
                }
                _ => return Err(format!("未知参数: {arg}")),
            }
        }
        if out.endpoint.is_some() && (demo || out.stress || out.smoke) {
            return Err("--stress/--smoke 仅用于本地演示".into());
        }
        if out.endpoint.is_none() && !demo && !out.stress && !out.smoke {
            out.endpoint = Some(modu_app::runtime::default_endpoint());
            out.auto_start = true;
        }
        if !std::path::Path::new(&out.workspace).is_dir() || out.workspace == "/" {
            return Err("请选择有效的项目文件夹，不能使用文件系统根目录".into());
        }
        Ok(out)
    }
}

struct Desktop {
    removal: Option<removal::Removal>,
    last_removed: Option<removal::Removal>,
    model_editor: model_settings::ModelEditor,
    model_switch_pending: Option<u64>,
    model_operation_uncertain: bool,
    diff: desktop_diff::DiffState,
    history_open: bool,
    history_catalog_page: usize,
    history_rows: Vec<modu_protocol::SessionSummary>,
    history_loading: bool,
    history_error: Option<String>,
    pending_restore: Option<(usize, String)>,
    effort_menu: bool,
    sessions: Vec<Session>,
    active: usize,
    composer: Entity<TextareaState>,
    drafts: Vec<String>,
    list: ListState,
    list_session: usize,
    list_first: usize,
    preferences: Preferences,
    sidebar: bool,
    sidebar_resizing: bool,
    /// Width when the current divider drag started. Used to skip a save on a click.
    sidebar_drag_start: f32,
    session_menu: Option<usize>,
    renaming: Option<usize>,
    rename_input: Entity<InputState>,
    details: bool,
    detail_tab: usize,
    workspace: String,
    endpoint: Option<String>,
    connection: Option<Connection>,
    connected: bool,
    /// True while this window is starting or dialing the bundled service.
    booting: bool,
    connection_generation: usize,
    status: String,
    demo_generation: Vec<usize>,
    started: Instant,
    rendered: bool,
    auto_start: bool,
    /// Version reported by the bundled `modu-server`, not the desktop crate.
    harness_version: Option<String>,
    settings: bool,
    settings_tab: usize,
    model_menu: bool,
    question_selections: Vec<Vec<usize>>,
    question_key: Option<(usize, u64)>,
    _subscriptions: Vec<Subscription>,
}

impl Desktop {
    fn new(
        options: Options,
        started: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("描述任务，或提出问题…")
                .auto_grow(2, 7)
                .submit_on_enter(true)
        });
        let mut preferences = Preferences::load();
        preferences.normalize();
        if let Some(theme) = options.theme {
            preferences.appearance = theme;
        }
        let rename_input = cx.new(|cx| InputState::new(window, cx).placeholder("会话名称"));
        let composer_subscription = cx.observe(&composer, |_, _, cx| cx.notify());
        let rename_subscription = cx.observe(&rename_input, |_, _, cx| cx.notify());
        // 仅处理输入组件确认后的 Enter 事件，不拦截原始按键或 IME 候选确认。
        let composer_enter = cx.subscribe_in(
            &composer,
            window,
            |this, composer, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary, shift } = event {
                    if this
                        .preferences
                        .send_shortcut
                        .should_send(*secondary, *shift)
                    {
                        this.send(window, cx);
                    } else if !shift {
                        // Shift+Enter 已由组件插入换行；其他非发送组合在选区处换行。
                        composer.update(cx, |input, cx| input.replace("\n", window, cx));
                    }
                }
            },
        );
        let rename_enter = cx.subscribe_in(
            &rename_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.commit_rename(window, cx);
                }
            },
        );
        let mut this = Self {
            removal: None,
            last_removed: None,
            model_editor: model_settings::ModelEditor::new(window, cx),
            model_switch_pending: None,
            model_operation_uncertain: false,
            diff: Default::default(),
            history_open: false,
            history_catalog_page: 0,
            history_rows: vec![],
            history_loading: false,
            history_error: None,
            pending_restore: None,
            effort_menu: false,
            sessions: vec![Session::new("开始一个任务", None)],
            active: 0,
            composer,
            drafts: vec![String::new()],
            list: ListState::new(0, ListAlignment::Top, px(400.)),
            list_session: 0,
            list_first: 0,
            preferences,
            sidebar: true,
            sidebar_resizing: false,
            sidebar_drag_start: 0.,
            session_menu: None,
            renaming: None,
            rename_input,
            details: false,
            detail_tab: 0,
            workspace: options.workspace,
            endpoint: options.endpoint,
            connection: None,
            connected: false,
            booting: false,
            connection_generation: 0,
            status: "本地演示 · 不会调用模型或执行命令".into(),
            demo_generation: vec![0],
            started,
            rendered: false,
            auto_start: options.auto_start,
            harness_version: modu_app::runtime::bundled_harness_version(),
            settings: false,
            settings_tab: 0,
            model_menu: false,
            question_selections: vec![],
            question_key: None,
            _subscriptions: vec![
                composer_subscription,
                composer_enter,
                rename_subscription,
                rename_enter,
            ],
        };
        this.set_theme(window, cx);
        cx.spawn_in(window, async move |view, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if view
                    .update_in(cx, |this, _, cx| {
                        if this
                            .sessions
                            .iter()
                            .any(|s| !s.hidden && s.activity.needs_tick())
                        {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        this.sessions[0].workspace = this.workspace.clone();
        cx.set_reduce_motion(this.preferences.reduce_motion);
        this._subscriptions
            .push(cx.observe_window_appearance(window, |this, window, cx| {
                if this.preferences.appearance == Appearance::System {
                    this.set_theme(window, cx);
                }
            }));
        if this.endpoint.is_some() {
            this.connect(window, cx);
        } else {
            this.sessions[0].title = "新会话".into();
            if options.render_qa {
                this.sessions[0].title = "Markdown 渲染样例 · 演示".into();
                this.sessions[0]
                    .transcript
                    .add("你", "展示中文、列表、引用、代码与表格的排版。".into());
                this.sessions[0]
                    .transcript
                    .push(conversation::RENDER_QA_MARKDOWN.into());
            }
            if options.stress {
                this.stress();
            }
            if options.status_qa {
                let session = &mut this.sessions[0];
                session.id = Some(0);
                session.begin("状态组件验收 · 显式演示，不执行真实任务".into());
                session.title = "运行状态验收 · 演示".into();
                session.apply(Event::PlanState {
                    session: 0,
                    items: vec![
                        modu_protocol::PlanItemView {
                            step: "读取项目结构".into(),
                            status: PlanItemStatus::Completed,
                        },
                        modu_protocol::PlanItemView {
                            step: "检查代码与测试".into(),
                            status: PlanItemStatus::InProgress,
                        },
                        modu_protocol::PlanItemView {
                            step: "汇总验证结果".into(),
                            status: PlanItemStatus::Pending,
                        },
                    ],
                });
                session.apply(Event::Delta {session:0,text:"[subagent #1 started d1 | 代码审查]\n[subagent #2 started d1 | 测试检查]\n[subagent #2 finished | 128 tokens]\n这是状态组件的显式演示样例。点击停止后可测试移除会话。".into()});
            }
            this.sync_list();
        }
        if options.smoke {
            cx.spawn_in(window, async move |view, cx| {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let _ = view.update_in(cx, |this, window, cx| {
                    this.composer.update(cx, |input, cx| {
                        input.set_value("验证中文流式输出与停止路径", window, cx)
                    });
                    this.send(window, cx);
                });
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let _ = view.update_in(cx, |this, window, cx| {
                    this.stop(cx);
                    this.preferences.appearance = Appearance::Dark;
                    this.set_theme(window, cx);
                    this.stress();
                    this.sync_list();
                    cx.notify();
                    eprintln!(
                        "SMOKE: theme=dark messages={} bytes={} stopped={}",
                        this.sessions[0].transcript.messages.len(),
                        this.sessions[0].transcript.bytes,
                        !this.sessions[0].busy
                    );
                });
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let _ = cx.update(|_, cx| cx.quit());
            })
            .detach();
        }
        this
    }

    fn set_theme(&self, window: &mut Window, cx: &mut Context<Self>) {
        let system_dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        Theme::change(
            if self.preferences.appearance.is_dark(system_dark) {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            },
            Some(window),
            cx,
        );
        // 亮度阶梯分开画布、侧栏、面板和弹层；细线做边界。主按钮反色，靛蓝只用于焦点、选中标记和链接。
        let dark = self.preferences.appearance.is_dark(system_dark);
        let theme = Theme::global_mut(cx);
        let palette = self.preferences.background.palette(dark);
        let paint = |hex: u32| -> Hsla { rgb(hex).into() };
        let canvas = paint(palette.canvas);
        let sidebar = paint(palette.sidebar);
        let surface = paint(palette.surface);
        let elevated = paint(palette.elevated);
        let hairline = paint(palette.hairline);
        let ink = paint(palette.ink);
        let muted_ink = paint(palette.muted_ink);
        let selected = paint(palette.selected);
        let signal = paint(palette.signal);
        let signal_hover = paint(palette.signal_hover);
        let primary = paint(palette.primary);
        let primary_ink = paint(palette.primary_ink);
        let primary_hover = paint(palette.primary_hover);
        let primary_active = paint(palette.primary_active);
        theme.background = canvas;
        theme.foreground = ink;
        theme.muted = surface;
        theme.muted_foreground = muted_ink;
        theme.border = hairline;
        theme.input = elevated;
        theme.window_border = hairline;
        theme.font_size = px(self.preferences.font_size as f32);
        theme.mono_font_size = px(self.preferences.code_font_size as f32);
        theme.radius = px(8.);
        theme.radius_lg = px(12.);
        theme.shadow = false;
        theme.accent = selected;
        theme.accent_foreground = ink;
        theme.sidebar = sidebar;
        theme.sidebar_foreground = ink;
        theme.sidebar_border = hairline;
        theme.sidebar_accent = selected;
        theme.sidebar_accent_foreground = ink;
        theme.sidebar_primary = primary;
        theme.sidebar_primary_foreground = primary_ink;
        theme.primary = primary;
        theme.primary_foreground = primary_ink;
        theme.primary_hover = primary_hover;
        theme.primary_active = primary_active;
        theme.secondary = surface;
        theme.secondary_foreground = ink;
        theme.secondary_hover = elevated;
        theme.secondary_active = selected;
        theme.button = surface;
        theme.button_hover = elevated;
        theme.button_active = selected;
        theme.button_foreground = ink;
        theme.button_primary = primary;
        theme.button_primary_hover = primary_hover;
        theme.button_primary_active = primary_active;
        theme.button_primary_foreground = primary_ink;
        theme.button_secondary = surface;
        theme.button_secondary_hover = elevated;
        theme.button_secondary_active = selected;
        theme.button_secondary_foreground = ink;
        theme.ring = signal;
        theme.link = signal;
        theme.link_hover = signal_hover;
        theme.link_active = signal;
        theme.caret = signal;
        theme.drag_border = signal;
        theme.progress_bar = signal;
        theme.selection = signal.opacity(0.28);
        theme.colors.list = canvas;
        theme.list_hover = surface;
        theme.list_active = selected;
        theme.list_active_border = signal;
        theme.list_even = sidebar;
        theme.list_head = surface;
        theme.popover = elevated;
        theme.popover_foreground = ink;
        theme.title_bar = canvas;
        theme.title_bar_border = hairline;
        theme.status_bar = canvas;
        theme.status_bar_border = hairline;
        theme.tab = canvas;
        theme.tab_foreground = muted_ink;
        theme.tab_active = selected;
        theme.tab_active_foreground = ink;
        theme.tab_bar = canvas;
        theme.tab_bar_segmented = surface;
        theme.table = canvas;
        theme.table_head = surface;
        theme.table_head_foreground = ink;
        theme.table_hover = selected;
        theme.table_active = selected;
        theme.table_active_border = signal;
        theme.table_even = sidebar;
        theme.table_row_border = hairline;
        theme.table_foot = surface;
        theme.table_foot_foreground = muted_ink;
        theme.group_box = surface;
        theme.group_box_foreground = ink;
        theme.skeleton = surface;
        theme.scrollbar = canvas;
        theme.scrollbar_thumb = hairline;
        theme.scrollbar_thumb_hover = muted_ink;
        let (danger, danger_hover, danger_active, success, warning, warning_ink) = if dark {
            (0xe15d5d, 0xc94e4e, 0xa83e3e, 0x3cb887, 0xd7a441, 0x1a1408)
        } else {
            (0xd14343, 0xb83838, 0x9a2e2e, 0x1c8a58, 0xa97812, 0xffffff)
        };
        theme.danger = paint(danger);
        theme.danger_hover = paint(danger_hover);
        theme.danger_active = paint(danger_active);
        theme.danger_foreground = paint(0xffffff);
        theme.button_danger = paint(danger);
        theme.button_danger_hover = paint(danger_hover);
        theme.button_danger_active = paint(danger_active);
        theme.button_danger_foreground = paint(0xffffff);
        theme.success = paint(success);
        theme.success_hover = paint(success);
        theme.success_active = paint(success);
        theme.success_foreground = paint(0xffffff);
        theme.warning = paint(warning);
        theme.warning_hover = paint(warning);
        theme.warning_active = paint(warning);
        theme.warning_foreground = paint(warning_ink);
        theme.info = signal;
        theme.info_hover = signal_hover;
        theme.info_active = signal;
        theme.info_foreground = paint(0xffffff);
        theme.button_info = signal;
        theme.button_info_hover = signal_hover;
        theme.button_info_active = signal;
        theme.button_info_foreground = paint(0xffffff);
        theme.red = paint(danger);
        theme.green = paint(success);
        theme.blue = signal;
        let colors = theme.colors;
        theme.tokens = gpui::component::ThemeTokens::from(colors);
        Theme::sync_base(cx);
        cx.set_window_appearance(match self.preferences.appearance {
            Appearance::Light => Some(WindowAppearance::Light),
            Appearance::Dark => Some(WindowAppearance::Dark),
            Appearance::System => None,
        });
        cx.notify();
    }

    fn sync_list(&mut self) {
        let messages = &self.sessions[self.active].transcript.messages;
        let count = messages.len();
        let first = messages.front().map_or(0, |m| m.id);
        if self.list_session != self.active {
            self.list.reset(count);
        } else {
            let follow = self.list.is_scrolled_to_end().unwrap_or(true);
            let removed = first
                .saturating_sub(self.list_first)
                .min(self.list.item_count());
            if removed > 0 {
                self.list.splice(0..removed, 0);
            }
            let old = self.list.item_count();
            if count > old {
                self.list.splice(old..old, count - old);
            }
            if count < old {
                self.list.splice(count..old, 0);
            }
            if count > 0 {
                let anchor = self.list.logical_scroll_top();
                self.list.splice(count - 1..count, 1);
                if !follow {
                    self.list.scroll_to(anchor);
                }
            }
            if follow {
                self.list.scroll_to_end();
            }
        }
        self.list_session = self.active;
        self.list_first = first;
    }

    fn submit(&mut self, op: Op) -> bool {
        if !self.connected {
            self.status = "连接不可用；操作未发送，请先重新连接".into();
            return false;
        }
        if let Some(connection) = &self.connection {
            if let Err(e) = connection.commands.try_send(op) {
                self.status = format!("发送失败，请重试：{e}");
                return false;
            }
            true
        } else {
            self.status = "尚未连接服务".into();
            false
        }
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(endpoint) = self.endpoint.clone() else {
            return;
        };
        self.connection_generation += 1;
        // All connection replacement paths (including creation failures) must
        // invalidate numeric IDs; the protocol has no server epoch handshake.
        for session in &mut self.sessions {
            if session.id.is_some() {
                session.detach();
            }
        }
        let generation = self.connection_generation;
        let connection = Connection::connect_managed(endpoint, self.auto_start);
        let updates = connection.updates.clone();
        self.connection = Some(connection);
        self.connected = false;
        self.booting = true;
        self.status = if self.auto_start {
            "正在启动内置服务…".into()
        } else {
            "正在连接本地服务…".into()
        };
        cx.spawn_in(window, async move |view, cx| {
            while let Ok(first) = updates.recv().await {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let mut batch = vec![first];
                while batch.len() < 128 {
                    match updates.try_recv() {
                        Ok(item) => batch.push(item),
                        Err(_) => break,
                    }
                }
                let result = view.update_in(cx, |this, _, cx| {
                    if this.connection_generation != generation {
                        return;
                    }
                    for update in batch {
                        this.on_update(update);
                    }
                    this.sync_list();
                    cx.notify();
                });
                if result.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_update(&mut self, update: Update) {
        match update {
            Update::Connected => {
                self.booting = false;
                self.connected = true;
                self.status = "已连接 · 真实 harness".into();
                if self.sessions.iter().all(|s| s.archived) {
                    if self.sessions.len() >= MAX_SESSIONS
                        && !self.sessions.iter().any(|s| s.hidden)
                    {
                        self.status =
                            "已连接，但窗口已保留 16 个只读会话；请重新打开 App 创建新会话。"
                                .into();
                        return;
                    }
                    let mut session = Session::new("重新连接后的新会话", None);
                    session.workspace = self.workspace.clone();
                    if let Some(index) = self.sessions.iter().position(|s| s.hidden) {
                        self.sessions[index] = session;
                        self.drafts[index].clear();
                        self.demo_generation[index] += 1;
                        if self.sessions[self.active].hidden {
                            self.active = index;
                        }
                    } else {
                        self.sessions.push(session);
                        self.drafts.push(String::new());
                        self.demo_generation.push(0);
                    }
                }
                if let Some(cwd) = pending_workspace(&self.sessions).map(str::to_owned)
                    && !self.submit(Op::CreateSession {
                        cwd,
                        model: String::new(),
                    })
                {
                    self.booting = false;
                    self.connected = false;
                }
            }
            Update::Disconnected(reason) => {
                self.model_switch_pending = None;
                self.model_operation_uncertain = false;
                if self.model_editor.pending.take().is_some() {
                    self.model_editor.error =
                        Some("连接中断，保存状态未知；请重连并刷新模型列表后确认。".into());
                    self.model_editor.message = None;
                }
                if self.model_editor.delete_pending.take().is_some() {
                    self.model_editor.delete_confirm = None;
                    self.model_editor.error =
                        Some("连接中断，删除状态未知；请重连并刷新模型列表后确认。".into());
                    self.model_editor.message = None;
                }
                self.history_loading = false;
                self.pending_restore = None;
                for s in &mut self.sessions {
                    s.history.loading = false;
                    s.history.pending = None;
                    if s.history.restoring {
                        s.detach();
                    }
                }
                self.booting = false;
                self.connected = false;
                // 断线不代表服务端停止；旧ID只读归档，绝不在新连接误用。
                self.status = format!("连接中断，服务端状态未知：{reason}");
                for s in &mut self.sessions {
                    if s.id.is_some() {
                        s.detach();
                    }
                }
            }
            Update::Event(Event::SessionCreated { session }) => {
                if let Some(item) = self
                    .sessions
                    .iter_mut()
                    .find(|s| s.id.is_none() && !s.archived)
                {
                    item.id = Some(session);
                    item.error = None;
                }
                self.submit(Op::ListModels { session });
                self.submit(Op::GetPlan { session });
                self.submit(Op::SetEffort {
                    session,
                    level: self.preferences.effort.clone(),
                });
                self.refresh_history();
                if let Some((index, id)) = self.pending_restore.clone()
                    && self.sessions[index].id == Some(session)
                    && !self.submit(Op::ResumeSession { session, id })
                {
                    self.sessions[index].history.loading = false;
                    self.sessions[index].detach();
                    self.pending_restore = None;
                }
            }
            Update::Event(Event::SessionsListed { mut sessions, .. }) => {
                sessions.retain(|s| !self.preferences.removed_history.contains(&s.id));
                for row in &mut sessions {
                    if let Some(title) = self.preferences.session_titles.get(&row.id) {
                        row.title = title.clone();
                    }
                }
                sessions.sort_by_key(|a| std::cmp::Reverse(a.updated_at_ms));
                self.history_rows = sessions;
                self.history_catalog_page = self
                    .history_catalog_page
                    .min(self.history_rows.len().saturating_sub(1) / 20);
                self.history_loading = false;
                self.history_error = None;
            }
            Update::Event(Event::SessionResumed {
                session,
                id,
                model,
                cwd,
            }) => {
                if let Some((index, expected)) = self.pending_restore.clone()
                    && expected == id
                    && self.sessions[index].id == Some(session)
                {
                    self.pending_restore = None;
                    let s = &mut self.sessions[index];
                    s.workspace = cwd.clone();
                    s.model = model;
                    s.history.source_id = Some(id);
                    s.history.restoring = false;
                    s.history.loading = false;
                    s.error = None;
                    s.phase = "历史已恢复".into();
                    if index == self.active {
                        self.workspace = cwd;
                    }
                    self.request_history_page(index, usize::MAX);
                    self.submit(Op::ListModels { session });
                    self.submit(Op::GetPlan { session });
                    self.submit(Op::SetEffort {
                        session,
                        level: self.preferences.effort.clone(),
                    });
                }
            }
            Update::Event(Event::HistoryPage {
                session,
                from,
                next,
                total,
                turns,
            }) => {
                if let Some(s) = self.sessions.iter_mut().find(|s| s.id == Some(session))
                    && s.history.accept(from, next, total)
                {
                    s.transcript = modu_app::history::transcript(turns);
                    s.phase = if next < total {
                        "正在浏览历史页"
                    } else {
                        "历史已恢复 · 可继续对话"
                    }
                    .into();
                    s.error = None;
                    self.list_session = usize::MAX;
                }
            }
            Update::Event(Event::Error {
                session: 0,
                message,
                ..
            }) => {
                self.booting = false;
                self.status = format!("创建会话失败：{message}；可重新连接重试");
                if let Some(session) = self
                    .sessions
                    .iter_mut()
                    .find(|s| s.id.is_none() && !s.archived)
                {
                    session.error = Some(message);
                }
                self.connected = false;
            }
            Update::Event(mut event) => {
                let id = event.session();
                let mut suppress_session_error = false;
                if self
                    .model_editor
                    .delete_pending
                    .as_ref()
                    .is_some_and(|(session, _)| *session == id)
                {
                    match &event {
                        Event::ModelDeleted { name, .. } => {
                            let expected = self
                                .model_editor
                                .delete_pending
                                .as_ref()
                                .map(|(_, pending)| pending.clone());
                            if expected
                                .as_ref()
                                .is_some_and(|pending| pending.eq_ignore_ascii_case(name))
                            {
                                let shown = name.clone();
                                self.model_editor.delete_pending = None;
                                self.model_editor.delete_confirm = None;
                                self.model_editor.error = None;
                                self.model_editor.message = Some(format!(
                                    "已删除模型「{shown}」。本机配置和凭据已移除，项目文件未改动。"
                                ));
                            }
                        }
                        Event::Error { message, fatal, .. } => {
                            let fatal = *fatal;
                            let message = message.clone();
                            self.model_editor.delete_pending = None;
                            self.model_editor.message = None;
                            if fatal {
                                self.model_operation_uncertain = true;
                                self.model_editor.error =
                                    Some("删除状态未知；请重新打开 App，刷新配置后再确认。".into());
                            } else {
                                self.model_editor.error =
                                    Some(modu_app::status::model_delete_error(&message));
                                suppress_session_error = true;
                            }
                        }
                        _ => {}
                    }
                }
                if matches!(&event, Event::Error { message, fatal, .. } if modu_app::status::model_error_is_uncertain(message, *fatal))
                    && (self.model_switch_pending == Some(id)
                        || self
                            .model_editor
                            .pending
                            .as_ref()
                            .is_some_and(|(session, _)| *session == id))
                {
                    // The protocol has no request IDs: an unrelated failure must
                    // not release the gate and let a delayed receipt confirm a new save.
                    self.model_operation_uncertain = true;
                    self.model_editor.error =
                        Some("模型操作状态未知；请重新打开 App，刷新配置后再修改。".into());
                }
                if self.model_switch_pending == Some(id)
                    && matches!(event, Event::ModelInUse { .. } | Event::Error { .. })
                {
                    self.model_switch_pending = None;
                }
                if self
                    .model_editor
                    .pending
                    .as_ref()
                    .is_some_and(|(session, _)| *session == id)
                {
                    match &event {
                        Event::ModelInUse { row, .. }
                            if self
                                .model_editor
                                .pending
                                .as_ref()
                                .is_some_and(|(_, name)| name.eq_ignore_ascii_case(&row.name)) =>
                        {
                            if let Some(s) = self.sessions.iter_mut().find(|s| s.id == Some(id)) {
                                if let Some(existing) = s
                                    .models
                                    .iter_mut()
                                    .find(|r| r.name.eq_ignore_ascii_case(&row.name))
                                {
                                    *existing = row.clone();
                                } else {
                                    s.models.push(row.clone());
                                }
                            }
                            self.model_editor.pending = None;
                            self.model_editor.clear_secret = true;
                            self.model_editor.message = Some("模型已保存并启用。".into());
                            self.model_editor.error = None;
                            self.submit(Op::ListModels { session: id });
                        }
                        Event::Error { fatal, message, .. } => {
                            let fatal = *fatal;
                            let message =
                                if modu_app::status::model_error_is_uncertain(message, fatal) {
                                    "模型保存未获确认；请重新打开 App，刷新配置后再修改。"
                                        .to_string()
                                } else {
                                    "模型尚未修改：会话忙，请稍后重试。".to_string()
                                };
                            self.model_editor.pending = None;
                            self.model_editor.message = None;
                            self.model_editor.error = Some(message.clone());
                            event = Event::Error {
                                session: id,
                                message,
                                fatal,
                            };
                        }
                        _ => {}
                    }
                }
                if let Event::Error { ref message, .. } = event {
                    if self.history_loading {
                        self.history_loading = false;
                        self.history_error = Some(message.clone());
                    }
                    if let Some(s) = self.sessions.iter_mut().find(|s| s.id == Some(id))
                        && s.history.loading
                    {
                        s.history.loading = false;
                        s.history.pending = None;
                        s.phase = "历史读取失败，可重试".into();
                    }
                    if self
                        .pending_restore
                        .as_ref()
                        .is_some_and(|(i, _)| self.sessions[*i].id == Some(id))
                    {
                        if let Some((i, _)) = &self.pending_restore {
                            self.sessions[*i].detach();
                            self.sessions[*i].phase = "历史恢复失败 · 此会话只读".into();
                            self.sessions[*i].error = Some(message.clone());
                        }
                        self.pending_restore = None;
                    }
                }
                if matches!(event, Event::EffortSet { .. })
                    && self.status.contains("推理")
                    && self.status.contains("确认")
                {
                    self.status.clear();
                }
                let changed_model = matches!(event, Event::ModelInUse { .. });
                let complete = matches!(event, Event::TurnComplete { .. });
                if !suppress_session_error
                    && let Some(session) = self.sessions.iter_mut().find(|s| s.id == Some(id))
                {
                    session.apply(event);
                }
                if complete {
                    self.submit(Op::GetPlan { session: id });
                    self.submit(Op::ListUndo { session: id });
                    self.refresh_history();
                    if let Some(index) = self
                        .sessions
                        .iter()
                        .position(|s| s.id == Some(id) && s.history.source_id.is_some())
                    {
                        self.request_history_page(index, usize::MAX);
                    }
                }
                if changed_model {
                    if let Some(s) = self.sessions.iter_mut().find(|s| s.id == Some(id)) {
                        s.effort = None;
                        s.effort_ladder.clear();
                    }
                    self.submit(Op::SetEffort {
                        session: id,
                        level: self.preferences.effort.clone(),
                    });
                }
            }
        }
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).value().to_string();
        if text.trim().is_empty()
            || self.removal.is_some()
            || self.settings
            || self.history_open
            || self.sessions[self.active].busy
            || !self.sessions[self.active].history_writable()
        {
            return;
        }
        if text.len() > 64 * 1024 {
            self.status = "输入超过 64 KiB，请拆分任务".into();
            cx.notify();
            return;
        }
        if self.endpoint.is_some() {
            let Some(session) = self.sessions[self.active].id.filter(|_| self.connected) else {
                self.status = "服务尚未就绪，输入已保留".into();
                cx.notify();
                return;
            };
            if !self.submit(Op::SendMessage {
                session,
                text: text.clone(),
            }) {
                cx.notify();
                return;
            }
        }
        self.sessions[self.active].begin(text);
        self.composer
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.sync_list();
        self.list.scroll_to_end();
        cx.notify();
        if self.endpoint.is_some() {
            return;
        }
        self.demo_generation[self.active] += 1;
        let generation = self.demo_generation[self.active];
        let index = self.active;
        cx.spawn_in(window, async move |view, cx| {
            let reply = "这是一段本地模拟回复，用于验证中文输入、逐段输出与滚动体验。\n\n界面已经收到你的消息。真实模式下，相同输入将通过本地 IPC 发给 Modu harness，由服务端管理模型调用、工具执行与审批。\n\n### 验证重点\n\n1. 输出期间界面保持可交互。\n2. 点击停止会取消本次模拟输出。\n3. 切换主题不会重置会话。\n\n**演示完成。这里没有执行真实任务。**";
            let chars = reply.chars().collect::<Vec<_>>();
            for chunk in chars.chunks(4) {
                cx.background_executor().timer(Duration::from_millis(45)).await;
                let text = chunk.iter().collect::<String>();
                let keep = view.update_in(cx, |this, _, cx| {
                    if generation != this.demo_generation[index] || !this.sessions[index].busy { return false; }
                    let session = &mut this.sessions[index];
                    session.transcript.delta(&text, !session.stream_started);
                    session.stream_started = true; session.phase = "正在回复 · 演示".into();
                    if index == this.active { this.sync_list(); }
                    cx.notify(); true
                }).unwrap_or(false);
                if !keep { return; }
            }
            let _ = view.update_in(cx, |this, _, cx| { if generation == this.demo_generation[index] { this.sessions[index].finish("演示完成"); cx.notify(); } });
        }).detach();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.endpoint.is_some() {
            if let Some(session) = self.sessions[self.active].id {
                self.submit(Op::Interrupt { session });
            }
        } else {
            self.demo_generation[self.active] += 1;
            self.sessions[self.active].finish("已停止");
        }
        cx.notify();
    }

    fn new_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.new_session_in(self.workspace.clone(), window, cx);
    }

    fn new_session_in(
        &mut self,
        workspace: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.sessions.len() >= MAX_SESSIONS && !self.sessions.iter().any(|s| s.hidden) {
            self.status = "当前已打开 16 个会话，请重新启动 App 释放窗口缓存".into();
            cx.notify();
            return false;
        }
        if self.endpoint.is_some() {
            if !self.connected || self.sessions.iter().any(|s| s.id.is_none() && !s.archived) {
                self.status = "请等待服务连接及会话创建完成，再打开项目或新建会话".into();
                cx.notify();
                return false;
            }
            if !self.submit(Op::CreateSession {
                cwd: workspace.clone(),
                model: String::new(),
            }) {
                cx.notify();
                return false;
            }
        }
        self.drafts[self.active] = self.composer.read(cx).value().to_string();
        let mut session = Session::new("新会话", None);
        session.workspace = workspace.clone();
        let slot = self.sessions.iter().position(|s| s.hidden);
        if let Some(index) = slot {
            self.sessions[index] = session;
            self.drafts[index].clear();
            self.demo_generation[index] += 1;
            self.active = index;
        } else {
            self.sessions.push(session);
            self.drafts.push(String::new());
            self.demo_generation.push(0);
            self.active = self.sessions.len() - 1;
        }
        self.workspace = workspace;
        self.list_session = usize::MAX;
        self.settings = false;
        self.history_open = false;
        self.diff.open = false;
        self.ensure_changes(window, cx);
        self.composer
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.sync_list();
        cx.notify();
        true
    }

    fn stress(&mut self) {
        if self.endpoint.is_some() {
            return;
        }
        self.demo_generation[self.active] += 1;
        self.sessions[self.active].finish("长历史演示已载入");
        let session = &mut self.sessions[self.active];
        session.title = "长历史 · 20,000 条消息".into();
        for i in 0..20_000 {
            session.transcript.add(if i % 2 == 0 { "你" } else { "Modu" }, format!("### 消息 {}\n\n这是长对话压力样本。只保留最近的有界窗口，并按可见区域排版。\n\n`Rust + GPUI · 中文滚动 · bounded history`", i + 1));
        }
    }

    fn approval(&mut self, allow: bool, cx: &mut Context<Self>) {
        let session = &self.sessions[self.active];
        if let (Some(id), Some(request)) = (session.id, session.approvals.front())
            && self.submit(Op::ApprovalResponse {
                session: id,
                request_id: request.id,
                decision: if allow {
                    ApprovalChoice::Once
                } else {
                    ApprovalChoice::Deny
                },
            })
        {
            self.sessions[self.active].approvals.pop_front();
        }
        cx.notify();
    }

    fn detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = &self.sessions[self.active];
        let muted = cx.theme().muted_foreground;
        let mut content = div().flex().flex_col().gap_4().p_5().text_sm();
        match self.detail_tab {
            0 => {
                return self.todo_status_view(cx);
            }
            3 => {
                return self.agent_status_view(cx);
            }
            1 => {
                content = content.child(div().font_weight(FontWeight::SEMIBOLD).child("会话文件"));
                if s.files.is_empty() {
                    content = content.child(
                        div()
                            .text_color(muted)
                            .child("当前没有服务端报告的文件快照。"),
                    );
                }
                for file in &s.files {
                    content = content.child(format!("{} · {} 个版本", file.path, file.versions));
                }
                content = content.child(Button::new("inspect-full-diff").small().label("打开变更页").on_click(cx.listener(|this,_,window,cx|this.open_diff(window,cx))))
                    .child(div().mt_4().text_color(muted).child("Git 变更在右侧「变更」页，只读，包括手动改动。此处是 harness 的会话快照清单，不会自动还原文件。"));
            }
            _ => {
                content = content
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("工作区"))
                    .child(self.workspace.clone())
                    .child(div().mt_4().text_color(muted).child(format!(
                        "客户端窗口：{} 条消息\n正文缓存：{:.1} KiB\n移出缓存：{} 条",
                        s.transcript.messages.len(),
                        s.transcript.bytes as f64 / 1024.,
                        s.transcript.dropped
                    )))
                    .child(
                        div()
                            .mt_4()
                            .text_color(muted)
                            .child("仅正文缓存统计，不等于进程内存。后台会话同样设有缓存上限。"),
                    );
            }
        }
        content.into_any_element()
    }
}

fn main() {
    let started = Instant::now();
    let options = Options::parse().unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(2)
    });
    gpui::application()
        .with_assets(gpui::assets::Assets)
        .run(move |cx| {
            gpui::init(cx);
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.bind_keys([
                KeyBinding::new("secondary-q", Quit, None),
                KeyBinding::new("secondary-b", ToggleSidebar, Some("Modu")),
                KeyBinding::new("secondary-n", NewSession, Some("Modu")),
                KeyBinding::new("secondary-shift-b", ToggleDetails, Some("Modu")),
            ]);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let bounds = Bounds::centered(
                None,
                if options.narrow_qa {
                    size(px(760.), px(618.))
                } else {
                    size(px(1380.), px(880.))
                },
                cx,
            );
            cx.spawn(async move |cx| {
                cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        window_min_size: Some(size(px(720.), px(540.))),
                        titlebar: Some(TitlebarOptions {
                            title: Some("Modu AI Harness".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    |window, cx| {
                        let view = cx.new(|cx| Desktop::new(options, started, window, cx));
                        cx.new(|cx| Root::new(view, window, cx))
                    },
                )
                .expect("无法创建 Modu 窗口");
                cx.update(|cx| cx.activate(true));
            })
            .detach();
        });
}
