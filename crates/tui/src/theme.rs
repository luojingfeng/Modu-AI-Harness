//! GrokNight — the Grok Build default theme.
//!
//! Neutral dark base, magenta accent. Survives 256-color quantization.
//!
//! # The base background is the terminal's, not ours
//!
//! [`Theme::bg`] is `Reset`: the TUI paints no background of its own, so the
//! terminal's profile shows through. It used to be a hardcoded near-black
//! (`Rgb(18, 18, 22)`), which looks right only in a terminal that happens to be
//! that colour — everywhere else the app sits in a slab of somebody else's
//! black, visibly not part of the window it runs in.
//!
//! The chrome follows the same rule: [`Theme::surface`] — the status line, the
//! input box, the pickers, the dialogs — is `Reset` too, so the bars are text on
//! the terminal's own background rather than a dark band across the bottom of a
//! window that is not that colour. Speaker identity now lives in the title and
//! body colours; the message surfaces themselves also stay on `Reset`.
//!
//! # Process output carries no fill either
//!
//! Tool calls, their output and subagent strips used to sit on bands of their
//! own (a slate grey, a purple). They are the *process*, not something anyone
//! reads line by line: filling them made the screen a stack of coloured
//! rectangles in which the one block the user actually reads — the reply — had
//! to compete. They now sit on the terminal's own background with a muted
//! palette. Speaker blocks use the same neutral frame as the supporting panels.
//!
use ratatui::style::{Color, Modifier, Style};

