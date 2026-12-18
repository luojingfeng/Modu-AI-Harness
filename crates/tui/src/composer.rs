//! Composer text layout: hard wrap by **display width**.
//!
//! # Why this exists
//!
//! The input box used to be one physical line that scrolled horizontally.
//! Typing past its width left the text where it was and pushed only the cursor
//! off the right edge, so the tail of a long prompt was invisible while it was
//! being typed. Terminals wrap; the composer now wraps the same way and grows
//! by one row per wrapped line (up to a cap, see [`crate::ui`]).
//!
//! # Hard wrap, not word wrap
//!
//! Break at the exact column even in the middle of a word. Word wrap leaves a
//! short line behind the moment a "word" is longer than the box — with paths,
//! URLs and base64 blobs (routine here) that is most of the time, and the
//! wrapped block then looks ragged and jumps around while typing. Hard wrap
//! also keeps the mapping "one display row = one screen row" trivial, which
//! is what cursor placement needs.
//!
//! Width means **terminal columns**, so CJK characters count as two: measuring
//! in chars would wrap a Chinese prompt at half the box and leave the right
//! half empty.

use unicode_width::UnicodeWidthChar;

/// Widest terminal column a character may occupy.
pub fn char_width(c: char) -> usize {
    // `None` means a control character (no printable width). Counting it as 0
    // keeps it from consuming a column; a stray `\t` then simply overprints
    // instead of shifting the whole layout.
    UnicodeWidthChar::width(c).unwrap_or(0)
}

/// Display width of a whole string.
pub fn width_of(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// Display width of an already-collected char slice.
///
/// Separate from [`width_of`] because [`view`] measures a slice of the chars it
/// has already collected: taking `&str` there would mean re-collecting a
/// `String` on every keystroke and every render just to measure it.
fn width_of_chars(cs: &[char]) -> usize {
    cs.iter().copied().map(char_width).sum()
}

/// One display line: the char index in the input where it starts, plus its text.
///
/// The char index (not byte index) is what the cursor uses — see
/// [`crate::pane::Pane::cursor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub start: usize,
    pub text: String,
}

/// Hard-wrap `input` into display lines no wider than `width`.
///
/// Always returns at least one segment: an empty input is one empty line, not
/// zero lines — the caller sizes the box from this and would otherwise render
/// a zero-height composer.
pub fn segments(input: &str, width: usize) -> Vec<Segment> {
    let width = width.max(1);
    let mut out = vec![Segment {
        start: 0,
        text: String::new(),
    }];
    let mut used = 0usize;
    for (idx, c) in input.chars().enumerate() {
        if c == '\n' {
            out.push(Segment {
                start: idx + 1,
                text: String::new(),
            });
            used = 0;
            continue;
        }
        let cw = char_width(c);
        // A full-width character that does not fit in the remaining column
        // moves to the next line instead of overflowing by one — that is what
        // the terminal does, so cursor arithmetic stays honest.
        if used + cw > width && used > 0 {
            out.push(Segment {
                start: idx,
                text: String::new(),
            });
            used = 0;
        }
        out.last_mut().expect("at least one segment").text.push(c);
        used += cw;
    }
    out
}

/// Where the cursor sits in the wrapped layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// Display lines, including a trailing virtual empty line when the cursor
    /// sits just past a full line (the terminal wraps the caret there).
    pub lines: Vec<String>,
    pub row: usize,
    pub col: usize,
}

/// Wrapped layout of `input`, with the cursor's row/column.
///
/// `cursor` is a char index (clamped to the input length), `width` is terminal
/// columns of the text area.
pub fn view(input: &str, cursor: usize, width: usize) -> View {
    let l = layout(input, cursor, width);
    View {
        lines: l.lines,
        row: l.row,
        col: l.col,
    }
}

/// The wrapped layout, plus where the caret sits in it.
///
/// [`view`] and [`move_vertical`] must agree on how many caret rows exist and
/// which one the caret is on. Deriving that twice is how the two drift apart,
/// and the symptom — a caret one row off — shows up only at the right edge,
/// which is the case nobody types by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Layout {
    /// Display lines, **including** the trailing virtual line when the caret
    /// sits past the last column of a full line.
    lines: Vec<String>,
    /// Char index each line starts at, parallel to `lines`. A virtual line
    /// starts at the end of the input.
    starts: Vec<usize>,
    /// How many rows the caret can be on: one per line, plus one when the last
    /// line ends exactly at the right edge, because the terminal wraps the
    /// caret to a new row there.
    rows: usize,
    row: usize,
    col: usize,
}

