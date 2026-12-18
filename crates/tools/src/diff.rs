//! Line diff of a file before and after `Edit` / `Write`, for **humans**.
//!
//! The model never sees this: it gets the tool's own receipt. The TUI draws it
//! the way a code review does — numbered lines, `+` / `-`, three lines of
//! context, `...` between hunks.
//!
//! No diff crate is pulled in. An `Edit` changes one span (or a handful with
//! `replace_all`), so trimming the common prefix and suffix leaves a small
//! middle; that middle gets an exact LCS when it is small enough, and a plain
//! "all removed, all added" otherwise. Both are correct diffs; only the second
//! is less minimal, and only for edits too large to read on a screen anyway.

use std::path::PathBuf;

use crate::builtin::{ToolContext, resolve};

/// Files bigger than this are not diffed: reading them twice per edit is not
/// free, and a human does not review a 2 MB file in a terminal.
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// LCS table cap (cells). 1M `u32` cells is 4 MB, transient.
const MAX_LCS_CELLS: usize = 1_000_000;

/// Max characters kept per displayed line.
const MAX_LINE_CHARS: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffTag {
    Context,
    Added,
    Removed,
    /// Unchanged lines skipped between two hunks.
    Gap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub tag: DiffTag,
    /// 1-based line number: the **old** file's for removed lines, the new
    /// file's for added and context lines, 0 for a gap.
    pub line: u32,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileDiff {
    pub added: usize,
    pub removed: usize,
    /// Whether the file did not exist before (a `Write` that created it).
    pub created: bool,
    pub lines: Vec<DiffLine>,
    /// Diff lines dropped by the `max_lines` cap.
    pub omitted: usize,
}

/// The file an `Edit` / `Write` call is about to change, resolved the way the
/// tool resolves it. `None` for every other tool or a malformed call.
pub fn edit_target(ctx: &ToolContext, name: &str, args: &str) -> Option<PathBuf> {
    if !matches!(name, "Edit" | "Write") {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(args).ok()?;
    let raw = parsed.get("path")?.as_str()?;
    Some(resolve(ctx, raw))
}

/// Contents of `path` if it is a small enough text file; `Some(None)` when it
/// does not exist yet; `None` when it should not be diffed at all.
pub fn read_for_diff(path: &std::path::Path) -> Option<Option<String>> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_FILE_BYTES => None,
        Ok(_) => std::fs::read(path)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Equal,
    Removed,
    Added,
}

/// Diff `before` → `after`, with `context` unchanged lines around each change
/// and at most `max_lines` lines returned.
pub fn file_diff(before: Option<&str>, after: &str, context: usize, max_lines: usize) -> FileDiff {
    let created = before.is_none();
    let old: Vec<&str> = before.unwrap_or("").lines().collect();
    let new: Vec<&str> = after.lines().collect();

    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old.len() - prefix
        && suffix < new.len() - prefix
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let a = &old[prefix..old.len() - suffix];
    let b = &new[prefix..new.len() - suffix];

    let mut ops: Vec<Op> = vec![Op::Equal; prefix];
    ops.extend(middle_ops(a, b));
    ops.extend(std::iter::repeat_n(Op::Equal, suffix));

    let added = ops.iter().filter(|op| **op == Op::Added).count();
    let removed = ops.iter().filter(|op| **op == Op::Removed).count();

    // Which ops to show: every change, plus `context` equal ops either side.
    let mut show = vec![false; ops.len()];
    for (k, op) in ops.iter().enumerate() {
        if *op != Op::Equal {
            let lo = k.saturating_sub(context);
            let hi = (k + context + 1).min(ops.len());
            show[lo..hi].iter_mut().for_each(|s| *s = true);
        }
    }

    let mut lines = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    let mut gap = false;
    for (k, op) in ops.iter().enumerate() {
        if show[k] {
            if gap && !lines.is_empty() {
                lines.push(DiffLine {
                    tag: DiffTag::Gap,
                    line: 0,
                    text: String::new(),
                });
            }
            gap = false;
            let (tag, line, text) = match op {
                Op::Equal => (DiffTag::Context, j + 1, new[j]),
                Op::Removed => (DiffTag::Removed, i + 1, old[i]),
                Op::Added => (DiffTag::Added, j + 1, new[j]),
            };
            lines.push(DiffLine {
                tag,
                line: u32::try_from(line).unwrap_or(u32::MAX),
                text: display_text(text),
            });
        } else {
            gap = true;
        }
        match op {
            Op::Equal => {
                i += 1;
                j += 1;
            }
            Op::Removed => i += 1,
            Op::Added => j += 1,
        }
    }
    let omitted = lines.len().saturating_sub(max_lines);
    lines.truncate(max_lines);
    FileDiff {
        added,
        removed,
        created,
        lines,
        omitted,
    }
}

/// Edit script for the changed middle.
fn middle_ops(a: &[&str], b: &[&str]) -> Vec<Op> {
    if a.is_empty() || b.is_empty() || a.len().saturating_mul(b.len()) > MAX_LCS_CELLS {
        let mut ops = vec![Op::Removed; a.len()];
        ops.extend(std::iter::repeat_n(Op::Added, b.len()));
        return ops;
    }
    // lcs[i][j] = LCS length of a[i..] and b[j..], row-major in one buffer.
    let w = b.len() + 1;
    let mut lcs = vec![0u32; (a.len() + 1) * w];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i * w + j] = if a[i] == b[j] {
                lcs[(i + 1) * w + j + 1] + 1
            } else {
                lcs[(i + 1) * w + j].max(lcs[i * w + j + 1])
            };
        }
    }
    let mut ops = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            ops.push(Op::Equal);
            i += 1;
            j += 1;
        } else if lcs[(i + 1) * w + j] >= lcs[i * w + j + 1] {
            // Removals before additions, the order a reviewer reads.
            ops.push(Op::Removed);
            i += 1;
        } else {
            ops.push(Op::Added);
            j += 1;
        }
    }
    ops.extend(std::iter::repeat_n(Op::Removed, a.len() - i));
    ops.extend(std::iter::repeat_n(Op::Added, b.len() - j));
    ops
}

