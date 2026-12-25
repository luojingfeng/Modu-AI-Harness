//! Full-page preferences and server-confirmed reasoning controls.
use super::*;
use gpui::assets::IconName;
use modu_app::preferences::{Background, SendShortcut};

const EFFORTS: [&str; 6] = ["off", "low", "medium", "high", "xhigh", "max"];

fn section(title: &'static str, description: &'static str, cx: &App) -> Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        .py_5()
        .border_b_1()
        .border_color(cx.theme().border)
        .child(
            div()
                .text_size(px(15.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(cx.theme().muted_foreground)
                .child(description),
        )
}

impl Desktop {
    fn save_settings(&mut self, cx: &mut Context<Self>) {
        self.preferences.normalize();
        self.status = match self.preferences.save() {
            Ok(()) => "设置已保存".into(),
            Err(e) => format!("设置已在本窗口生效，但保存失败：{e}"),
        };
        cx.notify();
    }

    pub(super) fn settings_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let theme_choices = div().flex().flex_wrap().gap_2().children(
            [Appearance::Light, Appearance::Dark, Appearance::System]
                .into_iter()
                .enumerate()
                .map(|(i, appearance)| {
                    Button::new(("settings-theme", i))
                        .label(appearance.label())
                        .accessibility_label(format!(
                            "主题：{}{}",
                            appearance.label(),
                            if self.preferences.appearance == appearance {
                                "，已选中"
                            } else {
                                ""
                            }
                        ))
                        .when(self.preferences.appearance == appearance, |b| {
                            b.primary().icon(IconName::Check)
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.preferences.appearance = appearance;
                            this.set_theme(window, cx);
                            this.save_settings(cx);
                        }))
                }),
        );
        let backgrounds =
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(
                    Background::ALL
                        .into_iter()
                        .enumerate()
                        .map(|(i, background)| {
                            Button::new(("settings-background", i))
                                .label(background.label())
                                .accessibility_label(format!(
                                    "背景：{}{}",
                                    background.label(),
                                    if self.preferences.background == background {
                                        "，已选中"
                                    } else {
                                        ""
                                    }
                                ))
                                .when(self.preferences.background == background, |b| {
                                    b.primary().icon(IconName::Check)
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.preferences.background = background;
                                    this.set_theme(window, cx);
                                    this.save_settings(cx);
                                }))
                        }),
                );
        let defaults =
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(EFFORTS.into_iter().enumerate().map(|(i, level)| {
                    Button::new(("settings-default-effort", i))
                        .label(level)
                        .accessibility_label(format!(
                            "默认推理强度：{level}{}",
                            if self.preferences.effort == level {
                                "，已选中"
                            } else {
                                ""
                            }
                        ))
                        .when(self.preferences.effort == level, |b| {
                            b.primary().icon(IconName::Check)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.preferences.effort = level.into();
                            this.save_settings(cx);
                        }))
                }));
        let mut font_controls = div().flex().flex_col().gap_4();
        for (code, title, current, low, high) in [
            (false, "对话字号", self.preferences.font_size, 12, 22),
            (true, "代码字号", self.preferences.code_font_size, 11, 20),
        ] {
            font_controls = font_controls.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(div().text_size(px(13.)).child(title))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                Button::new(if code {
                                    "code-font-down"
                                } else {
                                    "chat-font-down"
                                })
                                .icon(IconName::Minus)
                                .accessibility_label(format!("减小{title}"))
                                .tooltip(format!("减小{title}"))
                                .disabled(current <= low)
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        if code {
                                            this.preferences.code_font_size = this
                                                .preferences
                                                .code_font_size
                                                .saturating_sub(1)
                                                .max(11);
                                        } else {
                                            this.preferences.font_size = this
                                                .preferences
                                                .font_size
                                                .saturating_sub(1)
                                                .max(12);
                                        }
                                        this.set_theme(window, cx);
                                        this.save_settings(cx);
                                    },
                                )),
                            )
                            .child(
                                div()
                                    .w(px(42.))
                                    .text_center()
                                    .text_size(px(13.))
                                    .child(format!("{current} px")),
                            )
                            .child(
                                Button::new(if code { "code-font-up" } else { "chat-font-up" })
                                    .icon(IconName::Plus)
                                    .accessibility_label(format!("增大{title}"))
                                    .tooltip(format!("增大{title}"))
                                    .disabled(current >= high)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if code {
                                            this.preferences.code_font_size = this
                                                .preferences
                                                .code_font_size
                                                .saturating_add(1)
                                                .min(20);
                                        } else {
                                            this.preferences.font_size = this
                                                .preferences
                                                .font_size
                                                .saturating_add(1)
                                                .min(22);
                                        }
                                        this.set_theme(window, cx);
                                        this.save_settings(cx);
                                    })),
                            ),
                    ),
            );
        }
        div().size_full().min_h_0().flex().flex_col()
            .child(div().flex_shrink_0().px_6().py_4().flex().items_center().justify_between().gap_3()
                .child(div().text_size(px(22.)).font_weight(FontWeight::SEMIBOLD).child("设置"))
                .child(Button::new("return-to-chat").ghost().icon(IconName::ArrowLeft).label("返回对话")
                    .accessibility_label("关闭设置，返回对话")
                    .on_click(cx.listener(|this, _, _, cx| { this.settings = false; cx.notify(); }))))
            .child(div().px_6().pb_3().flex_shrink_0().border_b_1().border_color(cx.theme().border).flex().flex_wrap().gap_2()
                .children(["模型与服务", "外观与阅读", "推理与行为", "连接与工作区"].into_iter().enumerate().map(|(index,label)| {
                    Button::new(("settings-tab",index)).ghost().label(label)
                        .accessibility_label(format!("设置分类：{label}{}",if self.settings_tab==index {"，已选中"} else {""}))
                        .when(self.settings_tab==index,|b|b.bg(cx.theme().accent).icon(IconName::Check))
                        .on_click(cx.listener(move |this,_,_,cx| {this.settings_tab=index;cx.notify();}))
                })))
            .child(div().id(("settings-page-scroll",self.settings_tab)).flex_1().min_h_0().overflow_y_scroll().px_6()
                .child(div().w_full().max_w(px(680.)).mx_auto().pb_6()
                    .when(self.settings_tab==0,|el|el.child(section("模型配置", "管理服务连接与模型。已保存的配置可以编辑或删除，也可以添加新的模型。", cx).child(self.model_settings_view(cx))))
                    .when(self.settings_tab==1,|el|el
                    .child(section("主题", "选择浅色、深色，或随系统外观自动切换。", cx).child(theme_choices))
                    .child(section("文字与阅读", "即时预览文字大小，代码字号可独立调整。", cx).child(font_controls)
                        .child(div().mt_1().p_4().rounded_lg().bg(cx.theme().muted)
                            .child(div().text_size(px(self.preferences.font_size as f32)).line_height(relative(1.6)).child("把注意力放在任务本身，让长对话依然轻松阅读。"))
                            .child(div().mt_3().text_size(px(self.preferences.code_font_size as f32)).font_family(cx.theme().mono_font_family.clone()).child("let focus = \"your next idea\";"))))
                    .child(section("背景", "为浅色与深色外观选择一致的阅读底色。", cx).child(backgrounds)))
                    .when(self.settings_tab==2,|el|el
                    .child(section("发送快捷键", "选择发送方式，即时生效并自动保存。Shift+Enter 始终换行。", cx)
                        .child(div().flex().flex_wrap().gap_2().children(
                            [SendShortcut::ModifiedEnter, SendShortcut::Enter].into_iter().enumerate().map(|(index, mode)| {
                                Button::new(("settings-send-shortcut", index))
                                    .label(mode.label())
                                    .accessibility_label(format!("{}{}", mode.label(), if self.preferences.send_shortcut == mode { "，已选中" } else { "" }))
                                    .when(self.preferences.send_shortcut == mode, |b| b.primary().icon(IconName::Check))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.preferences.send_shortcut = mode;
                                        this.save_settings(cx);
                                    }))
                            })
                        )))
                    .child(section("动态效果", "减少流式淡入与状态动画，保留必要的操作反馈。", cx)
                        .child(Button::new("settings-reduce-motion").ghost().justify_start()
                            .icon(if self.preferences.reduce_motion { IconName::Check } else { IconName::Minus })
                            .label(if self.preferences.reduce_motion { "减少动态效果：开启" } else { "减少动态效果：关闭" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.preferences.reduce_motion = !this.preferences.reduce_motion;
                                cx.set_reduce_motion(this.preferences.reduce_motion); this.save_settings(cx);
                            }))))
                    .child(section("默认推理强度", "仅作为新会话的默认请求。当前会话可在输入框旁单独调整；实际档位由服务端确认。", cx).child(defaults)))
                    .when(self.settings_tab==3,|el|el.child(section("连接与工作区", "模型及凭据由本地 harness 管理，此页不读取或显示密钥。", cx)
                        .child(div().text_size(px(13.)).child(self.service_label()))
                        .when(self.endpoint.is_some() && !self.connected && !self.status.is_empty(), |el| {
                            el.child(div().text_size(px(12.)).text_color(if self.booting { muted } else { cx.theme().danger }).child(self.status.clone()))
                        })
                        .child(div().text_size(px(12.)).text_color(muted).child(format!("工作区：{}", self.workspace)))
                        .child(div().text_size(px(12.)).text_color(muted).child(format!("服务：{}", self.endpoint.as_deref().unwrap_or("演示模式"))))))))
            .child(super::ui::chrome_footer(cx).px_6().justify_between().gap_3()
                .child(div().text_size(px(12.)).text_color(muted).truncate().child("外观更改自动保存；模型配置需点击保存并使用。"))
                .child(Button::new("reset-preferences").ghost().small().label("恢复默认设置").tooltip("恢复外观、字号、动态效果、发送快捷键与默认推理；保留工作区和会话")
                    .on_click(cx.listener(|this, _, window, cx| {
                        let workspace = this.preferences.workspace.clone();
                        this.preferences = Preferences { workspace,
                            removed_history:this.preferences.removed_history.clone(),
                            removed_projects:this.preferences.removed_projects.clone(),
                            session_titles:this.preferences.session_titles.clone(),
                            ..Default::default() };
                        cx.set_reduce_motion(this.preferences.reduce_motion);
                        this.set_theme(window, cx); this.save_settings(cx);
                    }))))
            .into_any_element()
    }

    pub(super) fn effort_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let session = &self.sessions[self.active];
        let ready = self.connected && session.id.is_some() && !session.archived && !session.busy;
        let confirmation = match session.effort.as_deref() {
            Some(level) => format!("服务端已确认：{level}"),
            None => "尚未收到服务端确认".into(),
        };
        div()
            .id("effort-options")
            .max_h(px(230.))
            .overflow_y_scroll()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .mb_2()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("推理强度"),
                    )
                    .child(
                        Button::new("close-effort-menu")
                            .ghost()
                            .small()
                            .icon(IconName::X)
                            .accessibility_label("关闭推理强度菜单")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.effort_menu = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .children(EFFORTS.into_iter().enumerate().map(|(i, level)| {
                        let selected = session.effort.as_deref() == Some(level);
                        Button::new(("effort-choice", i))
                            .small()
                            .label(level)
                            .accessibility_label(format!(
                                "请求推理强度 {level}{}",
                                if selected {
                                    "，服务端已确认"
                                } else {
                                    ""
                                }
                            ))
                            .when(selected, |b| b.primary().icon(IconName::Check))
                            .disabled(!ready)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let s = &this.sessions[this.active];
                                if s.busy || s.archived {
                                    return;
                                }
                                if let Some(session) = s.id
                                    && this.submit(Op::SetEffort {
                                        session,
                                        level: level.into(),
                                    })
                                {
                                    this.sessions[this.active].effort = None;
                                    this.sessions[this.active].effort_ladder.clear();
                                    this.status = format!("已请求推理强度 {level}，等待服务端确认");
                                    this.effort_menu = false;
                                }
                                cx.notify();
                            }))
                    })),
            )
            .child(
                div()
                    .mt_3()
                    .text_size(px(12.))
                    .text_color(cx.theme().muted_foreground)
                    .child(confirmation),
            )
            .child(
                div()
                    .mt_1()
                    .text_size(px(12.))
                    .text_color(cx.theme().muted_foreground)
                    .child("只改当前会话，每一档按自己的名称发送。默认强度在设置中修改。"),
            )
            .into_any_element()
    }
}
