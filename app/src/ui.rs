//! Native workspace shell. Content stays on a single, quiet reading axis.
use super::*;
use gpui::assets::IconName;
use gpui::component::Icon;
use gpui::component::input::Input;

const READING_WIDTH: f32 = 744.;
const SIDEBAR_ROW: f32 = 32.;
/// Session and header titles are stretched to the row and paint their
/// glyphs at the top. These nudges are the measured gap from that glyph
/// center down to the row center (sidebar 32px, header 48px).
const SESSION_TITLE_NUDGE: f32 = 7.5;
const HEADER_TITLE_NUDGE: f32 = 14.;
/// Brand, conversation header, and inspector tabs share this height.
pub(crate) const CHROME_HEIGHT: f32 = 48.;
/// Every bottom bar uses this height so the hairlines meet.
pub(crate) const FOOTER_HEIGHT: f32 = 40.;

pub(crate) fn chrome_footer(cx: &App) -> Div {
    div()
        .h(px(FOOTER_HEIGHT))
        .flex_shrink_0()
        .flex()
        .items_center()
        .overflow_hidden()
        .border_t_1()
        .border_color(cx.theme().border)
}

fn sidebar_label(text: &'static str, cx: &App) -> Div {
    div()
        .mt_3()
        .pl(px(39.))
        .pr_3()
        .h(px(22.))
        .flex()
        .items_center()
        .text_size(px(11.))
        .text_color(cx.theme().muted_foreground)
        .child(text)
}

