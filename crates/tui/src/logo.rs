//! 欢迎页品牌标识：11 列 × 4 行，不依赖终端图片协议。
//!
//! 直接从原版建筑折面 M 矢量标（`modu app/assets/brand/logo.svg`）的 5 块建筑多边形
//! 采样至 11×8 子像素网格，采用半块字符 `▀`/`▄` 每格独立前景 + 背景 TrueColor 渲染，
//! 保留亮屋顶、右尖塔、中缝负空间与深色基座的立体光影，并随 5 套内置主题自动适配。

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::theme::Theme;

/// 标识占的**字符格**宽度。
pub(crate) const WIDTH: u16 = 11;
/// 4 行：和欢迎页 4 行精排文字块等高（见 `ui::welcome_head`），上下对齐。
pub(crate) const HEIGHT: u16 = 4;

const SUB_COLS: usize = WIDTH as usize;
const SUB_ROWS: usize = HEIGHT as usize * 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Face {
    Left,
    Roof,
    Right,
    Base,
    Pillar,
}

/// Exact architectural polygon vertices from `modu app/assets/brand/logo.svg`
/// (bounding box `x ∈ [32, 1341]`, `y ∈ [54, 1063]`).
const FACES: &[(Face, &[(f64, f64)])] = &[
    (
        Face::Left,
        &[
            (144.0, 326.0),
            (375.0, 469.0),
            (323.0, 607.0),
            (323.0, 980.0),
            (144.0, 1016.0),
        ],
    ),
    (
        Face::Roof,
        &[
            (250.0, 556.0),
            (982.0, 54.0),
            (982.0, 468.0),
            (548.0, 752.0),
        ],
    ),
    (
        Face::Right,
        &[
            (1005.0, 54.0),
            (1341.0, 281.0),
            (1341.0, 1062.0),
            (1223.0, 1062.0),
            (1223.0, 652.0),
            (1147.0, 600.0),
            (1147.0, 357.0),
            (1005.0, 452.0),
        ],
    ),
    (
        Face::Base,
        &[
            (32.0, 1063.0),
            (771.0, 918.0),
            (771.0, 637.0),
            (1006.0, 484.0),
            (1006.0, 1063.0),
        ],
    ),
    (
        Face::Pillar,
        &[
            (1038.0, 556.0),
            (1200.0, 666.0),
            (1200.0, 1062.0),
            (1038.0, 1062.0),
        ],
    ),
];

