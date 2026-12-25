//! App-only removal. Never unlink project files or harness session logs.
use super::*;

#[derive(Clone)]
pub(super) enum Removal {
    Session {
        index: usize,
        generation: usize,
        title: String,
    },
    History {
        row: modu_protocol::SessionSummary,
    },
    Project(String),
    /// A builtin preset removed from this app's lists. Nothing was deleted on disk.
    Preset(String),
}

impl Desktop {
    pub(super) fn can_remove_session(&self, index: usize) -> bool {
        let s = &self.sessions[index];
        s.removable()
            && (self.endpoint.is_none() || s.id.is_some() || s.archived)
            && !self.model_switch_pending.is_some_and(|id| s.id == Some(id))
            && !self
                .model_editor
                .pending
                .as_ref()
                .is_some_and(|(id, _)| Some(*id) == s.id)
    }

    pub(super) fn request_remove_session(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.can_remove_session(index) {
            self.removal = Some(Removal::Session {
                index,
                generation: self.demo_generation[index],
                title: self.sessions[index].title.clone(),
            });
            cx.notify();
        }
    }

    pub(super) fn confirm_removal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.removal.take() else {
            return;
        };
        match target.clone() {
            Removal::Session {
                index, generation, ..
            } => {
                if self.demo_generation.get(index) != Some(&generation)
                    || !self.can_remove_session(index)
                {
                    self.status = "会话状态已变化，请等待任务完成后再移除。".into();
                } else {
                    let id = self.sessions[index].id;
                    if self.renaming == Some(index) {
                        self.renaming = None;
                    }
                    if self.session_menu == Some(index) {
                        self.session_menu = None;
                    }
                    self.last_removed = None;
                    self.sessions[index].close_local();
                    self.demo_generation[index] += 1;
                    self.drafts[index].clear();
                    if let Some(session) = id {
                        self.submit(Op::Unsubscribe { session });
                    }
                    if self.active == index {
                        // Clear before switching: switch_session saves the outgoing draft.
                        self.composer
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        if let Some(next) = self.sessions.iter().position(|s| !s.hidden) {
                            self.switch_session(next, window, cx);
                        }
                    }
                    self.list_session = usize::MAX;
                    self.sync_list();
                    self.status = "已从本窗口移除会话与草稿；历史日志和项目文件未删除。".into();
                }
            }
            Removal::History { row } => {
                let mut preferences = self.preferences.clone();
                preferences.removed_history.insert(row.id.clone());
                match preferences.save() {
                    Ok(()) => {
                        self.preferences = preferences;
                        self.history_rows.retain(|r| r.id != row.id);
                        self.history_catalog_page = self
                            .history_catalog_page
                            .min(self.history_rows.len().saturating_sub(1) / 20);
                        self.last_removed = Some(target);
                        self.status =
                            "已从 App 移除历史记录；项目文件和 harness 原始日志保留，可撤销。"
                                .into();
                    }
                    Err(e) => self.status = format!("未移除记录：保存失败，{e}"),
                }
            }
            Removal::Project(path) => {
                let mut preferences = self.preferences.clone();
                preferences.removed_projects.insert(path.clone());
                if preferences.workspace.as_deref() == Some(&path) {
                    preferences.workspace = None;
                }
                match preferences.save() {
                    Ok(()) => {
                        self.preferences = preferences;
                        self.last_removed = Some(target);
                        self.status =
                            "已从 App 项目列表移除；目录与打开的会话未变，可重新打开项目。".into();
                    }
                    Err(e) => self.status = format!("未移除项目：保存失败，{e}"),
                }
            }
            Removal::Preset(name) => self.hide_preset(name, cx),
        }
        cx.notify();
    }

    pub(super) fn undo_removal(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.last_removed.clone() else {
            return;
        };
        let mut preferences = self.preferences.clone();
        match &target {
            Removal::History { row } => {
                preferences.removed_history.remove(&row.id);
            }
            Removal::Project(path) => {
                preferences.removed_projects.remove(path);
            }
            Removal::Preset(name) => {
                preferences
                    .hidden_models
                    .retain(|saved| !saved.eq_ignore_ascii_case(name));
            }
            Removal::Session { .. } => return,
        }
        match preferences.save() {
            Ok(()) => {
                self.preferences = preferences;
                if let Removal::History { row } = target {
                    modu_app::history::restore_catalog_row(&mut self.history_rows, row);
                }
                self.last_removed = None;
                self.refresh_history();
                self.status = "已撤销移除。".into();
            }
            Err(e) => self.status = format!("撤销失败：{e}"),
        }
        cx.notify();
    }

    pub(super) fn removal_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let (title, description) = match self.removal.as_ref().expect("visible removal") {
            Removal::Session { title, .. } => (
                format!("移除会话「{title}」？"),
                "仅清除本窗口的对话显示和未发送草稿。已保存的历史可从历史页恢复；不删除任何项目文件。",
            ),
            Removal::History { row } => (
                format!("移除历史记录「{}」？", row.title),
                "从 App 历史列表持久化移除，可撤销。不会删除项目目录、源文件或 harness 原始日志，也不终止运行任务。",
            ),
            Removal::Project(path) => (
                format!("从 App 移除项目「{path}」？"),
                "仅移除项目入口。目录、文件、历史和正在运行的会话全部保留；可通过打开项目重新添加。",
            ),
            Removal::Preset(name) => (
                format!("移除预设「{name}」？"),
                "只从本机列表拿掉这个预设，可撤销。不会删除项目文件。",
            ),
        };
        div()
            .mx_5()
            .my_2()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().warning)
            .bg(cx.theme().muted)
            .flex()
            .flex_col()
            .gap_3()
            .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
            .child(div().text_size(px(12.)).child(description))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("cancel-removal")
                            .label("取消")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.removal = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("confirm-removal")
                            .danger()
                            .label("确认移除")
                            .on_click(cx.listener(|this, _, w, cx| this.confirm_removal(w, cx))),
                    ),
            )
            .into_any_element()
    }
}