fn sidebar_row(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    selected: bool,
    cx: &App,
) -> Button {
    Button::new(id)
        .ghost()
        .small()
        .w_full()
        .h(px(SIDEBAR_ROW))
        .px_2()
        .justify_start()
        .rounded_md()
        .accessibility_label(label)
        .when(selected, |button| button.bg(cx.theme().accent))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_start()
                .gap_2()
                .min_w_0()
                .child(
                    Icon::new(icon)
                        .size(px(15.))
                        .flex_shrink_0()
                        .text_color(if selected {
                            cx.theme().foreground
                        } else {
                            cx.theme().muted_foreground
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.))
                        .text_left()
                        .font_weight(if selected {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .child(label),
                ),
        )
}

fn icon_button(id: &'static str, icon: IconName, label: &'static str) -> Button {
    Button::new(id)
        .ghost()
        .small()
        .icon(icon)
        .tooltip(label)
        .accessibility_label(label)
}

enum ServiceTone {
    Live,
    Booting,
    Down,
    Demo,
}

impl Desktop {
    fn sidebar_width(&self) -> f32 {
        self.preferences.sidebar_width
    }

    fn finish_sidebar_resize(&mut self, cx: &mut Context<Self>) {
        if !self.sidebar_resizing {
            return;
        }
        self.sidebar_resizing = false;
        let changed = (self.preferences.sidebar_width - self.sidebar_drag_start).abs() >= 0.5;
        if !changed {
            cx.notify();
            return;
        }
        self.preferences.normalize();
        if let Err(error) = self.preferences.save() {
            self.status = format!("侧栏宽度已生效，但保存失败：{error}");
        }
        cx.notify();
    }

    fn apply_sidebar_drag(&mut self, x: f32, window: &Window, cx: &mut Context<Self>) {
        let next =
            modu_app::preferences::clamped_sidebar_width(x, window.viewport_size().width.as_f32());
        if (self.preferences.sidebar_width - next).abs() >= 0.5 {
            self.preferences.sidebar_width = next;
            cx.notify();
        }
    }

    fn sidebar_resize_handle(&self, width: f32, cx: &mut Context<Self>) -> AnyElement {
        // `on_drag` starts in the bubble phase of the move that crosses its
        // threshold, while `on_drag_move` only runs in capture once a drag is
        // already active. One jump to the release point never updates the width.
        // Follow the button from mouse-down, including the mouse-up position.
        let active = self.sidebar_resizing;
        let drag_entity = cx.entity().clone();
        div()
            .id("sidebar-resize")
            .occlude()
            .absolute()
            .left(px(width - 3.))
            .top_0()
            .w(px(6.))
            .h_full()
            .cursor_col_resize()
            .when(active, |el| el.bg(cx.theme().ring))
            .hover(|style| style.bg(cx.theme().ring.opacity(0.72)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.sidebar_drag_start = this.preferences.sidebar_width;
                    this.sidebar_resizing = true;
                    this.apply_sidebar_drag(event.position.x.as_f32(), window, cx);
                }),
            )
            .child(
                canvas(
                    |_, _, _| (),
                    move |_, _, window, _| {
                        if active {
                            window.set_window_cursor_style(CursorStyle::ResizeLeftRight);
                        }
                        let move_entity = drag_entity.clone();
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                            if !phase.bubble() {
                                return;
                            }
                            move_entity.update(cx, |this, cx| {
                                if this.sidebar_resizing {
                                    this.apply_sidebar_drag(event.position.x.as_f32(), window, cx);
                                }
                            });
                        });
                        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                            if !phase.bubble() || event.button != MouseButton::Left {
                                return;
                            }
                            drag_entity.update(cx, |this, cx| {
                                if !this.sidebar_resizing {
                                    return;
                                }
                                this.apply_sidebar_drag(event.position.x.as_f32(), window, cx);
                                this.finish_sidebar_resize(cx);
                            });
                        });
                    },
                )
                .absolute()
                .size_full(),
            )
            .into_any_element()
    }

    fn service_tone(&self) -> ServiceTone {
        if self.endpoint.is_none() {
            ServiceTone::Demo
        } else if self.connected {
            ServiceTone::Live
        } else if self.booting {
            ServiceTone::Booting
        } else {
            ServiceTone::Down
        }
    }

    pub(super) fn service_label(&self) -> &'static str {
        match self.service_tone() {
            ServiceTone::Demo => "演示模式",
            ServiceTone::Live => "本地服务已连接",
            ServiceTone::Booting => "正在启动服务",
            ServiceTone::Down => "服务未连接",
        }
    }

    fn presence_dot(&self, id: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let tone = self.service_tone();
        let color = match tone {
            ServiceTone::Live => cx.theme().success,
            ServiceTone::Booting => cx.theme().warning,
            ServiceTone::Down => cx.theme().danger,
            ServiceTone::Demo => cx.theme().muted_foreground,
        };
        let dot = div().size(px(7.)).rounded_full().flex_shrink_0().bg(color);
        let dot = if matches!(tone, ServiceTone::Booting) && !cx.reduce_motion() {
            dot.with_animation(
                id,
                Animation::new(Duration::from_millis(1200)).repeat(),
                |el, delta| el.opacity(0.28 + 0.72 * (delta * std::f32::consts::PI).sin()),
            )
            .into_any_element()
        } else {
            dot.into_any_element()
        };
        if matches!(tone, ServiceTone::Live) {
            div()
                .size(px(16.))
                .flex_shrink_0()
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(color.opacity(0.18))
                .child(dot)
                .into_any_element()
        } else {
            dot
        }
    }

    fn service_chip(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("service-chip")
            .h(px(28.))
            .px_2()
            .flex()
            .items_center()
            .gap_2()
            .rounded_full()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .text_size(px(11.))
            .text_color(cx.theme().foreground)
            .child(self.presence_dot("header-service-dot", cx))
            .child(match self.service_tone() {
                ServiceTone::Demo => "演示",
                ServiceTone::Live => "已连接",
                ServiceTone::Booting => "启动中",
                ServiceTone::Down => "未连接",
            })
            .into_any_element()
    }

    pub(super) fn commit_rename(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.renaming else {
            return;
        };
        if self.sessions.get(index).is_none_or(|s| s.hidden) {
            self.renaming = None;
            cx.notify();
            return;
        }
        let raw = self.rename_input.read(cx).value().to_string();
        match self.sessions[index].rename_title(&raw) {
            Ok(()) => {
                let title = self.sessions[index].title.clone();
                if let Some(id) = self.sessions[index].history.source_id.clone() {
                    self.preferences
                        .session_titles
                        .insert(id.clone(), title.clone());
                    if let Some(row) = self.history_rows.iter_mut().find(|row| row.id == id) {
                        row.title = title.clone();
                    }
                    self.status = match self.preferences.save() {
                        Ok(()) => format!("已将会话改名为「{title}」。"),
                        Err(e) => format!("名称已更新，但偏好保存失败：{e}"),
                    };
                } else {
                    self.status = format!("已将会话改名为「{title}」。");
                }
                self.renaming = None;
            }
            Err(message) => self.status = message.into(),
        }
        cx.notify();
    }

    fn start_rename(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.sessions.get(index).is_none_or(|s| s.hidden) {
            return;
        }
        let title = self.sessions[index].title.clone();
        self.session_menu = None;
        self.renaming = Some(index);
        self.rename_input.update(cx, |input, cx| {
            input.set_value(title, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn switch_session(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drafts[self.active] = self.composer.read(cx).value().to_string();
        self.active = index;
        self.workspace = self.sessions[index].workspace.clone();
        self.ensure_changes(window, cx);
        let draft = self.drafts[index].clone();
        self.composer
            .update(cx, |input, cx| input.set_value(draft, window, cx));
        self.model_menu = false;
        self.effort_menu = false;
        self.session_menu = None;
        self.renaming = None;
        self.history_open = false;
        self.settings = false;
        self.diff.open = false;
        self.sync_list();
        cx.notify();
    }

    fn pick_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("打开项目".into()),
        });
        cx.spawn_in(window, async move |view, cx| {
            if let Ok(Ok(Some(paths))) = paths.await
                && let Some(path) = paths.first()
            {
                let path = path.to_string_lossy().to_string();
                let _ = view.update_in(cx, |this, window, cx| {
                    if path == "/" {
                        this.status = "请选择具体项目，不要使用文件系统根目录".into();
                    } else if this.sessions.iter().any(|s| s.busy) {
                        this.status = "请等待当前任务完成或停止后再切换项目".into();
                    } else if this.new_session_in(path.clone(), window, cx) {
                        this.preferences.removed_projects.remove(&path);
                        this.preferences.workspace = Some(path);
                        if let Err(e) = this.preferences.save() {
                            this.status = format!("项目偏好保存失败：{e}");
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn sidebar_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let workspace_name = PathBuf::from(&self.workspace)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let show_workspace = !self.preferences.removed_projects.contains(&self.workspace);
        let service_short = match self.service_tone() {
            ServiceTone::Live => "已连接",
            ServiceTone::Booting => "启动中",
            ServiceTone::Down => "未连接",
            ServiceTone::Demo => "演示",
        };
        let service_color = match self.service_tone() {
            ServiceTone::Live => cx.theme().success,
            ServiceTone::Booting => cx.theme().warning,
            ServiceTone::Down => cx.theme().danger,
            ServiceTone::Demo => muted,
        };
        div()
            .w(px(self.sidebar_width()))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().sidebar_border)
            .child(
                div()
                    .h(px(CHROME_HEIGHT))
                    .px_3()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(cx.theme().sidebar_border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(
                                img(brand::logo(cx.theme().is_dark()))
                                    .w(px(18.))
                                    .h(px(18.))
                                    .object_fit(ObjectFit::Contain),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(brand::NAME),
                            ),
                    )
                    .child(
                        icon_button(
                            "collapse-sidebar",
                            IconName::PanelLeftClose,
                            "收起侧栏 · ⌘ B",
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.sidebar = false;
                            cx.notify();
                        })),
                    ),
            )
            .child(
                div()
                    .px_2()
                    .pt_2()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        sidebar_row("new-session", IconName::Plus, "新会话", false, cx)
                            .accessibility_label("新会话")
                            .disabled(self.endpoint.is_some() && !self.connected)
                            .on_click(cx.listener(|this, _, w, cx| this.new_session(w, cx))),
                    )
                    .child(
                        sidebar_row("open-project", IconName::FolderOpen, "打开项目", false, cx)
                            .accessibility_label("打开项目")
                            .disabled(self.sessions.iter().any(|s| s.busy))
                            .on_click(cx.listener(|this, _, w, cx| this.pick_workspace(w, cx))),
                    )
                    .child(
                        sidebar_row(
                            "history",
                            IconName::FileText,
                            "历史会话",
                            self.history_open,
                            cx,
                        )
                        .accessibility_label("历史会话")
                        .disabled(self.endpoint.is_none())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.history_open = !this.history_open;
                            this.settings = false;
                            this.diff.open = false;
                            this.refresh_history();
                            cx.notify();
                        })),
                    ),
            )
            .when(show_workspace, |el| {
                el.child(sidebar_label("工作区", cx)).child(
                    div()
                        .mx_2()
                        .h(px(32.))
                        .px_2()
                        .rounded_md()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::Folder)
                                .size(px(15.))
                                .flex_shrink_0()
                                .text_color(muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.))
                                .child(workspace_name),
                        )
                        .child(
                            icon_button("remove-project", IconName::X, "从 App 移除项目，不删除文件")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.removal =
                                        Some(removal::Removal::Project(this.workspace.clone()));
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(sidebar_label("会话", cx))
            .child(
                div()
                    .id("sessions-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(
                        self.sessions
                            .iter()
                            .enumerate()
                            .filter(|(_, s)| !s.hidden)
                            .map(|(i, s)| {
                                let menu_open = self.session_menu == Some(i);
                                let renaming = self.renaming == Some(i);
                                let can_remove = self.can_remove_session(i);
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .min_w_0()
                                    .child(if renaming {
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .px_1()
                                            .child(
                                                Input::new(&self.rename_input)
                                                    .small()
                                                    .w_full()
                                                    .aria_label("会话名称"),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .gap_1()
                                                    .child(
                                                        Button::new(("rename-cancel", i))
                                                            .ghost()
                                                            .small()
                                                            .label("取消")
                                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                                if this.renaming == Some(i) {
                                                                    this.renaming = None;
                                                                    cx.notify();
                                                                }
                                                            })),
                                                    )
                                                    .child(
                                                        Button::new(("rename-save", i))
                                                            .small()
                                                            .primary()
                                                            .label("完成")
                                                            .on_click(cx.listener(move |this, _, w, cx| {
                                                                if this.renaming == Some(i) {
                                                                    this.commit_rename(w, cx);
                                                                }
                                                            })),
                                                    ),
                                            )
                                            .into_any_element()
                                    } else {
                                        div()
                                            .h(px(SIDEBAR_ROW))
                                            .rounded_md()
                                            .flex()
                                            .items_center()
                                            .min_w_0()
                                            .when(i == self.active, |el| el.bg(cx.theme().accent))
                                            .child(
                                                Button::new(("session", i))
                                                    .ghost()
                                                    .small()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .h(px(SIDEBAR_ROW))
                                                    .px_2()
                                                    .justify_start()
                                                    .accessibility_label(format!(
                                                        "{}{}",
                                                        s.title,
                                                        if s.busy { "，正在运行" } else { "" }
                                                    ))
                                                    .child(
                                                        div()
                                                            .w_full()
                                                            .h(px(SIDEBAR_ROW))
                                                            .flex()
                                                            .flex_row()
                                                            .items_center()
                                                            .justify_start()
                                                            .gap_2()
                                                            .min_w_0()
                                                            .child(div().w(px(15.)).flex_shrink_0())
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .h(px(SIDEBAR_ROW))
                                                                    .pt(px(SESSION_TITLE_NUDGE))
                                                                    .truncate()
                                                                    .text_size(px(13.))
                                                                    .text_left()
                                                                    .font_weight(if i == self.active {
                                                                        FontWeight::MEDIUM
                                                                    } else {
                                                                        FontWeight::NORMAL
                                                                    })
                                                                    .child(s.title.clone()),
                                                            )
                                                            .when(s.busy, |el| {
                                                                el.child(
                                                                    div().flex_shrink_0().self_center().child(
                                                                        if self.preferences.reduce_motion {
                                                                            Icon::new(IconName::Loader)
                                                                                .size(px(13.))
                                                                                .into_any_element()
                                                                        } else {
                                                                            gpui::component::spinner::Spinner::new()
                                                                                .small()
                                                                                .ease(|t| t)
                                                                                .into_any_element()
                                                                        },
                                                                    ),
                                                                )
                                                            }),
                                                    )
                                                    .tooltip(s.title.clone())
                                                    .on_click(cx.listener(move |this, _, w, cx| {
                                                        this.switch_session(i, w, cx)
                                                    })),
                                            )
                                            .when(i == self.active || menu_open, |el| {
                                                el.child(
                                                    Button::new(("session-actions", i))
                                                        .ghost()
                                                        .small()
                                                        .icon(IconName::Ellipsis)
                                                        .accessibility_label(format!(
                                                            "会话操作：{}",
                                                            s.title
                                                        ))
                                                        .tooltip("重命名、复制名称或移除")
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.renaming = None;
                                                            this.session_menu = if this.session_menu == Some(i) {
                                                                None
                                                            } else {
                                                                Some(i)
                                                            };
                                                            cx.notify();
                                                        })),
                                                )
                                            })
                                            .into_any_element()
                                    })
                                    .when(menu_open && !renaming, |el| {
                                        el.child(
                                            div()
                                                .mx_1()
                                                .p_1()
                                                .rounded_md()
                                                .border_1()
                                                .border_color(cx.theme().border)
                                                .bg(cx.theme().popover)
                                                .flex()
                                                .flex_col()
                                                .child(
                                                    Button::new(("rename-session", i))
                                                        .ghost()
                                                        .small()
                                                        .w_full()
                                                        .justify_start()
                                                        .label("重命名")
                                                        .on_click(cx.listener(move |this, _, w, cx| {
                                                            this.start_rename(i, w, cx)
                                                        })),
                                                )
                                                .child(
                                                    Button::new(("copy-session-title", i))
                                                        .ghost()
                                                        .small()
                                                        .w_full()
                                                        .justify_start()
                                                        .label("复制名称")
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            let title = this.sessions[i].title.clone();
                                                            cx.write_to_clipboard(ClipboardItem::new_string(title));
                                                            this.session_menu = None;
                                                            this.status = "已复制会话名称。".into();
                                                            cx.notify();
                                                        })),
                                                )
                                                .child(
                                                    Button::new(("remove-session", i))
                                                        .ghost()
                                                        .small()
                                                        .danger()
                                                        .w_full()
                                                        .justify_start()
                                                        .label("移除会话")
                                                        .tooltip(if can_remove {
                                                            "从本窗口移除，不删除项目文件或历史日志"
                                                        } else if s.busy {
                                                            "任务运行中，请先停止再移除"
                                                        } else {
                                                            "当前不能移除这个会话"
                                                        })
                                                        .disabled(!can_remove)
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.session_menu = None;
                                                            this.request_remove_session(i, cx);
                                                        })),
                                                ),
                                        )
                                    })
                            }),
                    ),
            )
            .child(
                chrome_footer(cx)
                    .px_2()
                    .gap_2()
                    .child(
                        sidebar_row("settings", IconName::Settings2, "设置", self.settings, cx)
                            .flex_1()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings = !this.settings;
                                this.history_open = false;
                                this.diff.open = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .pr_2()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(11.))
                            .text_color(if matches!(self.service_tone(), ServiceTone::Down) {
                                cx.theme().danger
                            } else {
                                muted
                            })
                            .child(
                                div()
                                    .size(px(6.))
                                    .rounded_full()
                                    .flex_shrink_0()
                                    .bg(service_color),
                            )
                            .child(service_short),
                    ),
            )
            .into_any_element()
    }

    fn header_view(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .h(px(CHROME_HEIGHT))
            .flex_shrink_0()
            .border_b_1()
            .border_color(cx.theme().border)
            .px_5()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .min_w_0()
                    .when(!self.sidebar, |el| {
                        el.child(
                            icon_button("show-sidebar", IconName::PanelLeft, "显示侧栏").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.sidebar = true;
                                    cx.notify();
                                }),
                            ),
                        )
                    })
                    .child(
                        div()
                            .h(px(CHROME_HEIGHT))
                            .pt(px(HEADER_TITLE_NUDGE))
                            .min_w_0()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .truncate()
                            .child(self.sessions[self.active].title.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(self.service_chip(cx))
                    .child(
                        icon_button(
                            "appearance",
                            if cx.theme().is_dark() {
                                IconName::Moon
                            } else {
                                IconName::Sun
                            },
                            "切换浅色 / 深色 / 系统",
                        )
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.preferences.appearance = this.preferences.appearance.next();
                            this.set_theme(w, cx);
                            if let Err(e) = this.preferences.save() {
                                this.status = format!("外观保存失败：{e}");
                            }
                        })),
                    )
                    .child(
                        icon_button("details", IconName::PanelRight, "任务详情 · ⌘ ⇧ B")
                            .when(self.details, |b| b.bg(cx.theme().accent))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.details = !this.details;
                                cx.notify();
                            })),
                    )
                    .child(
                        icon_button("header-settings", IconName::Settings2, "设置").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.settings = !this.settings;
                                this.history_open = false;
                                this.diff.open = false;
                                cx.notify();
                            }),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn welcome_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let lead = match self.service_tone() {
            ServiceTone::Live => "选一个起点，或在下面直接描述任务。",
            ServiceTone::Booting => "服务正在启动。就绪后，这些起点会直接发给它。",
            ServiceTone::Down => "服务还没连上。连上之后就可以从这里开始。",
            ServiceTone::Demo => "当前是演示。输入不会调用模型，也不会改动项目。",
        };
        let hover_bg = cx.theme().accent;
        let hairline = cx.theme().border;
        let signal = cx.theme().ring;
        let starters = [
            (
                IconName::Search,
                "理解项目",
                "只读梳理模块和启动方式",
                "请先只读查看项目结构，介绍主要模块与启动方式，不修改文件。",
            ),
            (
                IconName::SquareTerminal,
                "定位问题",
                "找出最值得先查的三件事",
                "请只读检查项目，列出最值得排查的三个问题和验证建议。",
            ),
            (
                IconName::FileText,
                "制定计划",
                "先读代码，再给出下一步",
                "请先阅读项目，给出下一步开发计划，暂不修改代码。",
            ),
        ];
        let live = matches!(self.service_tone(), ServiceTone::Live);
        let tile = cx.theme().background;
        let reduce_motion = cx.reduce_motion();
        let group = div()
            .w_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .max_w(px(READING_WIDTH))
                    .mx_auto()
                    .px_6()
                    .flex()
                    .flex_col()
                    .when(!live, |el| {
                        el.child(
                            div()
                                .mb_5()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_size(px(13.))
                                .text_color(muted)
                                .child(self.presence_dot("welcome-service-dot", cx))
                                .child(self.service_label()),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(30.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(relative(1.16))
                            .whitespace_normal()
                            .child("今天，想完成什么？"),
                    )
                    .child(
                        div()
                            .mt_3()
                            .text_size(px(15.))
                            .text_color(muted)
                            .line_height(relative(1.55))
                            .whitespace_normal()
                            .child(lead),
                    )
                    .child(
                        div()
                            .mt_6()
                            .w_full()
                            .rounded_xl()
                            .border_1()
                            .border_color(hairline)
                            .bg(cx.theme().muted)
                            .overflow_hidden()
                            .children(starters.into_iter().enumerate().map(
                                |(i, (icon, label, hint, prompt))| {
                                    div()
                                        .id(("starter", i))
                                        .w_full()
                                        .min_h(px(68.))
                                        .px_4()
                                        .py_3()
                                        .flex()
                                        .items_center()
                                        .gap_3()
                                        .cursor_pointer()
                                        .when(i > 0, |el| el.border_t_1().border_color(hairline))
                                        .hover(move |style| style.bg(hover_bg))
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            this.composer.update(cx, |input, cx| {
                                                input.set_value(prompt, w, cx);
                                                input.focus(w, cx);
                                            });
                                        }))
                                        .child(
                                            div()
                                                .size(px(34.))
                                                .flex_shrink_0()
                                                .rounded_lg()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .bg(tile)
                                                .border_1()
                                                .border_color(hairline)
                                                .child(
                                                    Icon::new(icon)
                                                        .size(px(16.))
                                                        .text_color(signal),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .items_start()
                                                .justify_center()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .text_size(px(14.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .line_height(relative(1.3))
                                                        .whitespace_normal()
                                                        .child(label),
                                                )
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .text_size(px(13.))
                                                        .text_color(muted)
                                                        .line_height(relative(1.4))
                                                        .whitespace_normal()
                                                        .child(hint),
                                                ),
                                        )
                                        .child(
                                            div().flex_shrink_0().child(
                                                Icon::new(IconName::ChevronRight)
                                                    .size(px(16.))
                                                    .text_color(muted),
                                            ),
                                        )
                                        .into_any_element()
                                },
                            )),
                    ),
            )
            .child(div().w_full().mt_6().child(self.composer_view(cx)));
        div()
            .flex_1()
            .w_full()
            .min_h_0()
            .flex()
            .flex_col()
            .justify_center()
            .child(if reduce_motion {
                group.into_any_element()
            } else {
                group
                    .with_animation(
                        "welcome-rise",
                        Animation::new(Duration::from_millis(680)).with_easing(|t| {
                            let inv = 1.0 - t;
                            1.0 - inv * inv * inv
                        }),
                        |el, t| el.opacity(t).top(px(18. * (1.0 - t))),
                    )
                    .into_any_element()
            })
            .into_any_element()
    }

    fn approval_view(&self, a: modu_app::model::Approval, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("approval")
            .max_h(px(280.))
            .overflow_y_scroll()
            .mx_6()
            .p_4()
            .rounded_xl()
            .bg(cx.theme().muted)
            .border_1()
            .border_color(cx.theme().warning)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .mb_3()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(Icon::new(IconName::Info).size(px(16.)))
                    .child(format!("需要你的批准 · {}", a.tool)),
            )
            .child(TextView::markdown("approval-reason", a.reason))
            .child(
                div()
                    .my_3()
                    .p_3()
                    .bg(cx.theme().background)
                    .rounded_md()
                    .child(
                        div()
                            .font_family(cx.theme().mono_font_family.clone())
                            .child(a.preview),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(cx.theme().muted_foreground)
                    .child("服务端摘要可能截断参数；信息不足时请拒绝并要求说明。"),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("deny")
                            .small()
                            .label("拒绝")
                            .on_click(cx.listener(|this, _, _, cx| this.approval(false, cx))),
                    )
                    .child(
                        Button::new("allow")
                            .small()
                            .primary()
                            .label("仅允许本次")
                            .on_click(cx.listener(|this, _, _, cx| this.approval(true, cx))),
                    ),
            )
            .into_any_element()
    }

    fn question_view(
        &mut self,
        request: u64,
        prompt: modu_protocol::QuestionPrompt,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.question_key != Some((self.active, request)) {
            self.question_key = Some((self.active, request));
            self.question_selections = vec![vec![]; prompt.questions.len()];
        }
        let complete = self.question_selections.iter().all(|s| !s.is_empty());
        div()
            .id("question")
            .max_h(px(260.))
            .overflow_y_scroll()
            .mx_6()
            .p_4()
            .rounded_xl()
            .bg(cx.theme().muted)
            .children(prompt.questions.iter().enumerate().map(|(qi, q)| {
                let multi = q.multi_select;
                div()
                    .mb_3()
                    .child(div().mb_2().child(q.question.clone()))
                    .children(q.options.iter().enumerate().map(|(oi, o)| {
                        Button::new(SharedString::from(format!("question-{qi}-{oi}")))
                            .ghost()
                            .small()
                            .label(o.label.clone())
                            .tooltip(o.description.clone())
                            .when(self.question_selections[qi].contains(&oi), |b| {
                                b.bg(cx.theme().accent).icon(IconName::Check)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let choices = &mut this.question_selections[qi];
                                if choices.contains(&oi) {
                                    choices.retain(|n| *n != oi);
                                } else {
                                    if !multi {
                                        choices.clear();
                                    }
                                    choices.push(oi);
                                }
                                cx.notify();
                            }))
                    }))
            }))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .justify_end()
                    .children([false, true].into_iter().map(|answer| {
                        Button::new(if answer {
                            "answer-question"
                        } else {
                            "cancel-question"
                        })
                        .small()
                        .label(if answer { "提交回答" } else { "取消" })
                        .when(answer, |b| b.primary().disabled(!complete))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(session) = this.sessions[this.active].id {
                                let selections = if answer {
                                    this.question_selections.clone()
                                } else {
                                    vec![]
                                };
                                if this.submit(Op::QuestionResponse {
                                    session,
                                    request_id: request,
                                    answer: QuestionAnswer {
                                        selections,
                                        cancelled: !answer,
                                        texts: Vec::new(),
                                    },
                                }) {
                                    this.sessions[this.active].question = None;
                                }
                            }
                            cx.notify();
                        }))
                    })),
            )
            .into_any_element()
    }

    fn composer_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = &self.sessions[self.active];
        let busy = s.busy;
        let live = self.endpoint.is_some();
        let muted = cx.theme().muted_foreground;
        let ready = s.history_writable() && (!live || (self.connected && s.id.is_some()));
        div()
            .flex_shrink_0()
            .px_6()
            .pt_2()
            .pb_4()
            .child(
                div()
                    .w_full()
                    .max_w(px(READING_WIDTH))
                    .mx_auto()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(
                        busy || !s.transcript.messages.is_empty()
                            || !self.list.is_scrolled_to_end().unwrap_or(true),
                        |el| {
                            el.child(
                                div()
                                    .h(px(28.))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .text_size(px(11.))
                                    .text_color(muted)
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .when(busy, |el| {
                                                let dot = div()
                                                    .size(px(6.))
                                                    .rounded_full()
                                                    .bg(cx.theme().foreground);
                                                el.child(if cx.reduce_motion() {
                                                    dot.into_any_element()
                                                } else {
                                                    dot.with_animation(
                                                        "working-pulse",
                                                        Animation::new(Duration::from_millis(1400))
                                                            .repeat(),
                                                        |el, d| {
                                                            el.opacity(
                                                                0.35 + 0.65
                                                                    * (d * std::f32::consts::PI)
                                                                        .sin(),
                                                            )
                                                        },
                                                    )
                                                    .into_any_element()
                                                })
                                            })
                                            .child(if busy {
                                                s.phase.clone()
                                            } else if s.transcript.messages.is_empty() {
                                                String::new()
                                            } else {
                                                s.phase.clone()
                                            }),
                                    )
                                    .when(!self.list.is_scrolled_to_end().unwrap_or(true), |el| {
                                        el.child(
                                            icon_button(
                                                "latest",
                                                IconName::ArrowDown,
                                                "回到最新消息",
                                            )
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.list.scroll_to_end();
                                                    cx.notify();
                                                }),
                                            ),
                                        )
                                    }),
                            )
                        },
                    )
                    .when(self.effort_menu, |el| el.child(self.effort_view(cx)))
                    .when(self.model_menu, |el| {
                        el.child(
                            div()
                                .id("model-options")
                                .max_h(px(180.))
                                .overflow_y_scroll()
                                .p_2()
                                .rounded_lg()
                                .border_1()
                                .border_color(cx.theme().border)
                                .bg(cx.theme().popover)
                                .children(
                                    s.models
                                        .iter()
                                        .filter(|row| self.model_listed(row))
                                        .enumerate()
                                        .map(|(i, row)| {
                                            let name = row.name.clone();
                                            Button::new(("choose-model", i))
                                                .ghost()
                                                .small()
                                                .w_full()
                                                .justify_start()
                                                .label(format!(
                                                    "{} · {}{}",
                                                    row.name,
                                                    row.model,
                                                    if row.ready {
                                                        ""
                                                    } else {
                                                        " · 未配置凭据"
                                                    }
                                                ))
                                                .disabled(
                                                    busy || !row.ready
                                                        || self.model_switch_pending.is_some()
                                                        || self.model_operation_uncertain
                                                        || self.model_editor.pending.is_some(),
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if this.model_switch_pending.is_none()
                                                        && !this.model_operation_uncertain
                                                        && this.model_editor.pending.is_none()
                                                        && let Some(session) =
                                                            this.sessions[this.active].id
                                                        && this.submit(Op::UseModel {
                                                            session,
                                                            name: name.clone(),
                                                        })
                                                    {
                                                        this.model_switch_pending = Some(session);
                                                    }
                                                    this.model_menu = false;
                                                    cx.notify();
                                                }))
                                        }),
                                ),
                        )
                    })
                    .child(
                        div()
                            .border_1()
                            .border_color(match self.service_tone() {
                                ServiceTone::Down => cx.theme().danger.opacity(0.7),
                                ServiceTone::Booting => cx.theme().warning.opacity(0.85),
                                ServiceTone::Live | ServiceTone::Demo => cx.theme().border,
                            })
                            .rounded_xl()
                            .bg(cx.theme().muted)
                            .px_4()
                            .pt_3()
                            .pb_2()
                            .child(
                                Textarea::new(&self.composer)
                                    .appearance(false)
                                    .bordered(false)
                                    .aria_label("描述任务"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .mt_2()
                                    .child(
                                        Button::new("model")
                                            .ghost()
                                            .small()
                                            .icon(IconName::ChevronDown)
                                            .label(modu_app::status::model_button_label(
                                                live,
                                                &s.model,
                                                self.model_switch_pending
                                                    .is_some_and(|id| s.id == Some(id)),
                                            ))
                                            .disabled(busy || !ready || s.models.is_empty())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.model_menu = !this.model_menu;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("effort")
                                            .ghost()
                                            .small()
                                            .icon(IconName::ChevronDown)
                                            .tooltip("快捷调整当前会话的推理强度")
                                            .label(format!(
                                                "推理 · {}",
                                                s.effort.as_deref().unwrap_or("待确认")
                                            ))
                                            .disabled(!ready || busy || !live)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.effort_menu = !this.effort_menu;
                                                this.model_menu = false;
                                                cx.notify();
                                            })),
                                    )
                                    .child(if busy {
                                        Button::new("stop")
                                            .small()
                                            .danger()
                                            .icon(IconName::Pause)
                                            .accessibility_label("停止生成")
                                            .tooltip("停止生成")
                                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                                    } else {
                                        Button::new("send")
                                            .small()
                                            .primary()
                                            .icon(IconName::ArrowUp)
                                            .accessibility_label("发送消息")
                                            .tooltip(self.preferences.send_shortcut.hint())
                                            .disabled(
                                                !ready
                                                    || self
                                                        .composer
                                                        .read(cx)
                                                        .value()
                                                        .trim()
                                                        .is_empty(),
                                            )
                                            .on_click(
                                                cx.listener(|this, _, w, cx| this.send(w, cx)),
                                            )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .text_size(px(11.))
                            .text_color(muted)
                            .child(match self.service_tone() {
                                ServiceTone::Demo => "演示模式 · 不调用模型或执行命令",
                                ServiceTone::Booting => "正在启动内置服务，就绪后即可发送",
                                ServiceTone::Live => "本地服务已就绪 · 操作受 harness 权限约束",
                                ServiceTone::Down => "服务未连接 · 使用上方的重新连接",
                            })
                            .child(self.preferences.send_shortcut.hint()),
                    ),
            )
            .into_any_element()
    }

    fn link_banner(&self, cx: &mut Context<Self>) -> AnyElement {
        let booting = self.booting;
        let border = if booting {
            cx.theme().warning.opacity(0.7)
        } else {
            cx.theme().danger.opacity(0.55)
        };
        div()
            .mx_5()
            .mt_1()
            .mb_2()
            .px_3()
            .py_2()
            .rounded_xl()
            .border_1()
            .border_color(border)
            .bg(cx.theme().muted.opacity(0.72))
            .flex()
            .items_center()
            .gap_3()
            .child(self.presence_dot("link-banner-dot", cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(12.))
                    .line_height(relative(1.45))
                    .child(if self.status.is_empty() {
                        self.service_label().to_string()
                    } else {
                        self.status.clone()
                    }),
            )
            .when(!booting, |el| {
                el.child(
                    Button::new("reconnect")
                        .small()
                        .label("重新连接")
                        .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))),
                )
            })
            .into_any_element()
    }

    fn inspector_width(&self) -> f32 {
        if self.detail_tab == desktop_diff::CHANGES_TAB {
            440.
        } else {
            312.
        }
    }

    fn inspector_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let changes = self.detail_tab == desktop_diff::CHANGES_TAB;
        div()
            .w(px(self.inspector_width()))
            .flex_shrink_0()
            .border_l_1()
            .border_color(cx.theme().border)
            .flex()
            .flex_col()
            .min_h_0()
            .child(
                div()
                    .id("detail-tabs")
                    .h(px(CHROME_HEIGHT))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .px_2()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .overflow_x_scroll()
                    .children(
                        ["TODO", "文件", "信息", "Agents", "变更"]
                            .into_iter()
                            .enumerate()
                            .map(|(i, label)| {
                                Button::new(("detail-tab", i))
                                    .ghost()
                                    .small()
                                    .label(label)
                                    .when(self.detail_tab == i, |b| b.bg(cx.theme().accent))
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        if i == desktop_diff::CHANGES_TAB {
                                            this.open_diff(w, cx);
                                        } else {
                                            this.detail_tab = i;
                                            cx.notify();
                                        }
                                    }))
                            }),
                    ),
            )
            .child(if changes {
                self.diff_workspace(cx)
            } else {
                div()
                    .id("details-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(self.detail(cx))
                    .into_any_element()
            })
            .child(chrome_footer(cx))
            .into_any_element()
    }
}

