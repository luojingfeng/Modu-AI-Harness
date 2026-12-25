//! Explicit model editing. Credentials are never loaded from the server or logged.
use super::*;
use gpui::assets::IconName;
use gpui::component::input::{Input, InputContentType, InputState};
use modu_app::model_form::Draft;
use modu_protocol::ModelRowView;

pub(super) struct ModelEditor {
    pub editing: bool,
    edit_title: String,
    name: Entity<InputState>,
    base_url: Entity<InputState>,
    model: Entity<InputState>,
    context_window: Entity<InputState>,
    api_key: Entity<InputState>,
    protocol: &'static str,
    auth_mode: &'static str,
    overwrite_name: Option<String>,
    observed_name: String,
    pub pending: Option<(u64, String)>,
    pub delete_pending: Option<(u64, String)>,
    pub delete_confirm: Option<String>,
    pub clear_secret: bool,
    pub error: Option<String>,
    pub message: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl ModelEditor {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Desktop>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("例如：我的模型"));
        let base_url =
            cx.new(|cx| InputState::new(window, cx).placeholder("https://api.example.com/v1"));
        let model = cx.new(|cx| InputState::new(window, cx).placeholder("服务商提供的模型 ID"));
        let context_window = cx.new(|cx| InputState::new(window, cx).placeholder("例如：128000"));
        let api_key = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("输入新密钥，或留空保留符合条件的已存密钥")
        });
        let subscriptions = [&name, &base_url, &model, &context_window]
            .into_iter()
            .map(|entity| {
                cx.observe(entity, |this, _, cx| {
                    let name = this.model_editor.name.read(cx).value().to_string();
                    if name != this.model_editor.observed_name {
                        this.model_editor.overwrite_name = None;
                        this.model_editor.observed_name = name;
                    }
                    cx.notify();
                })
            })
            .collect();
        Self {
            editing: false,
            edit_title: "新增模型".into(),
            name,
            base_url,
            model,
            context_window,
            api_key,
            protocol: "openai",
            auth_mode: "api_key",
            overwrite_name: None,
            observed_name: String::new(),
            pending: None,
            delete_pending: None,
            delete_confirm: None,
            clear_secret: false,
            error: None,
            message: None,
            _subscriptions: subscriptions,
        }
    }
}

fn field(label: &'static str, state: &Entity<InputState>, disabled: bool) -> Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().text_size(px(12.)).child(label))
        .child(Input::new(state).aria_label(label).disabled(disabled))
}