fn layout(input: &str, cursor: usize, width: usize) -> Layout {
    let width = width.max(1);
    let chars: Vec<char> = input.chars().collect();
    let cursor = cursor.min(chars.len());
    let mut segs = segments(input, width);

    // Rows the caret can reach is independent of where the caret is now: a last
    // line filled to the edge always leaves one more row after it.
    let rows = segs.len() + usize::from(segs.last().is_some_and(|s| width_of(&s.text) >= width));

    // The caret belongs to the **first** line it can sit on, and a line owns
    // its own end. That is what the terminal does: after typing 中 in a 3-wide
    // box the cursor sits at column 2 of row 0, not column 0 of row 1 — it only
    // wraps when the *next* character actually overflows. Taking the last
    // matching line instead would put the caret on the following row there.
    let mut row = 0usize;
    for (i, seg) in segs.iter().enumerate() {
        row = i;
        if cursor <= seg.start + seg.text.chars().count() {
            break;
        }
    }
    let mut col = width_of_chars(&chars[segs[row].start..cursor]);

    // Caret past the last column of a full line: the terminal has already
    // wrapped, so the caret belongs on the next row at **column 0**. Without
    // this, typing exactly one box-width of text parks the caret outside the
    // block and the box looks full but the caret is gone.
    //
    // The next row usually already exists (`abcde` wraps to `abcd` / `e`, and
    // the caret between them is on the second line). Only past the end of the
    // input does it have to be materialized as a virtual empty line.
    if col >= width {
        row += 1;
        col = 0;
        if segs.len() <= row {
            segs.push(Segment {
                start: cursor,
                text: String::new(),
            });
        }
    }

    Layout {
        starts: segs.iter().map(|s| s.start).collect(),
        lines: segs.into_iter().map(|s| s.text).collect(),
        rows,
        row,
        col,
    }
}

