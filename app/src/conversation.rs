//! Native, selectable rich conversation content; no HTML surface or second parser.
use gpui::assets::IconName;
use gpui::component::{
    ActiveTheme, Sizable,
    button::{Button, ButtonVariants},
    text::{TextView, TextViewStyle},
};
use gpui::prelude::*;
use gpui::*;
use gpui_kit as gpui;
use modu_app::model::Message;

/// Deliberately opt-in fixture. Never inject sample answers into live sessions.
pub const RENDER_QA_MARKDOWN: &str = r#"## 清晰的表达，从内容开始

把注意力放在任务本身。**重点信息**、自然的段落间距与 `inline code`，让长对话依然容易阅读。

> 先理解问题，再让工具完成工作。每一个重要的动作，都应当有明确的反馈。

### 一次有条理的协作

1. 阅读项目结构与现有约定。
2. 提出改动，并说明关键取舍。
3. 运行检查，记录可验证的结果。

| 内容 | 呈现方式 | 交互 |
| --- | --- | --- |
| Markdown | 标题、列表、引用 | 选择与复制 |
| 代码 | 语法高亮、语言标识 | 一键复制代码 |
| 长表格 | 自适应列宽 | 空间不足时横向滚动 |

### 原生 Rust

```rust
fn main() {
    let message = "你好，Modu";
    println!("{message}");
}
```

支持中文、**粗体**、*强调*、~~修订~~与 [Rust 文档](https://doc.rust-lang.org/)。
"#;

fn identity(session: usize, message: usize) -> SharedString {
    format!("conversation/{session}/{message}").into()
}

fn message_widths(available: Pixels, user: bool) -> (Pixels, Pixels, Pixels) {
    let column = available.max(px(1.)).min(px(720.));
    let bubble = if user { column.min(px(560.)) } else { column };
    let text = (bubble - if user { px(32.) } else { px(0.) }).max(px(1.));
    (column, bubble, text)
}

fn rich_style() -> TextViewStyle {
    let mut code = StyleRefinement::default();
    code.padding.top = Some(px(48.).into());
    code.padding.bottom = Some(px(16.).into());
    code.padding.left = Some(px(16.).into());
    code.padding.right = Some(px(16.).into());
    code.corner_radii.top_left = Some(px(10.).into());
    code.corner_radii.top_right = Some(px(10.).into());
    code.corner_radii.bottom_left = Some(px(10.).into());
    code.corner_radii.bottom_right = Some(px(10.).into());
    let mut table = StyleRefinement::default();
    table.overflow.x = Some(Overflow::Scroll);
    TextViewStyle::default()
        .paragraph_gap(rems(0.85))
        .heading_font_size(|level, base| {
            base * (match level {
                1 => 24.,
                2 => 20.,
                3 => 17.,
                _ => 15.,
            } / 14.)
        })
        .code_block(code)
        .table(table)
}

pub fn message(
    message: &Message,
    session_key: usize,
    content_width: Pixels,
    cx: &App,
) -> AnyElement {
    let user = message.role == "你";
    let (column_width, bubble_width, body_width) = message_widths(content_width, user);
    let copied = message.text.clone();
    let message_id = identity(session_key, message.id);
    // TextView's keyed state parses only changed source and retains selection,
    // incremental Markdown and highlighted code across frames. Session identity
    // is essential because each Transcript numbers messages from zero.
    let body = TextView::markdown(message_id.clone(), message.text.clone())
        // Give the native text measurer a definite width, rather than its
        // intrinsic max-content width inside the conversation's flex column.
        .w(body_width.max(px(1.)))
        .min_w_0()
        .whitespace_normal()
        .text_size(cx.theme().font_size)
        .line_height(relative(1.65))
        .font_weight(FontWeight::NORMAL)
        .style(rich_style())
        .selectable(true)
        .stream_fade(!user)
        .code_block_actions(|code, _, cx| {
            let source = code.code();
            div()
                .flex()
                .items_center()
                .gap_3()
                .text_size(px(12.))
                .text_color(cx.theme().muted_foreground)
                .child(code.lang().unwrap_or_else(|| "text".into()))
                .child(
                    Button::new("copy-code")
                        .ghost()
                        .small()
                        .icon(IconName::Copy)
                        .label("复制代码")
                        .tooltip("复制此代码块")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(source.to_string()));
                        }),
                )
        });
    div()
        .id(message_id)
        .w_full()
        .min_w_0()
        .px_6()
        .py_4()
        .child(
            div()
                .w(column_width)
                .min_w_0()
                .max_w(px(720.))
                .mx_auto()
                .flex()
                .flex_col()
                .when(user, |el| el.items_end())
                .child(
                    div()
                        .w(bubble_width)
                        .min_w_0()
                        .max_w_full()
                        .whitespace_normal()
                        .font_weight(FontWeight::NORMAL)
                        .text_size(cx.theme().font_size)
                        .line_height(relative(1.65))
                        .text_color(cx.theme().foreground)
                        .when(user, |el| {
                            el.max_w(px(560.))
                                .px_4()
                                .py_3()
                                .rounded(px(16.))
                                .border_1()
                                .border_color(cx.theme().border)
                                .bg(cx.theme().muted)
                        })
                        .child(body),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .mt_2()
                        .text_color(cx.theme().muted_foreground)
                        .child(
                            Button::new("copy-message")
                                .ghost()
                                .small()
                                .icon(IconName::Copy)
                                .label("复制")
                                .tooltip("复制完整消息（Markdown）")
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copied.clone(),
                                    ));
                                }),
                        ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn narrow_message_text_uses_content_width_and_excludes_bubble_padding() {
        // 760pt window - 232pt sidebar - 48pt conversation gutters.
        assert_eq!(
            message_widths(px(480.), false),
            (px(480.), px(480.), px(480.))
        );
        assert_eq!(
            message_widths(px(480.), true),
            (px(480.), px(480.), px(448.))
        );
        assert_eq!(
            message_widths(px(1000.), false),
            (px(720.), px(720.), px(720.))
        );
        assert_eq!(
            message_widths(px(1000.), true),
            (px(720.), px(560.), px(528.))
        );
    }

    #[::core::prelude::v1::test]
    fn sessions_do_not_share_markdown_selection_or_parse_state() {
        assert_ne!(identity(0, 0), identity(1, 0));
        assert_ne!(identity(1, 0), identity(1, 1));
        assert_eq!(identity(2, 3), identity(2, 3));
    }

    #[::core::prelude::v1::test]
    fn tables_scroll_and_code_actions_do_not_cover_first_line() {
        let style = rich_style();
        assert_eq!(style.table.overflow.x, Some(Overflow::Scroll));
        assert_eq!(style.code_block.padding.top, Some(px(48.).into()));
        let heading = style.heading_font_size.unwrap();
        assert_eq!(heading(1, px(14.)), px(24.));
        assert_eq!(heading(3, px(14.)), px(17.));
    }
}