/// Tabs to four spaces, controls dropped, clipped on a character boundary.
fn display_text(line: &str) -> String {
    let mut out = String::with_capacity(line.len().min(MAX_LINE_CHARS + 4));
    for (n, c) in line.chars().enumerate() {
        if n >= MAX_LINE_CHARS {
            out.push('…');
            break;
        }
        if c == '\t' {
            out.push_str("    ");
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(d: &FileDiff) -> Vec<(DiffTag, u32, &str)> {
        d.lines
            .iter()
            .map(|l| (l.tag, l.line, l.text.as_str()))
            .collect()
    }

    #[test]
    fn a_one_line_edit_shows_context_and_numbers() {
        let before = "a\nb\nc\nd\ne\nf\ng\n";
        let after = "a\nb\nc\nD\ne\nf\ng\n";
        let d = file_diff(Some(before), after, 2, 100);
        assert_eq!((d.added, d.removed, d.created), (1, 1, false));
        assert_eq!(
            tags(&d),
            vec![
                (DiffTag::Context, 2, "b"),
                (DiffTag::Context, 3, "c"),
                (DiffTag::Removed, 4, "d"),
                (DiffTag::Added, 4, "D"),
                (DiffTag::Context, 5, "e"),
                (DiffTag::Context, 6, "f"),
            ]
        );
    }

    #[test]
    fn far_apart_changes_get_a_gap_between_hunks() {
        let before: String = (1..=20).map(|n| format!("l{n}\n")).collect();
        let after = before.replace("l3\n", "x3\n").replace("l17\n", "x17\n");
        let d = file_diff(Some(&before), &after, 1, 100);
        let gaps = d.lines.iter().filter(|l| l.tag == DiffTag::Gap).count();
        assert_eq!(gaps, 1, "{:?}", tags(&d));
        assert_eq!((d.added, d.removed), (2, 2));
        // Added lines carry the new file's numbers.
        assert!(tags(&d).contains(&(DiffTag::Added, 17, "x17")));
    }

    #[test]
    fn insertion_numbers_shift_the_following_context() {
        let d = file_diff(Some("a\nb\n"), "a\nnew\nb\n", 3, 100);
        assert_eq!(
            tags(&d),
            vec![
                (DiffTag::Context, 1, "a"),
                (DiffTag::Added, 2, "new"),
                (DiffTag::Context, 3, "b"),
            ]
        );
    }

    #[test]
    fn a_new_file_is_all_additions_and_the_cap_counts_what_it_drops() {
        let body: String = (1..=50).map(|n| format!("{n}\n")).collect();
        let d = file_diff(None, &body, 3, 10);
        assert!(d.created);
        assert_eq!(d.added, 50);
        assert_eq!(d.lines.len(), 10);
        assert_eq!(d.omitted, 40);
        assert!(d.lines.iter().all(|l| l.tag == DiffTag::Added));
    }

    #[test]
    fn tabs_and_cjk_survive_display_cleanup() {
        let d = file_diff(Some("x\n"), "\t中文\n", 0, 10);
        assert_eq!(d.lines[1].text, "    中文");
    }
}