impl Render for Desktop {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.clear_model_secret(window, cx);
        if !self.rendered {
            self.rendered = true;
            eprintln!(
                "FIRST_RENDER_REQUEST_MS={}",
                self.started.elapsed().as_millis()
            );
        }
        let width = window.viewport_size().width;
        let show_sidebar = self.sidebar;
        let wide = width > px(1080.);
        let session = &self.sessions[self.active];
        let empty = session.transcript.messages.is_empty();
        let approval = session.approvals.front().cloned();
        let question = session.question.clone();
        let error = session.error.clone();
        let view = cx.entity();
        let auxiliary = self.settings || self.history_open;
        let show_inspector = self.details && wide && !auxiliary;
        let content_width = width
            - px(if show_sidebar {
                self.sidebar_width()
            } else {
                0.
            })
            - px(if show_inspector {
                self.inspector_width()
            } else {
                0.
            })
            - px(48.);
        let messages = list(self.list.clone(), move |i, _, cx| {
            let this = view.read(cx);
            match this.sessions[this.active].transcript.messages.get(i) {
                Some(message) => conversation::message(message, this.active, content_width, cx),
                None => div().into_any_element(),
            }
        })
        .flex_1()
        .min_h_0()
        .w_full();
        let body = if self.settings {
            self.settings_view(cx)
        } else if self.history_open {
            self.history_view(cx)
        } else {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .when(session.history.source_id.is_some(), |el| {
                    el.child(self.history_navigation(cx))
                })
                .child(if empty {
                    self.welcome_view(cx)
                } else {
                    messages.into_any_element()
                })
                .when(self.details && !wide, |el| {
                    el.child(
                        div()
                            .id("compact-details")
                            .max_h(px(160.))
                            .overflow_y_scroll()
                            .child(self.detail(cx)),
                    )
                })
                .when_some(error, |el, e| {
                    el.child(
                        div()
                            .mx_6()
                            .p_3()
                            .rounded_lg()
                            .text_size(px(12.))
                            .text_color(cx.theme().danger)
                            .child(e),
                    )
                })
                .when_some(approval, |el, a| el.child(self.approval_view(a, cx)))
                .when_some(question, |el, (id, q)| {
                    el.child(self.question_view(id, q, cx))
                })
                .when(!empty, |el| el.child(self.composer_view(cx)))
                .child(self.status_bar_view(cx))
                .into_any_element()
        };
        let sidebar_width = self.sidebar_width();
        div().id("modu-app").key_context("Modu").relative().size_full().flex().bg(cx.theme().background)
            .text_color(cx.theme().foreground).text_size(px(13.))
            .on_action(cx.listener(|this, _: &Send, w, cx| this.send(w, cx)))
            .on_action(cx.listener(|this, _: &Stop, _, cx| this.stop(cx)))
            .on_action(cx.listener(|this, _: &NewSession, w, cx| this.new_session(w, cx)))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| { this.sidebar = !this.sidebar; cx.notify(); }))
            .on_action(cx.listener(|this, _: &ToggleDetails, _, cx| { this.details = !this.details; cx.notify(); }))
            .when(show_sidebar, |el| el.child(self.sidebar_view(cx)))
            .child(div().flex_1().min_w_0().h_full().flex().flex_col()
                .child(self.header_view(cx))
                .when(self.removal.is_some(), |el|el.child(self.removal_view(cx)))
                .when((self.connected || self.endpoint.is_none()) && !self.status.is_empty()
                    && self.status != "已连接 · 真实 harness"
                    && !self.status.starts_with("本地演示"), |el| el.child(
                        div().mx_5().mb_2().p_3().rounded_lg().bg(cx.theme().muted).flex().gap_2().items_center()
                            .child(div().flex_1().text_size(px(12.)).child(self.status.clone()))
                            .when(self.last_removed.is_some(),|el|el.child(Button::new("undo-removal").ghost().small().label("撤销移除").on_click(cx.listener(|this,_,_,cx|this.undo_removal(cx)))))
                            .child(icon_button("dismiss-status", IconName::CircleX, "关闭提示")
                                .on_click(cx.listener(|this, _, _, cx| { this.status.clear(); cx.notify(); })))
                    ))
                .when(self.sessions[self.active].archived && !self.sessions[self.active].hidden, |el| el.child(div().mx_5().p_3().text_size(px(12.)).text_color(cx.theme().warning)
                    .child("此会话仅供查看。连接中断前的任务可能仍在服务端运行；请在原服务确认。继续操作请新建会话。")))
                .when(self.endpoint.is_some() && !self.connected, |el| el.child(self.link_banner(cx)))
                .child(body))
            .when(show_inspector, |el| el.child(self.inspector_view(cx)))
            .when(show_sidebar, |el| el.child(self.sidebar_resize_handle(sidebar_width, cx)))
    }
}