impl Desktop {
    pub(super) fn clear_model_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.model_editor.clear_secret {
            // Replace the editing entity, not merely its text: an undo operation
            // must not recover a credential after successful persistence.
            self.model_editor.api_key = cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder("新模型请输入密钥；已有配置可留空保留")
            });
            self.model_editor.clear_secret = false;
        }
    }

    fn edit_model(
        &mut self,
        row: Option<ModelRowView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.model_editor.pending.is_some()
            || self.model_editor.delete_pending.is_some()
            || self.model_switch_pending.is_some()
            || self.model_operation_uncertain
        {
            return;
        }
        self.model_editor.delete_confirm = None;
        self.model_editor.edit_title = match &row {
            Some(row) if row.saved => format!("编辑 {}", row.name),
            Some(row) => format!("配置 {}", row.name),
            None => "新增模型".into(),
        };
        self.model_editor.editing = true;
        let (name, base_url, model, context, protocol, auth) = match row {
            Some(row) => (
                row.name,
                row.base_url,
                row.model,
                row.context_window.to_string(),
                row.protocol,
                row.auth_mode,
            ),
            None => (
                String::new(),
                String::new(),
                String::new(),
                "128000".into(),
                "openai".into(),
                "api_key".into(),
            ),
        };
        for (input, value) in [
            (&self.model_editor.name, name),
            (&self.model_editor.base_url, base_url),
            (&self.model_editor.model, model),
            (&self.model_editor.context_window, context),
        ] {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        self.model_editor.protocol = match protocol.as_str() {
            "anthropic" => "anthropic",
            "responses" => "responses",
            _ => "openai",
        };
        self.model_editor.auth_mode = if auth == "codex_subscription" {
            "codex_subscription"
        } else {
            "api_key"
        };
        self.model_editor.overwrite_name = None;
        self.model_editor.error = None;
        self.model_editor.message = None;
        self.model_editor.clear_secret = true;
        self.clear_model_secret(window, cx);
        cx.notify();
    }

    fn save_model_form(&mut self, cx: &mut Context<Self>) {
        let session = &self.sessions[self.active];
        if self.endpoint.is_none()
            || !self.connected
            || session.models.is_empty()
            || session.busy
            || session.archived
            || session.history.loading
            || session.history.restoring
            || self.model_editor.pending.is_some()
            || self.model_editor.delete_pending.is_some()
            || self.model_switch_pending.is_some()
            || self.model_operation_uncertain
        {
            self.model_editor.error = Some("请连接服务，并等待当前会话就绪后再保存。".into());
            cx.notify();
            return;
        }
        let Some(id) = session.id else {
            return;
        };
        let editor = &self.model_editor;
        let draft = Draft {
            name: editor.name.read(cx).value().to_string(),
            base_url: editor.base_url.read(cx).value().to_string(),
            model: editor.model.read(cx).value().to_string(),
            context_window: editor.context_window.read(cx).value().to_string(),
            api_key: editor.api_key.read(cx).value().to_string(),
            protocol: editor.protocol.into(),
            auth_mode: editor.auth_mode.into(),
        };
        let overwrite = editor
            .overwrite_name
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case(draft.name.trim()));
        match draft.validate(&session.models, overwrite) {
            Err(message) => self.model_editor.error = Some(message),
            Ok(profile) => {
                let name = profile.name.clone();
                if self.submit(Op::SaveModel {
                    session: id,
                    profile,
                }) {
                    self.model_editor.pending = Some((id, name));
                    self.model_editor.error = None;
                    self.model_editor.message = Some("已发送保存请求，等待服务端确认。".into());
                } else {
                    self.model_editor.error =
                        Some("未能发送保存请求；输入已保留，请检查服务连接后重试。".into());
                }
            }
        }
        cx.notify();
    }

    fn delete_model(&mut self, name: String, cx: &mut Context<Self>) {
        let session = &self.sessions[self.active];
        if self.endpoint.is_none()
            || !self.connected
            || session.busy
            || session.archived
            || self.model_editor.pending.is_some()
            || self.model_editor.delete_pending.is_some()
            || self.model_switch_pending.is_some()
            || self.model_operation_uncertain
        {
            self.model_editor.error = Some("请等待当前会话空闲，并保持服务连接后再删除。".into());
            self.model_editor.delete_confirm = None;
            cx.notify();
            return;
        }
        let Some(id) = session.id else {
            self.model_editor.error = Some("当前会话还没有连上服务，暂时不能删除模型。".into());
            cx.notify();
            return;
        };
        let saved = session
            .models
            .iter()
            .any(|row| row.saved && row.name.eq_ignore_ascii_case(&name) && !row.active);
        if !saved {
            self.model_editor.error =
                Some("只能删除已保存且当前没有使用的模型。请先切换到其他模型。".into());
            self.model_editor.delete_confirm = None;
            cx.notify();
            return;
        }
        if self.submit(Op::DeleteModel {
            session: id,
            name: name.clone(),
        }) {
            self.model_editor.delete_pending = Some((id, name));
            self.model_editor.delete_confirm = None;
            self.model_editor.error = None;
            self.model_editor.message = Some("已发送删除请求，等待服务端确认。".into());
        } else {
            self.model_editor.error =
                Some("未能发送删除请求；模型配置未改动，请检查服务连接后重试。".into());
        }
        cx.notify();
    }

    pub(super) fn model_listed(&self, row: &ModelRowView) -> bool {
        row.saved
            || !self
                .preferences
                .hidden_models
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&row.name))
    }

    pub(super) fn hide_preset(&mut self, name: String, cx: &mut Context<Self>) {
        let blocked = self.sessions[self.active]
            .models
            .iter()
            .any(|row| row.name.eq_ignore_ascii_case(&name) && (row.saved || row.active));
        if blocked
            || self.model_editor.pending.is_some()
            || self.model_editor.delete_pending.is_some()
            || self.model_switch_pending.is_some()
            || self.model_operation_uncertain
        {
            self.model_editor.error = Some("当前正在使用或已保存的模型不能按预设移除。".into());
            self.model_editor.delete_confirm = None;
            cx.notify();
            return;
        }
        let mut preferences = self.preferences.clone();
        preferences.hidden_models.insert(name.clone());
        match preferences.save() {
            Ok(()) => {
                self.preferences = preferences;
                self.model_editor.delete_confirm = None;
                self.model_editor.error = None;
                self.model_editor.message = Some(format!("已从列表移除预设「{name}」。可撤销。"));
                self.last_removed = Some(removal::Removal::Preset(name));
                self.status = "已从列表移除预设，可撤销。项目文件未改动。".into();
            }
            Err(error) => {
                self.model_editor.error = Some(format!("没有移除：保存失败，{error}"));
            }
        }
        cx.notify();
    }

    pub(super) fn model_settings_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let editor = &self.model_editor;
        let session = &self.sessions[self.active];
        let pending = editor.pending.is_some();
        let delete_pending = editor.delete_pending.is_some();
        let edit_blocked = pending
            || delete_pending
            || self.model_switch_pending.is_some()
            || self.model_operation_uncertain;
        let muted = cx.theme().muted_foreground;
        if !editor.editing {
            return div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_4()
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(px(16.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child("我的模型"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(muted)
                                        .child("每个模型都可以删除。已保存的配置会从本机移除；内置预设只从列表拿掉，可撤销。"),
                                ),
                        )
                        .child(
                            Button::new("new-model-profile")
                                .primary()
                                .icon(IconName::Plus)
                                .label("新增模型")
                                .accessibility_label("新增自定义模型配置")
                                .disabled(edit_blocked)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.edit_model(None, window, cx)
                                })),
                        ),
                )
                .when_some(editor.error.clone(), |el, error| {
                    el.child(
                        div()
                            .text_size(px(12.))
                            .text_color(cx.theme().danger)
                            .child(error),
                    )
                })
                .when_some(editor.message.clone(), |el, message| {
                    el.child(div().text_size(px(12.)).text_color(muted).child(message))
                })
                .when(!session.models.iter().any(|row| self.model_listed(row)), |el| {
                    el.child(div().py_6().text_size(px(13.)).text_color(muted).child(
                        if self.endpoint.is_none() {
                            "演示模式没有服务端模型。连接真实服务后可保存配置。"
                        } else if !self.connected {
                            "连接本地服务后，已保存的模型与预设会显示在这里。"
                        } else {
                            "正在等待服务端模型清单；也可以先填写新增模型。"
                        },
                    ))
                })
                .children(session.models.iter().filter(|row| self.model_listed(row)).enumerate().map(|(i, row)| {
                    let row = row.clone();
                    div()
                        .w_full()
                        .min_w_0()
                        .p_4()
                        .rounded_xl()
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_3()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_size(px(14.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .child(row.name.clone()),
                                                )
                                                .when(row.active, |el| {
                                                    el.child(
                                                        div()
                                                            .text_size(px(11.))
                                                            .px_2()
                                                            .py_1()
                                                            .rounded_md()
                                                            .bg(cx.theme().accent)
                                                            .child("当前使用"),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(13.))
                                                .truncate()
                                                .child(row.model.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .gap_2()
                                                .text_size(px(11.))
                                                .text_color(muted)
                                                .child(match row.protocol.as_str() {
                                                    "openai" => "OpenAI Chat",
                                                    "responses" => "Responses",
                                                    "anthropic" => "Anthropic",
                                                    _ => "其他协议",
                                                })
                                                .child(if row.ready {
                                                    "凭据已配置"
                                                } else {
                                                    "待配置凭据"
                                                })
                                                .child(if row.saved {
                                                    "已保存"
                                                } else {
                                                    "内置预设"
                                                }),
                                        ),
                                )
                                .child({
                                    let confirming = editor
                                        .delete_confirm
                                        .as_ref()
                                        .is_some_and(|name| name.eq_ignore_ascii_case(&row.name));
                                    let delete_name = row.name.clone();
                                    let saved = row.saved;
                                    let edit_row = row.clone();
                                    if confirming {
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .flex_shrink_0()
                                            .child(
                                                Button::new(("cancel-delete-model", i))
                                                    .ghost()
                                                    .small()
                                                    .label("取消")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.model_editor.delete_confirm = None;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new(("confirm-delete-model", i))
                                                    .danger()
                                                    .small()
                                                    .label("确认删除")
                                                    .accessibility_label(format!(
                                                        "确认删除模型 {}",
                                                        delete_name
                                                    ))
                                                    .tooltip(if saved {
                                                        "从本机配置中删除这个模型及其凭据，不删除项目文件"
                                                    } else {
                                                        "从列表移除这个内置预设，可撤销。不删除项目文件"
                                                    })
                                                    .disabled(edit_blocked)
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if saved {
                                                            this.delete_model(delete_name.clone(), cx)
                                                        } else {
                                                            this.hide_preset(delete_name.clone(), cx)
                                                        }
                                                    })),
                                            )
                                            .into_any_element()
                                    } else {
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .flex_shrink_0()
                                            .child(
                                                Button::new(("edit-model-profile", i))
                                                    .ghost()
                                                    .small()
                                                    .label("编辑")
                                                    .accessibility_label(format!(
                                                        "编辑模型 {}",
                                                        edit_row.name
                                                    ))
                                                    .tooltip(format!(
                                                        "{}\n{}",
                                                        edit_row.model, edit_row.base_url
                                                    ))
                                                    .disabled(edit_blocked)
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        this.edit_model(Some(edit_row.clone()), window, cx)
                                                    })),
                                            )
                                            .child({
                                                let name = row.name.clone();
                                                let active = row.active;
                                                let saved = row.saved;
                                                Button::new(("delete-model-profile", i))
                                                    .ghost()
                                                    .small()
                                                    .danger()
                                                    .label("删除")
                                                    .accessibility_label(format!("删除模型 {}", name))
                                                    .tooltip(if active {
                                                        "当前正在使用，请先切换到其他模型再删除"
                                                    } else if saved {
                                                        "删除已保存的模型配置和凭据，不删除项目文件"
                                                    } else {
                                                        "从列表移除这个内置预设，可撤销"
                                                    })
                                                    .disabled(
                                                        edit_blocked || active || (saved && session.busy),
                                                    )
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.model_editor.delete_confirm = Some(name.clone());
                                                        this.model_editor.error = None;
                                                        this.model_editor.message = None;
                                                        cx.notify();
                                                    }))
                                            })
                                            .into_any_element()
                                    }
                                }),
                        )
                }))
                .into_any_element();
        }
        let ready = self.endpoint.is_some()
            && self.connected
            && session.id.is_some()
            && !session.models.is_empty()
            && !session.busy
            && !session.archived
            && !session.history.loading
            && !session.history.restoring
            && !pending
            && self.model_switch_pending.is_none()
            && !self.model_operation_uncertain;
        let name = editor.name.read(cx).value().to_string();
        let exists = session
            .models
            .iter()
            .any(|row| row.name.eq_ignore_ascii_case(name.trim()));
        let overwrite = editor
            .overwrite_name
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case(name.trim()));
        div().w_full().min_w_0().flex().flex_col().gap_3()
            .child(Button::new("back-model-list").ghost().small().icon(IconName::ArrowLeft).label("返回模型列表").disabled(pending)
                .on_click(cx.listener(|this,_,window,cx| {
                    this.model_editor.editing=false;
                    this.model_editor.clear_secret=true;
                    this.clear_model_secret(window,cx);
                    cx.notify();
                })))
            .child(div().text_size(px(17.)).font_weight(FontWeight::SEMIBOLD).child(editor.edit_title.clone()))
            .child(div().mb_2().text_size(px(12.)).text_color(muted).child("填写连接信息后保存并使用。未保存的修改不会写入服务端。"))
            .child(field("配置名称",&editor.name,pending))
            .child(field("API Base URL",&editor.base_url,pending))
            .child(div().text_size(px(12.)).text_color(muted).child("使用 HTTPS；仅本机 localhost / loopback 可使用 HTTP。URL 不接受内嵌凭据、查询参数或片段。"))
            .child(field("模型 ID",&editor.model,pending))
            .child(field("上下文窗口（tokens）",&editor.context_window,pending))
            .child(div().text_size(px(12.)).child("认证方式"))
            .child(div().flex().flex_wrap().gap_2().children([("api_key","API Key"),("codex_subscription","本机 Codex 登录")].into_iter().enumerate().map(|(i,(auth,label))| {
                Button::new(("model-auth",i)).small().label(label).disabled(pending)
                    .when(editor.auth_mode==auth,|b|b.primary().icon(IconName::Check))
                    .on_click(cx.listener(move|this,_,_,cx| {
                        this.model_editor.auth_mode=auth;
                        if auth=="codex_subscription" {this.model_editor.protocol="responses";this.model_editor.clear_secret=true;}
                        this.model_editor.overwrite_name=None;this.model_editor.message=None;cx.notify();
                    }))
            })))
            .child(div().text_size(px(12.)).child("API 协议"))
            .child(div().flex().flex_wrap().gap_2().children([("openai","OpenAI Chat"),("responses","Responses"),("anthropic","Anthropic")].into_iter().enumerate().map(|(i,(protocol,label))| {
                Button::new(("model-protocol",i)).small().label(label).disabled(pending||editor.auth_mode=="codex_subscription")
                    .when(editor.protocol==protocol,|b|b.primary().icon(IconName::Check))
                    .on_click(cx.listener(move|this,_,_,cx|{this.model_editor.protocol=protocol;this.model_editor.overwrite_name=None;this.model_editor.message=None;cx.notify();}))
            })))
            .when(editor.auth_mode=="api_key",|el|el
                .child(div().text_size(px(12.)).child("API Key"))
                .child(Input::new(&editor.api_key).content_type(InputContentType::Password).aria_label("API Key（安全输入）").disabled(pending))
                .child(div().text_size(px(12.)).text_color(muted).child("已有配置可留空保留密钥；更换服务地址或新建配置需重新输入。不会读取或显示旧密钥。")))
            .when(editor.auth_mode=="codex_subscription",|el|el.child(div().text_size(px(12.)).text_color(muted).child("沿用本机 Codex 登录，仅允许官方 https://chatgpt.com/backend-api/codex 端点。无需填写 API Key。")))
            .when(exists,|el|el.child(Button::new("confirm-model-overwrite").ghost().justify_start().disabled(pending)
                .icon(if overwrite {IconName::Check}else{IconName::Minus})
                .label(if overwrite {"已确认：覆盖同名配置"}else{"确认覆盖同名配置"})
                .accessibility_label(if overwrite {"覆盖同名配置，已确认"}else{"覆盖同名配置，未确认"})
                .on_click(cx.listener(|this,_,_,cx| {
                    let name=this.model_editor.name.read(cx).value().trim().to_owned();
                    if this.model_editor.overwrite_name.as_deref().is_some_and(|value|value.eq_ignore_ascii_case(&name)) {this.model_editor.overwrite_name=None;} else {this.model_editor.overwrite_name=Some(name);}
                    cx.notify();
                }))))
            .when_some(editor.error.clone(),|el,error|el.child(div().text_size(px(12.)).text_color(cx.theme().danger).child(error)))
            .when_some(editor.message.clone(),|el,message|el.child(div().text_size(px(12.)).text_color(muted).child(message)))
            .child(div().flex().flex_wrap().items_center().gap_3()
                .child(Button::new("save-use-model").primary().label(if pending {"等待服务端确认…"}else{"保存并使用"}).disabled(!ready)
                    .on_click(cx.listener(|this,_,_,cx|this.save_model_form(cx))))
                .child(div().text_size(px(12.)).text_color(muted).child("保存到 harness，并切换当前会话；不会自动发起模型请求。")))
            .into_any_element()
    }
}
