use super::*;
use gpui::assets::IconName;
use modu_app::history::PAGE_SIZE;

impl Desktop {
    pub(super) fn refresh_history(&mut self) {
        if self.endpoint.is_none() {
            return;
        }
        let Some(session) = self.sessions.iter().find_map(|s| s.id) else {
            return;
        };
        if !self.history_loading && self.submit(Op::ListSessions { session }) {
            self.history_loading = true;
            self.history_error = None;
        }
    }

    fn restore_history(
        &mut self,
        row: modu_protocol::SessionSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending_restore.is_some() {
            return;
        }
        if let Some(index) = self
            .sessions
            .iter()
            .position(|s| !s.archived && s.history.source_id.as_deref() == Some(&row.id))
        {
            self.switch_session(index, window, cx);
            self.history_open = false;
            return;
        }
        // Resume on a fresh server container; never replace/interrupt a live tab.
        if self.new_session_in(row.cwd.clone(), window, cx) {
            let index = self.active;
            self.sessions[index].title = self
                .preferences
                .session_titles
                .get(&row.id)
                .cloned()
                .unwrap_or(row.title);
            self.sessions[index].title_locked =
                self.preferences.session_titles.contains_key(&row.id);
            self.sessions[index].history.loading = true;
            self.sessions[index].history.restoring = true;
            self.sessions[index].phase = "正在恢复历史…".into();
            self.pending_restore = Some((index, row.id));
            self.history_open = false;
            cx.notify();
        }
    }

    pub(super) fn request_history_page(&mut self, index: usize, from: usize) {
        let s = &self.sessions[index];
        if s.busy || s.history.loading || s.archived {
            return;
        }
        if let Some(session) = s.id
            && self.submit(Op::GetHistoryPage {
                session,
                from,
                len: PAGE_SIZE,
            })
        {
            let s = &mut self.sessions[index];
            s.history.pending = Some(from);
            s.history.loading = true;
            s.error = None;
        }
    }

    pub(super) fn history_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let start = self.history_catalog_page * 20;
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .px_6()
                    .py_4()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("历史会话"),
                            )
                            .child(
                                Button::new("refresh-history")
                                    .ghost()
                                    .small()
                                    .label("刷新")
                                    .disabled(self.history_loading || !self.connected)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_history();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("close-history")
                                    .ghost()
                                    .small()
                                    .label("返回对话")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.history_open = false;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(cx.theme().muted_foreground)
                            .child(
                                "来自本地 harness 的全部项目。恢复会创建续接会话，保留原始记录。",
                            ),
                    )
                    .when(self.history_loading, |el| el.child("正在读取历史…"))
                    .when_some(self.history_error.clone(), |el, e| {
                        el.child(div().text_color(cx.theme().danger).child(e))
                    })
                    .when(
                        !self.history_loading && self.history_rows.is_empty(),
                        |el| el.child("尚无已保存的对话。完成一次真实对话后可在这里恢复。"),
                    )
                    .child(
                        div()
                            .id("history-catalog")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .children(
                                self.history_rows
                                    .iter()
                                    .enumerate()
                                    .skip(start)
                                    .take(20)
                                    .map(|(i, row)| {
                                        let row = row.clone();
                                        let remove_row = row.clone();
                                        let remove_title = row.title.clone();
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .min_w_0()
                                            .py_1()
                                            .when(i > start, |el| {
                                                el.border_t_1().border_color(cx.theme().border)
                                            })
                                            .child(
                                                Button::new(("restore-history", i))
                                                    .ghost()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .h_auto()
                                                    .py_3()
                                                    .justify_start()
                                                    .accessibility_label(format!(
                                                        "恢复历史：{}",
                                                        row.title
                                                    ))
                                                    .disabled(
                                                        !self.connected
                                                            || self.pending_restore.is_some(),
                                                    )
                                                    .child(
                                                        div()
                                                            .w_full()
                                                            .min_w_0()
                                                            .flex()
                                                            .flex_col()
                                                            .gap_1()
                                                            .child(
                                                                div()
                                                                    .truncate()
                                                                    .child(row.title.clone()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(11.))
                                                                    .text_color(
                                                                        cx.theme().muted_foreground,
                                                                    )
                                                                    .truncate()
                                                                    .child(format!(
                                                                        "{}  ·  {}",
                                                                        row.cwd, row.model
                                                                    )),
                                                            ),
                                                    )
                                                    .tooltip(format!("{}\n{}", row.title, row.cwd))
                                                    .on_click(cx.listener(
                                                        move |this, _, w, cx| {
                                                            this.restore_history(row.clone(), w, cx)
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new(("remove-history", i))
                                                    .ghost()
                                                    .small()
                                                    .icon(IconName::Trash)
                                                    .accessibility_label(format!(
                                                        "移除历史记录：{}",
                                                        remove_title
                                                    ))
                                                    .tooltip("从 App 移除历史记录，不删除项目文件")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.removal =
                                                                Some(removal::Removal::History {
                                                                    row: remove_row.clone(),
                                                                });
                                                            cx.notify();
                                                        },
                                                    )),
                                            )
                                    }),
                            ),
                    ),
            )
            .child(
                super::ui::chrome_footer(cx)
                    .px_6()
                    .gap_2()
                    .child(
                        Button::new("history-prev")
                            .small()
                            .label("上一页")
                            .disabled(start == 0)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.history_catalog_page =
                                    this.history_catalog_page.saturating_sub(1);
                                cx.notify();
                            })),
                    )
                    .child(div().text_size(px(12.)).child(format!(
                        "{} 个会话 · 第 {} 页",
                        self.history_rows.len(),
                        self.history_catalog_page + 1
                    )))
                    .child(
                        Button::new("history-next")
                            .small()
                            .label("下一页")
                            .disabled(start + 20 >= self.history_rows.len())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.history_catalog_page += 1;
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn history_navigation(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = &self.sessions[self.active];
        let p = &s.history;
        let disabled = p.loading || s.busy || s.archived || !self.connected;
        div()
            .px_6()
            .py_2()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .text_size(px(11.))
            .child(
                Button::new("earlier-history")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronLeft)
                    .label("更早记录")
                    .disabled(disabled || p.from == 0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        let from = this.sessions[this.active]
                            .history
                            .from
                            .saturating_sub(PAGE_SIZE);
                        this.request_history_page(this.active, from);
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(if p.loading {
                        "正在读取历史…".into()
                    } else {
                        format!(
                            "记录 {}–{} / {}",
                            if p.total == 0 { 0 } else { p.from + 1 },
                            p.next,
                            p.total
                        )
                    }),
            )
            .child(
                Button::new("later-history")
                    .ghost()
                    .small()
                    .label("较新记录")
                    .disabled(disabled || p.next >= p.total)
                    .on_click(cx.listener(|this, _, _, cx| {
                        let from = this.sessions[this.active].history.next;
                        this.request_history_page(this.active, from);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("latest-history")
                    .ghost()
                    .small()
                    .label("回到最新 / 重新读取")
                    .disabled(disabled)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.request_history_page(this.active, usize::MAX);
                        cx.notify();
                    })),
            )
            .into_any_element()
    }
}
