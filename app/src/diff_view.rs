//! Native unified diff rows. Parent owns virtual scrolling, file selection, and refresh.
use gpui::component::ActiveTheme;
use gpui::prelude::*;
use gpui::*;
use gpui_kit as gpui;
use modu_app::diff::{DiffDocument, DiffLine, LineKind};

/// Semantic diff palette, shared by every row; signs remain visible without color perception.
struct DiffPalette {
    background: u32,
    foreground: u32,
    muted: u32,
    addition_bg: u32,
    addition_fg: u32,
    deletion_bg: u32,
    deletion_fg: u32,
    hunk_bg: u32,
    hunk_fg: u32,
}
impl DiffPalette {
    fn new(dark: bool) -> Self {
        if dark {
            Self {
                background: 0x10131a,
                foreground: 0xe6e9ef,
                muted: 0x8e97a6,
                addition_bg: 0x12261c,
                addition_fg: 0x8fd9ae,
                deletion_bg: 0x2c181c,
                deletion_fg: 0xf0b4b6,
                hunk_bg: 0x161c2c,
                hunk_fg: 0xa8b7f5,
            }
        } else {
            Self {
                background: 0xf6f7f9,
                foreground: 0x1b1e26,
                muted: 0x5c6573,
                addition_bg: 0xe8f7eb,
                addition_fg: 0x205d32,
                deletion_bg: 0xffebed,
                deletion_fg: 0x90272e,
                hunk_bg: 0xedf3fc,
                hunk_fg: 0x355f98,
            }
        }
    }
}

/// Fixed-height row for a virtualized list. Host must permit horizontal scrolling;
/// content is never ellipsized or silently clipped into a misleading complete diff.
pub fn line_view(line: &DiffLine, dark: bool, cx: &App) -> AnyElement {
    let colors = DiffPalette::new(dark);
    let (background, foreground, sign) = match line.kind {
        LineKind::Addition => (colors.addition_bg, colors.addition_fg, "+"),
        LineKind::Deletion => (colors.deletion_bg, colors.deletion_fg, "−"),
        LineKind::Hunk => (colors.hunk_bg, colors.hunk_fg, "@"),
        LineKind::Meta => (colors.background, colors.muted, "·"),
        LineKind::Context => (colors.background, colors.foreground, " "),
    };
    let number = |value: Option<usize>| {
        div()
            .w(px(48.))
            .flex_shrink_0()
            .text_right()
            .pr_2()
            .text_color(rgb(colors.muted))
            .child(value.map(|n| n.to_string()).unwrap_or_default())
    };
    div()
        .flex()
        .items_center()
        .h(line_height(cx))
        .min_w_full()
        .font_family(cx.theme().mono_font_family.clone())
        .text_size(cx.theme().mono_font_size)
        .line_height(line_height(cx))
        .whitespace_nowrap()
        .bg(rgb(background))
        .text_color(rgb(foreground))
        .child(number(line.old_line))
        .child(number(line.new_line))
        .child(div().w(px(24.)).flex_shrink_0().text_center().child(sign))
        .child(
            div()
                .flex_shrink_0()
                .pr_4()
                .child(line.text.replace('\t', "    ")),
        )
        .into_any_element()
}

pub fn line_height(cx: &App) -> Pixels {
    cx.theme().mono_font_size * 1.75
}

pub fn summary_view(document: &DiffDocument) -> AnyElement {
    let heading = if let Some(old) = &document.file.old_path {
        format!("{old} → {}", document.file.path)
    } else {
        document.file.path.clone()
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .px_4()
        .py_3()
        .child(
            div()
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(heading),
        )
        .child(div().text_size(px(12.)).child(format!(
            "{} · {}  +{}  −{}{}",
            document.file.area.label(),
            document.file.status,
            document.additions,
            document.deletions,
            if document.binary { " · 二进制" } else { "" }
        )))
        .when_some(document.notice.as_ref(), |view, notice| {
            view.child(div().text_size(px(12.)).child(notice.clone()))
        })
        .into_any_element()
}