/// Cursor char index one display row away, keeping the column where possible.
///
/// `None` when there is no row in that direction — the caller then treats the
/// key press as "scroll the transcript", which is what Up/Down meant before
/// the composer could hold more than one row.
pub fn move_vertical(input: &str, cursor: usize, width: usize, up: bool) -> Option<usize> {
    let width = width.max(1);
    let here = layout(input, cursor, width);
    let target = if up {
        if here.row == 0 {
            return None;
        }
        here.row - 1
    } else {
        // Against the **reachable** row count, not the materialized lines: the
        // virtual row has no line of its own until the caret is already on it.
        if here.row + 1 >= here.rows {
            return None;
        }
        here.row + 1
    };

    // A target past the last materialized line is the virtual one. It holds no
    // characters, so its only caret slot is the end of the input.
    let end = input.chars().count();
    let start = here.starts.get(target).copied().unwrap_or(end);
    let text = here.lines.get(target).map(String::as_str).unwrap_or("");

    // Column-clamped: moving from a long line to a short one lands at the end
    // of the short one, not past it. `>` rather than `>=` so a wide char that
    // reaches exactly the target column still counts — the caret ends up
    // *after* it, never between its halves.
    let mut used = 0usize;
    let mut n = 0usize;
    for c in text.chars() {
        let cw = char_width(c);
        if used + cw > here.col {
            break;
        }
        used += cw;
        n += 1;
    }
    let mut landed = start + n;

    // Going **down**, the target row's first slot can be shared with the end of
    // the row above: at a line boundary both are the same char index, and
    // `view` draws it at the end of the earlier row. Landing there would leave
    // the caret on the row it came from, so Down would do nothing where the user
    // can see a row below — step one slot in instead.
    //
    // Only downward. Going up, landing on that shared slot is still a move up,
    // and it is the nearest reachable position: a row filled exactly to the edge
    // has no caret slot of its own at all, so the row above it is the answer.
    if !up && landed == start && start > 0 && view(input, start, width).row != target {
        if text.chars().next().is_some() {
            landed = start + 1;
        }
    }
    Some(landed)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Wrapping ──

    #[test]
    fn empty_input_is_one_empty_line() {
        // The composer sizes itself from this: zero lines would mean a
        // zero-height box on an empty draft
        assert_eq!(
            segments("", 10),
            vec![Segment {
                start: 0,
                text: String::new()
            }]
        );
        assert_eq!(view("", 0, 10).lines, vec![String::new()]);
    }

    #[test]
    fn input_shorter_than_the_box_stays_on_one_line() {
        let segs = segments("hello", 20);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].text, "hello");
    }

    #[test]
    fn a_long_unbroken_run_wraps_instead_of_overflowing() {
        // The reported bug: one long token (path, URL, hash) used to stay on
        // one line and run off the right edge
        let segs = segments("abcdefghij", 4);
        assert_eq!(
            segs.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(),
            vec!["abcd", "efgh", "ij"]
        );
    }

    #[test]
    fn segments_record_the_char_index_each_line_starts_at() {
        let segs = segments("abcdefghij", 4);
        assert_eq!(
            segs.iter().map(|s| s.start).collect::<Vec<_>>(),
            vec![0, 4, 8]
        );
    }

    #[test]
    fn wrapping_counts_display_width_not_characters() {
        // Six CJK characters are twelve columns: two lines of three in a
        // twelve-column box, not one line of six
        let segs = segments("中文输入很长", 6);
        assert_eq!(
            segs.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(),
            vec!["中文输", "入很长"]
        );
    }

    #[test]
    fn a_full_width_char_does_not_spill_over_the_right_edge() {
        // 4 columns, one ASCII plus two CJK: 1 + 2 + 2 = 5 exceeds the box, so
        // the second CJK char moves down rather than straddling the edge.
        // (At 5 columns the same input fits exactly and must **not** wrap —
        // see `an_exactly_full_line_does_not_add_a_spurious_row`.)
        let segs = segments("a中文", 4);
        assert_eq!(
            segs.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(),
            vec!["a中", "文"]
        );
    }

    #[test]
    fn an_exactly_full_line_does_not_add_a_spurious_row() {
        // Text (as opposed to the caret) must not grow the box by one row
        assert_eq!(segments("abcd", 4).len(), 1);
    }

    #[test]
    fn a_degenerate_zero_width_box_still_produces_lines() {
        // Width 0 can only come from a terminal narrower than the borders;
        // dividing by it or looping forever would be worse than a clipped box
        let segs = segments("abc", 0);
        assert_eq!(segs.len(), 3);
    }

    // ── Caret placement ──

    #[test]
    fn caret_tracks_the_wrapped_row() {
        let v = view("abcdefghij", 6, 4);
        assert_eq!(v.row, 1);
        assert_eq!(v.col, 2);
    }

    #[test]
    fn caret_at_the_end_of_a_full_line_wraps_to_a_virtual_row() {
        // Exactly one box width of text: the terminal has already wrapped, so
        // the caret is on row 1 col 0 and that row must exist to draw it on
        let v = view("abcd", 4, 4);
        assert_eq!((v.row, v.col), (1, 0));
        assert_eq!(v.lines, vec!["abcd".to_string(), String::new()]);
    }

    #[test]
    fn caret_at_the_end_of_a_partial_line_stays_put() {
        let v = view("abc", 3, 4);
        assert_eq!((v.row, v.col), (0, 3));
        assert_eq!(v.lines, vec!["abc".to_string()]);
    }

    #[test]
    fn caret_column_counts_cjk_as_two_columns() {
        let v = view("你好", 2, 10);
        assert_eq!(v.col, 4);
    }

    #[test]
    fn caret_out_of_range_is_clamped_not_a_panic() {
        // The render path runs every frame with `panic = "abort"`: an out-of-range
        // cursor must clamp, not slice out of bounds
        let v = view("ab", 99, 10);
        assert_eq!((v.row, v.col), (0, 2));
    }

    #[test]
    fn caret_on_an_empty_line_is_at_column_zero() {
        let v = view("abcd", 0, 4);
        assert_eq!((v.row, v.col), (0, 0));
    }

    // ── Vertical caret movement ──

    #[test]
    fn moving_up_keeps_the_column() {
        // "abcdefghij" in a 4-wide box; cursor at index 6 → row 1 col 2
        assert_eq!(move_vertical("abcdefghij", 6, 4, true), Some(2));
    }

    #[test]
    fn moving_down_keeps_the_column() {
        assert_eq!(move_vertical("abcdefghij", 2, 4, false), Some(6));
    }

    #[test]
    fn moving_up_from_the_first_row_is_reported_as_none() {
        // The caller needs to tell "handled" from "not handled": Up on the
        // first row still scrolls the transcript
        assert_eq!(move_vertical("abcdefghij", 1, 4, true), None);
    }

    #[test]
    fn moving_down_from_the_last_row_is_reported_as_none() {
        assert_eq!(move_vertical("abcdefghij", 9, 4, false), None);
    }

    #[test]
    fn moving_to_a_shorter_row_clamps_to_its_end() {
        // One row at a time: index 3 is the last char of row 0 ("abcd"), so
        // moving down lands on row 1 ("efgh") at the same column 3 → index 7
        assert_eq!(move_vertical("abcdefghij", 3, 4, false), Some(7));
        // Row 2 holds "ij" (2 columns): a column-3 caret coming from above
        // clamps to the end of it, index 10
        assert_eq!(move_vertical("abcdefghij", 7, 4, false), Some(10));
    }

    #[test]
    fn moving_down_to_the_virtual_row_lands_at_the_end() {
        assert_eq!(move_vertical("abcd", 0, 4, false), Some(4));
    }

    #[test]
    fn vertical_movement_does_not_land_inside_a_wide_char() {
        // Row 1 is a single 你 (2 columns wide). A caret at column 1 of row 0
        // cannot be placed at column 1 of row 1 — that is *inside* 你 — so it
        // clamps to before the char, column 0
        assert_eq!(move_vertical("abcd你", 1, 4, false), Some(4));
        // Column 3 does have a slot at or below it: past 你, at column 2
        assert_eq!(move_vertical("abcd你", 3, 4, false), Some(5));
    }

    #[test]
    fn vertical_movement_on_a_single_row_is_none_both_ways() {
        assert_eq!(move_vertical("abc", 1, 10, true), None);
        assert_eq!(move_vertical("abc", 1, 10, false), None);
    }

    // ── Invariants ──

    /// Inputs picked to hit every branch: empty, shorter than the box, exactly
    /// one box, past it, pure CJK, mixed ASCII/CJK, unbroken run, and a wide
    /// char that cannot fit the remaining column.
    const SAMPLES: &[&str] = &[
        "",
        "a",
        "ab",
        "abcd",
        "abcde",
        "中文",
        "a中b文c",
        "abcdefghij",
        "你好世界再见",
        "a中文b",
    ];

    #[test]
    fn every_line_fits_the_box_and_no_text_is_lost() {
        // The two invariants the rest of the composer rests on. Overflow and
        // the caret arithmetic drifts past the right edge; lost text and a
        // keystroke silently disappears. Neither shows up in one hand-picked
        // case, which is how both got in here.
        for input in SAMPLES {
            for width in 1..=8usize {
                let segs = segments(input, width);
                assert_eq!(
                    segs.iter().map(|s| s.text.as_str()).collect::<String>(),
                    *input,
                    "text lost: {input:?} at width {width}"
                );
                let mut at = 0usize;
                for seg in &segs {
                    // The one line that may overflow the box is a single
                    // character that is itself wider than the box — it cannot
                    // be split, so clipping it is the only option left. The
                    // wrap must never overflow *by accumulation*: a segment
                    // holding two or more characters always fits.
                    let w = width_of(&seg.text);
                    let indivisible = seg.text.chars().count() == 1 && w > width.max(1);
                    assert!(
                        w <= width.max(1) || indivisible,
                        "line wider than the box: {seg:?} at width {width}"
                    );
                    // Each line must start exactly where the previous ended, or
                    // the cursor's char index points at the wrong character.
                    assert_eq!(seg.start, at, "start drifted: {input:?} at width {width}");
                    at += seg.text.chars().count();
                }
            }
        }
    }

    #[test]
    fn the_caret_always_sits_on_a_real_position() {
        // Release builds are `panic = "abort"`: a row outside the lines or a
        // column past the edge is not a wrong pixel, it is a dead TUI.
        for input in SAMPLES {
            for width in 1..=8usize {
                for cursor in 0..=input.chars().count() {
                    let v = view(input, cursor, width);
                    assert!(
                        v.row < v.lines.len(),
                        "caret row off the block: {input:?} width {width} cursor {cursor}"
                    );
                    assert!(
                        v.col <= width.max(1),
                        "caret past the right edge: {input:?} width {width} cursor {cursor}"
                    );
                }
            }
        }
    }

    #[test]
    fn vertical_movement_steps_over_no_reachable_row() {
        // "One row down" cannot be literal. A row filled exactly to the edge has
        // **no caret slot of its own** — the terminal has already wrapped the
        // caret off it — so the nearest position below is the row after it. What
        // must hold is that no *reachable* row in between gets skipped, or the
        // caret jumps over a line the user can still put it in; and that the
        // caret really does move, or Up/Down silently do nothing.
        for input in SAMPLES {
            for width in 1..=8usize {
                let len = input.chars().count();
                // Row each cursor position actually renders on
                let rows: Vec<usize> = (0..=len).map(|c| view(input, c, width).row).collect();
                for cursor in 0..=len {
                    let row = rows[cursor];
                    if let Some(down) = move_vertical(input, cursor, width, false) {
                        let to = rows[down];
                        assert!(
                            to > row,
                            "down from {cursor} did not move: {input:?} width {width}"
                        );
                        assert!(
                            !rows.iter().any(|&r| r > row && r < to),
                            "down from {cursor} skipped a reachable row: {input:?} width {width}"
                        );
                    }
                    if let Some(up) = move_vertical(input, cursor, width, true) {
                        let to = rows[up];
                        assert!(
                            to < row,
                            "up from {cursor} did not move: {input:?} width {width}"
                        );
                        assert!(
                            !rows.iter().any(|&r| r < row && r > to),
                            "up from {cursor} skipped a reachable row: {input:?} width {width}"
                        );
                    }
                }
            }
        }
    }
}