/// Blend `a` toward `b` by `t` — `0.0` is all `a`, `1.0` all `b`.
///
/// Only `Rgb` is blended. Anything else (a terminal-indexed colour, `Reset`) is
/// returned unchanged: the terminal decides what those actually look like, so a
/// blended value here would be invented, and an invented colour is an unreadable
/// one.
pub(crate) fn mix(a: Color, b: Color, t: f32) -> Color {
    match (a, b) {
        (Color::Rgb(ar, ag, ab), Color::Rgb(br, bg, bb)) => {
            let f = |x: u8, y: u8| {
                (x as f32 + (y as f32 - x as f32) * t)
                    .round()
                    .clamp(0.0, 255.0) as u8
            };
            Color::Rgb(f(ar, br), f(ag, bg), f(ab, bb))
        }
        _ => a,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub bg: Color,
    pub surface: Color,
    pub border: Color,
    pub border_focus: Color,
    pub text: Color,
    pub muted: Color,
    pub accent: Color,
    pub accent_dim: Color,
    /// Secondary purple for palette consumers; transcript body copy uses `text`.
    pub user: Color,
    /// Kept as a terminal-owned background so a palette consumer cannot
    /// restore a speaker band accidentally.
    pub user_bg: Color,
    /// Secondary green for palette consumers; transcript body copy uses `text`.
    pub assistant: Color,
    /// The reply block's title, list bullets and headings.
    ///
    /// Its own field rather than reusing `accent`: the app's accent is the
    /// purple identity (borders, composer, footer), while this is *who is
    /// speaking*. A reply drawn green with purple headings is two widgets
    /// spliced together, so the markdown palette has to follow this and not
    /// the app accent.
    pub assistant_bar: Color,
    /// Kept as a terminal-owned background so a palette consumer cannot
    /// restore a speaker band accidentally.
    pub assistant_bg: Color,
    pub ok: Color,
    pub err: Color,
    pub warn: Color,
    /// Activity-state colours: blue for external search and violet for plan work.
    pub info: Color,
    pub plan: Color,
    /// Grey band behind a submitted prompt.
    pub user_band: Color,
    /// Diff rows: background of added / removed lines, inline-change emphasis
    /// background, and the colour of their line number and sign.
    pub diff_add_bg: Color,
    pub diff_del_bg: Color,
    pub diff_add_emph: Color,
    pub diff_del_emph: Color,
    pub diff_add: Color,
    pub diff_del: Color,
    /// Light syntax colours for diff bodies.
    pub syn_keyword: Color,
    pub syn_function: Color,
    pub syn_string: Color,
    pub syn_number: Color,
}

impl Theme {
    /// GrokNight.
    pub const NIGHT: Self = Self {
        bg: Color::Reset,
        surface: Color::Reset,
        // 输入框上下沿、TODO/子代理面板和对话框共用这条线。旧值（58,58,68）
        // 在深色终端上几乎看不见，用户要求"看行"——提亮到低于 muted 的中间档。
        border: Color::Rgb(110, 110, 122),
        border_focus: Color::Rgb(232, 121, 249),
        text: Color::Rgb(228, 228, 231),
        // 比旧值（113,113,122）亮一档：完成提示、目录、脚注都用它，
        // 深色终端上旧值糊成一片，读不清就等于没写。
        muted: Color::Rgb(158, 158, 168),
        accent: Color::Rgb(232, 121, 249),
        accent_dim: Color::Rgb(168, 85, 247),
        user: Color::Rgb(216, 180, 254),
        user_bg: Color::Reset,
        // Keep the secondary reply green available to palette consumers. The
        // transcript body uses the shared white `text`; saturation lives in the
        // title and Markdown accents instead.
        assistant: Color::Rgb(209, 250, 229),
        assistant_bar: Color::Rgb(52, 211, 153),
        assistant_bg: Color::Reset,
        ok: Color::Rgb(74, 222, 128),
        err: Color::Rgb(248, 113, 113),
        warn: Color::Rgb(251, 191, 36),
        info: Color::Rgb(96, 165, 250),
        plan: Color::Rgb(168, 85, 247),
        user_band: Color::Rgb(55, 58, 66),
        diff_add_bg: Color::Rgb(18, 42, 28),
        diff_del_bg: Color::Rgb(54, 22, 26),
        diff_add_emph: Color::Rgb(34, 82, 50),
        diff_del_emph: Color::Rgb(96, 36, 44),
        diff_add: Color::Rgb(80, 200, 120),
        diff_del: Color::Rgb(240, 100, 110),
        syn_keyword: Color::Rgb(97, 175, 239),
        syn_function: Color::Rgb(152, 195, 121),
        syn_string: Color::Rgb(229, 192, 123),
        syn_number: Color::Rgb(209, 154, 102),
    };

    /// Tokyo Night — cool indigo/cyan accents for dark terminals.
    pub const TOKYO_NIGHT: Self = Self {
        bg: Color::Reset,
        surface: Color::Reset,
        border: Color::Rgb(96, 106, 140),
        border_focus: Color::Rgb(122, 162, 247),
        text: Color::Rgb(192, 202, 245),
        muted: Color::Rgb(132, 144, 184),
        accent: Color::Rgb(122, 162, 247),
        accent_dim: Color::Rgb(125, 207, 255),
        user: Color::Rgb(187, 154, 247),
        user_bg: Color::Reset,
        assistant: Color::Rgb(158, 206, 106),
        assistant_bar: Color::Rgb(115, 218, 202),
        assistant_bg: Color::Reset,
        ok: Color::Rgb(158, 206, 106),
        err: Color::Rgb(247, 118, 142),
        warn: Color::Rgb(224, 175, 104),
        info: Color::Rgb(125, 207, 255),
        plan: Color::Rgb(187, 154, 247),
        user_band: Color::Rgb(41, 46, 66),
        diff_add_bg: Color::Rgb(22, 46, 36),
        diff_del_bg: Color::Rgb(56, 24, 34),
        diff_add_emph: Color::Rgb(38, 86, 64),
        diff_del_emph: Color::Rgb(98, 40, 56),
        diff_add: Color::Rgb(158, 206, 106),
        diff_del: Color::Rgb(247, 118, 142),
        syn_keyword: Color::Rgb(187, 154, 247),
        syn_function: Color::Rgb(122, 162, 247),
        syn_string: Color::Rgb(158, 206, 106),
        syn_number: Color::Rgb(255, 158, 100),
    };

    /// Catppuccin Mocha — warm pastel contrast for dark terminals.
    pub const CATPPUCCIN: Self = Self {
        bg: Color::Reset,
        surface: Color::Reset,
        border: Color::Rgb(108, 112, 134),
        border_focus: Color::Rgb(203, 166, 247),
        text: Color::Rgb(205, 214, 244),
        muted: Color::Rgb(147, 153, 178),
        accent: Color::Rgb(203, 166, 247),
        accent_dim: Color::Rgb(180, 190, 254),
        user: Color::Rgb(245, 194, 231),
        user_bg: Color::Reset,
        assistant: Color::Rgb(166, 227, 161),
        assistant_bar: Color::Rgb(148, 226, 213),
        assistant_bg: Color::Reset,
        ok: Color::Rgb(166, 227, 161),
        err: Color::Rgb(243, 139, 168),
        warn: Color::Rgb(249, 226, 175),
        info: Color::Rgb(137, 180, 250),
        plan: Color::Rgb(203, 166, 247),
        user_band: Color::Rgb(49, 50, 68),
        diff_add_bg: Color::Rgb(24, 46, 36),
        diff_del_bg: Color::Rgb(58, 26, 38),
        diff_add_emph: Color::Rgb(44, 86, 62),
        diff_del_emph: Color::Rgb(102, 44, 64),
        diff_add: Color::Rgb(166, 227, 161),
        diff_del: Color::Rgb(243, 139, 168),
        syn_keyword: Color::Rgb(203, 166, 247),
        syn_function: Color::Rgb(137, 180, 250),
        syn_string: Color::Rgb(166, 227, 161),
        syn_number: Color::Rgb(250, 179, 135),
    };

    /// Nord — frosty slate & glacier cyan palette.
    pub const NORD: Self = Self {
        bg: Color::Reset,
        surface: Color::Reset,
        border: Color::Rgb(97, 110, 136),
        border_focus: Color::Rgb(136, 192, 208),
        text: Color::Rgb(229, 233, 240),
        muted: Color::Rgb(148, 160, 184),
        accent: Color::Rgb(136, 192, 208),
        accent_dim: Color::Rgb(129, 161, 193),
        user: Color::Rgb(180, 142, 173),
        user_bg: Color::Reset,
        assistant: Color::Rgb(163, 190, 140),
        assistant_bar: Color::Rgb(143, 188, 187),
        assistant_bg: Color::Reset,
        ok: Color::Rgb(163, 190, 140),
        err: Color::Rgb(191, 97, 106),
        warn: Color::Rgb(235, 203, 139),
        info: Color::Rgb(129, 161, 193),
        plan: Color::Rgb(180, 142, 173),
        user_band: Color::Rgb(59, 66, 82),
        diff_add_bg: Color::Rgb(28, 46, 38),
        diff_del_bg: Color::Rgb(58, 28, 34),
        diff_add_emph: Color::Rgb(48, 82, 62),
        diff_del_emph: Color::Rgb(98, 44, 52),
        diff_add: Color::Rgb(163, 190, 140),
        diff_del: Color::Rgb(191, 97, 106),
        syn_keyword: Color::Rgb(129, 161, 193),
        syn_function: Color::Rgb(136, 192, 208),
        syn_string: Color::Rgb(163, 190, 140),
        syn_number: Color::Rgb(180, 142, 173),
    };

    /// Daylight — high-contrast ink palette tuned for light terminal backgrounds.
    pub const DAYLIGHT: Self = Self {
        bg: Color::Reset,
        surface: Color::Reset,
        border: Color::Rgb(156, 163, 175),
        border_focus: Color::Rgb(147, 51, 234),
        text: Color::Rgb(24, 24, 27),
        muted: Color::Rgb(100, 116, 139),
        accent: Color::Rgb(147, 51, 234),
        accent_dim: Color::Rgb(126, 34, 206),
        user: Color::Rgb(109, 40, 217),
        user_bg: Color::Reset,
        assistant: Color::Rgb(5, 150, 105),
        assistant_bar: Color::Rgb(16, 185, 129),
        assistant_bg: Color::Reset,
        ok: Color::Rgb(22, 163, 74),
        err: Color::Rgb(220, 38, 38),
        warn: Color::Rgb(217, 119, 6),
        info: Color::Rgb(37, 99, 235),
        plan: Color::Rgb(124, 58, 237),
        user_band: Color::Rgb(229, 231, 235),
        diff_add_bg: Color::Rgb(220, 252, 231),
        diff_del_bg: Color::Rgb(254, 226, 226),
        diff_add_emph: Color::Rgb(167, 243, 208),
        diff_del_emph: Color::Rgb(252, 165, 165),
        diff_add: Color::Rgb(21, 128, 61),
        diff_del: Color::Rgb(185, 28, 28),
        syn_keyword: Color::Rgb(124, 58, 237),
        syn_function: Color::Rgb(37, 99, 235),
        syn_string: Color::Rgb(21, 128, 61),
        syn_number: Color::Rgb(194, 65, 12),
    };

    /// Available built-in themes: `(id, description, theme)`.
    pub const ALL: &'static [(&'static str, &'static str, Self)] = &[
        (
            "night",
            "GrokNight · neutral dark & magenta (default)",
            Self::NIGHT,
        ),
        (
            "tokyo-night",
            "Tokyo Night · cool indigo & cyan",
            Self::TOKYO_NIGHT,
        ),
        (
            "catppuccin",
            "Catppuccin Mocha · warm pastel contrast",
            Self::CATPPUCCIN,
        ),
        ("nord", "Nord · frosty slate & glacier blue", Self::NORD),
        (
            "daylight",
            "Daylight · crisp ink for light terminals",
            Self::DAYLIGHT,
        ),
    ];

    pub fn by_name(name: &str) -> Self {
        let canon = Self::canonical_name(name).unwrap_or("night");
        Self::ALL
            .iter()
            .find(|(id, _, _)| *id == canon)
            .map(|(_, _, th)| *th)
            .unwrap_or(Self::NIGHT)
    }

    pub fn canonical_name(name: &str) -> Option<&'static str> {
        let key = name.trim().to_ascii_lowercase();
        let mapped = match key.as_str() {
            "dark" | "default" | "groknight" => "night",
            "tokyo" | "tokyonight" => "tokyo-night",
            "catppuccin-mocha" | "mocha" => "catppuccin",
            "light" | "day" => "daylight",
            other => other,
        };
        Self::ALL
            .iter()
            .find(|(id, _, _)| *id == mapped)
            .map(|(id, _, _)| *id)
    }

    /// 运行圆点以 2.4 秒为周期平滑呼吸；低亮度仍可见，不改变字形或布局。
    pub(crate) fn breathing_green(self, elapsed: std::time::Duration) -> Color {
        let phase = (elapsed.as_secs_f64() % 2.4) / 2.4;
        let brightness = (0.5 + 0.5 * (phase * std::f64::consts::TAU).cos()) as f32;
        mix(mix(Color::Rgb(0, 0, 0), self.ok, 0.45), self.ok, brightness)
    }

    pub fn text(self) -> Style {
        Style::default().fg(self.text).bg(self.bg)
    }

    pub fn muted(self) -> Style {
        Style::default().fg(self.muted).bg(self.bg)
    }

    pub fn accent(self) -> Style {
        Style::default().fg(self.accent).bg(self.bg)
    }

    pub fn accent_bold(self) -> Style {
        Style::default()
            .fg(self.accent)
            .bg(self.bg)
            .add_modifier(Modifier::BOLD)
    }

    pub fn err(self) -> Style {
        Style::default().fg(self.err).bg(self.bg)
    }

    pub fn ok(self) -> Style {
        Style::default().fg(self.ok).bg(self.bg)
    }

    pub fn bar(self) -> Style {
        Style::default().fg(self.muted).bg(self.surface)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_base_background_is_the_terminals_own() {
        // 不许再把窗口底色写死：写死的近黑只在"恰好也是这个黑"的终端里好看，
        // 其它终端里 App 就坐在别人家的一块黑板子上。
        assert_eq!(Theme::NIGHT.bg, Color::Reset);
        assert_eq!(Theme::NIGHT.text().bg, Some(Color::Reset));
        assert_eq!(Theme::NIGHT.muted().bg, Some(Color::Reset));
    }

    #[test]
    fn muted_text_is_readable_on_a_dark_terminal() {
        // 完成提示、目录、附件脚注都用 muted；旧的 113 灰在深色终端上糊成一片。
        // 它必须明显亮于旧值，又仍低于正文，保持"次要信息"的层级。
        let Color::Rgb(r, g, b) = Theme::NIGHT.muted else {
            panic!("muted is an RGB colour");
        };
        assert!(r >= 140 && g >= 140 && b >= 140, "too dim: {:?}", (r, g, b));
        let Color::Rgb(tr, tg, tb) = Theme::NIGHT.text else {
            panic!("text is an RGB colour");
        };
        assert!((r, g, b) < (tr, tg, tb), "muted must stay below body text");
    }

    #[test]
    fn the_input_rules_are_visible_but_quieter_than_secondary_text() {
        // 输入框的上下沿、面板框和对话框边共用 border。旧值 58 灰在深色
        // 终端上看不清；提亮后仍要低于 muted，避免边线抢正文。
        let Color::Rgb(r, g, b) = Theme::NIGHT.border else {
            panic!("border is an RGB colour");
        };
        assert!(
            r >= 100 && g >= 100 && b >= 100,
            "too faint: {:?}",
            (r, g, b)
        );
        let Color::Rgb(mr, mg, mb) = Theme::NIGHT.muted else {
            panic!("muted is an RGB colour");
        };
        assert!(
            (r, g, b) < (mr, mg, mb),
            "rules must stay quieter than secondary text"
        );
    }

    #[test]
    fn the_chrome_follows_the_terminal_too() {
        // 状态行、输入框、选择器都不再刷自己的底色——它们也是窗口的一部分。
        assert_eq!(Theme::NIGHT.surface, Color::Reset);
        assert_eq!(Theme::NIGHT.bar().bg, Some(Color::Reset));
    }

    #[test]
    fn speaker_surfaces_use_the_terminals_background() {
        // 说话人仍然靠标题和正文颜色区分，但消息块本身不再刷整块底色。
        assert_eq!(Theme::NIGHT.user_bg, Color::Reset);
        assert_eq!(Theme::NIGHT.assistant_bg, Color::Reset);
        assert_eq!(Theme::NIGHT.bg, Color::Reset);
    }
}