fn point_in_poly(x: f64, y: f64, pts: &[(f64, f64)]) -> bool {
    let mut inside = false;
    let mut j = pts.len() - 1;
    for i in 0..pts.len() {
        let (xi, yi) = pts[i];
        let (xj, yj) = pts[j];
        let crosses = (yi > y) != (yj > y);
        if crosses && x < (xj - xi) * (y - yi) / (yj - yi + 1e-9) + xi {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Sample normalized coordinates `(u, v) ∈ [0, 1]²` against the 5 SVG facets.
fn sample_face(u: f64, v: f64) -> Option<Face> {
    let x = 32.0 + u * (1341.0 - 32.0);
    let y = 54.0 + v * (1063.0 - 54.0);
    for &(face, pts) in FACES {
        if point_in_poly(x, y, pts) {
            return Some(face);
        }
    }
    None
}

fn is_light_theme(th: Theme) -> bool {
    match th.text {
        Color::Rgb(r, g, b) => (u16::from(r) + u16::from(g) + u16::from(b)) < 380,
        _ => false,
    }
}

fn mix_rgb(a: Color, b: Color, t: f64) -> Color {
    let t = t.clamp(0.0, 1.0);
    match (a, b) {
        (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => {
            let lerp = |x: u8, y: u8| -> u8 {
                (f64::from(x) + (f64::from(y) - f64::from(x)) * t)
                    .round()
                    .clamp(0.0, 255.0) as u8
            };
            Color::Rgb(lerp(r1, r2), lerp(g1, g2), lerp(b1, b2))
        }
        _ => {
            if t < 0.5 {
                a
            } else {
                b
            }
        }
    }
}

/// Per-facet architectural dual-plane lighting adapted to the active theme.
fn facet_color(face: Face, u: f64, v: f64, th: Theme) -> Color {
    let light = is_light_theme(th);
    let (lit, mid, deep, shadow) = if light {
        (
            mix_rgb(th.accent, Color::Rgb(30, 27, 75), 0.15),
            th.accent,
            mix_rgb(th.accent_dim, Color::Rgb(255, 255, 255), 0.35),
            mix_rgb(th.border, th.accent_dim, 0.40),
        )
    } else {
        let dark_anchor = Color::Rgb(18, 19, 24);
        (
            mix_rgb(th.accent, Color::Rgb(255, 255, 255), 0.45),
            th.accent,
            mix_rgb(th.accent_dim, dark_anchor, 0.32),
            mix_rgb(th.accent_dim, dark_anchor, 0.52),
        )
    };
    match face {
        Face::Roof => mix_rgb(mid, lit, (u * 1.15).min(1.0)),
        Face::Right => mix_rgb(lit, mid, v * 0.85),
        Face::Left => mix_rgb(mid, deep, v * 0.75),
        Face::Pillar => mix_rgb(deep, mid, v * 0.65),
        Face::Base => mix_rgb(shadow, deep, u * 0.80),
    }
}

fn pixel(x: usize, y: usize, th: Theme) -> Option<Color> {
    let u = (x as f64 + 0.5) / SUB_COLS as f64;
    let v = (y as f64 + 0.5) / SUB_ROWS as f64;
    sample_face(u, v).map(|face| facet_color(face, u, v, th))
}

pub(crate) fn lines(th: Theme) -> Vec<Line<'static>> {
    (0..HEIGHT as usize)
        .map(|y| {
            Line::from(
                (0..WIDTH as usize)
                    .map(|x| {
                        let top = pixel(x, y * 2, th);
                        let bot = pixel(x, y * 2 + 1, th);
                        match (top, bot) {
                            (Some(t), Some(b)) => Span::styled("▀", Style::default().fg(t).bg(b)),
                            (Some(t), None) => Span::styled("▀", Style::default().fg(t).bg(th.bg)),
                            (None, Some(b)) => Span::styled("▄", Style::default().fg(b).bg(th.bg)),
                            // 空格子不设前景，免得终端默认字色给负空间上墨。
                            (None, None) => Span::styled(" ", Style::default().fg(th.bg).bg(th.bg)),
                        }
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::*;

    #[test]
    fn half_block_cells_match_vertical_subpixels_and_preserve_negative_space() {
        let th = Theme::NIGHT;
        let rows = lines(th);
        assert_eq!(rows.len(), HEIGHT as usize);
        let mut dual = 0usize;
        let mut single = 0usize;
        let mut empty = 0usize;
        for (y, line) in rows.iter().enumerate() {
            assert_eq!(line.spans.len(), WIDTH as usize);
            for (x, span) in line.spans.iter().enumerate() {
                let top = pixel(x, y * 2, th);
                let bot = pixel(x, y * 2 + 1, th);
                match (top, bot) {
                    (Some(_), Some(_)) => {
                        assert_eq!(span.content, "▀");
                        assert!(matches!(span.style.fg, Some(Color::Rgb(..))));
                        assert!(matches!(span.style.bg, Some(Color::Rgb(..))));
                        dual += 1;
                    }
                    (Some(_), None) => {
                        assert_eq!(span.content, "▀");
                        assert!(matches!(span.style.fg, Some(Color::Rgb(..))));
                        assert_eq!(span.style.bg, Some(th.bg));
                        single += 1;
                    }
                    (None, Some(_)) => {
                        assert_eq!(span.content, "▄");
                        assert!(matches!(span.style.fg, Some(Color::Rgb(..))));
                        assert_eq!(span.style.bg, Some(th.bg));
                        single += 1;
                    }
                    (None, None) => {
                        assert_eq!(span.content, " ");
                        assert_eq!(span.style.bg, Some(th.bg));
                        empty += 1;
                    }
                }
            }
        }
        assert!(
            dual > 10,
            "expected solid dual-color half-block cells: {dual}"
        );
        assert!(
            single > 4,
            "expected angled edge half-block cells: {single}"
        );
        assert!(
            empty > 4,
            "expected crisp architectural negative space: {empty}"
        );
    }

    #[test]
    fn all_five_themes_render_distinct_multi_facet_gradients() {
        for (name, _, th) in Theme::ALL {
            let mut palette = std::collections::HashSet::new();
            for line in lines(*th) {
                for span in line.spans {
                    if span.content != " " {
                        if let Some(Color::Rgb(r, g, b)) = span.style.fg {
                            palette.insert((r, g, b));
                        }
                        if let Some(Color::Rgb(r, g, b)) = span.style.bg {
                            palette.insert((r, g, b));
                        }
                    }
                }
            }
            assert!(
                palette.len() > 12,
                "theme {name} should render rich multi-facet lighting, got {} shades",
                palette.len()
            );
        }
    }
}
