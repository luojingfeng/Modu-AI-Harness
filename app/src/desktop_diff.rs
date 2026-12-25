use super::*;
use modu_app::diff::{ChangeSet, DiffDocument};

/// Right-hand inspector page for workspace diffs. Header no longer opens this.
pub(super) const CHANGES_TAB: usize = 4;

pub(super) struct DiffState {
    pub open: bool,
    scope: String,
    changes: Option<ChangeSet>,
    document: Option<DiffDocument>,
    selected: Option<usize>,
    full: bool,
    loading: bool,
    error: Option<String>,
    generation: usize,
    rows: ListState,
    file_page: usize,
    columns: usize,
}
impl Default for DiffState {
    fn default() -> Self {
        Self {
            open: false,
            scope: String::new(),
            changes: None,
            document: None,
            selected: None,
            full: false,
            loading: false,
            error: None,
            generation: 0,
            rows: ListState::new(0, ListAlignment::Top, px(200.)),
            file_page: 0,
            columns: 80,
        }
    }
}

impl Desktop {
    pub(super) fn open_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.details = true;
        self.detail_tab = CHANGES_TAB;
        self.settings = false;
        self.history_open = false;
        self.diff.open = false;
        if self.diff.scope != self.workspace || self.diff.changes.is_none() {
            self.refresh_diff(window, cx);
        }
        cx.notify();
    }

    pub(super) fn ensure_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.detail_tab == CHANGES_TAB
            && (self.diff.scope != self.workspace || self.diff.changes.is_none())
        {
            self.refresh_diff(window, cx);
        }
    }
    pub(super) fn refresh_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.diff.generation += 1;
        let generation = self.diff.generation;
        let scope = self.workspace.clone();
        self.diff.scope = scope.clone();
        self.diff.loading = true;
        self.diff.error = None;
        self.diff.document = None;
        self.diff.changes = None;
        self.diff.selected = None;
        self.diff.file_page = 0;
        let task = cx
            .background_executor()
            .spawn(async move { modu_app::diff::load_changes(std::path::Path::new(&scope)) });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |this, w, cx| {
                if this.diff.generation != generation {
                    return;
                }
                this.diff.loading = false;
                match result {
                    Ok(changes) => {
                        let has_files = !changes.files.is_empty();
                        this.diff.changes = Some(changes);
                        if has_files {
                            this.select_diff(0, w, cx);
                        }
                    }
                    Err(e) => this.diff.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn select_diff(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(changes) = &self.diff.changes else {
            return;
        };
        let Some(file) = changes.files.get(index).cloned() else {
            return;
        };
        let root = changes.root.clone();
        let full = self.diff.full;
        self.diff.generation += 1;
        let generation = self.diff.generation;
        self.diff.selected = Some(index);
        self.diff.loading = true;
        self.diff.error = None;
        self.diff.document = None;
        let task = cx
            .background_executor()
            .spawn(async move { modu_app::diff::load_diff(&root, &file, full) });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |this, _, cx| {
                if this.diff.generation != generation {
                    return;
                }
                this.diff.loading = false;
                match result {
                    Ok(doc) => {
                        this.diff.columns = doc
                            .lines
                            .iter()
                            .map(|l| {
                                l.text
                                    .chars()
                                    .map(|c| {
                                        if c == '\t' {
                                            4
                                        } else if c.is_ascii() {
                                            1
                                        } else {
                                            2
                                        }
                                    })
                                    .sum::<usize>()
                            })
                            .max()
                            .unwrap_or(80);
                        this.diff.rows.reset(doc.lines.len());
                        this.diff.document = Some(doc);
                    }
                    Err(e) => this.diff.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn diff_workspace(&self, cx: &mut Context<Self>) -> AnyElement {
        let dark = cx.theme().is_dark();
        let view = cx.entity();
        let rows = list(self.diff.rows.clone(), move |i, _, cx| {
            view.read(cx)
                .diff
                .document
                .as_ref()
                .and_then(|d| d.lines.get(i))
                .map(|line| diff_view::line_view(line, dark, cx))
                .unwrap_or_else(|| div().into_any_element())
        })
        .flex_1()
        .min_h_0()
        .w(px(160.
            + self.diff.columns as f32
                * self.preferences.code_font_size as f32
                * 0.65))
        .min_w_full();
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .px_3()
                    .pt_2()
                    .pb_1()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new("refresh-diff")
                            .small()
                            .ghost()
                            .label("刷新")
                            .disabled(self.diff.loading)
                            .on_click(cx.listener(|this, _, w, cx| this.refresh_diff(w, cx))),
                    )
                    .child(
                        Button::new("diff-context")
                            .small()
                            .ghost()
                            .label(if self.diff.full {
                                "只看片段"
                            } else {
                                "完整上下文"
                            })
                            .disabled(self.diff.loading)
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.diff.full = !this.diff.full;
                                if let Some(index) = this.diff.selected {
                                    this.select_diff(index, w, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("copy-diff")
                            .small()
                            .ghost()
                            .label("复制")
                            .disabled(self.diff.document.is_none())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(doc) = &this.diff.document {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        doc.raw_patch.clone(),
                                    ));
                                }
                            })),
                    ),
            )
            .child(
                div()
                    .px_3()
                    .pb_2()
                    .text_size(px(11.))
                    .text_color(cx.theme().muted_foreground)
                    .child("只读工作区快照，包含手动改动"),
            )
            .when(self.diff.loading, |el| {
                el.child(div().px_5().py_2().child("正在读取变更…"))
            })
            .when_some(self.diff.error.clone(), |el, e| {
                el.child(div().px_5().py_3().text_color(cx.theme().danger).child(e))
            })
            .when(
                self.diff
                    .changes
                    .as_ref()
                    .is_some_and(|c| c.files.is_empty()),
                |el| el.child(div().p_5().child("工作区没有 Git 变更。")),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("diff-files")
                            .max_h(px(160.))
                            .overflow_y_scroll()
                            .px_3()
                            .py_2()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .children(
                                self.diff
                                    .changes
                                    .iter()
                                    .flat_map(|c| c.files.iter())
                                    .enumerate()
                                    .skip(self.diff.file_page * 100)
                                    .take(100)
                                    .map(|(i, file)| {
                                        Button::new(("diff-file", i))
                                            .ghost()
                                            .small()
                                            .w_full()
                                            .justify_start()
                                            .label(format!(
                                                "{}  {}  {}",
                                                file.area.label(),
                                                file.status,
                                                file.path
                                            ))
                                            .tooltip(file.path.clone())
                                            .disabled(self.diff.loading)
                                            .when(self.diff.selected == Some(i), |b| {
                                                b.bg(cx.theme().accent)
                                            })
                                            .on_click(cx.listener(move |this, _, w, cx| {
                                                this.select_diff(i, w, cx)
                                            }))
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .px_3()
                            .flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("diff-files-prev")
                                    .ghost()
                                    .small()
                                    .label("上一组文件")
                                    .disabled(self.diff.file_page == 0)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.diff.file_page = this.diff.file_page.saturating_sub(1);
                                        cx.notify();
                                    })),
                            )
                            .child(div().text_size(px(11.)).child(format!(
                                "{} 个变更 · 第 {} 组",
                                self.diff.changes.as_ref().map_or(0, |c| c.files.len()),
                                self.diff.file_page + 1
                            )))
                            .child(
                                Button::new("diff-files-next")
                                    .ghost()
                                    .small()
                                    .label("下一组文件")
                                    .disabled(self.diff.changes.as_ref().is_none_or(|c| {
                                        (self.diff.file_page + 1) * 100 >= c.files.len()
                                    }))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.diff.file_page += 1;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when_some(self.diff.document.as_ref(), |el, doc| {
                        el.child(diff_view::summary_view(doc))
                    })
                    .child(
                        div()
                            .id("diff-lines-x")
                            .flex_1()
                            .min_h_0()
                            .overflow_x_scroll()
                            .flex()
                            .flex_col()
                            .child(rows),
                    ),
            )
            .into_any_element()
    }
}
