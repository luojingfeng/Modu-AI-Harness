//! Display helpers for **humans**.
//!
//! Kept separate from model-facing handling because the trade-offs run the other way:
//!
//! | | Model-facing | Human-facing |
//! |---|---|---|
//! | Who decides | [`TruncationPolicy`](modu_core::TruncationPolicy) | [`preview_output`] |
//! | What is kept | head **+ tail** (errors almost always sit at the end) | head only |
//! | Granularity | bytes | lines (thousands of lines will not fit on one screen) |
//!
//! Merging both into one function would make one side compromise for the other —
//! the model needs the error at the tail, while a person scanning the TUI stops
//! paying attention after about line 20.

use std::fmt::Write as _;

/// One-line summary of a tool call, so the user can see **what** the agent is
/// acting on.
///
/// Lives in the tools crate because "which argument carries intent" is private
/// knowledge of the tool — `command`/`path`/`prompt` are defined in
/// [`crate::builtin`]. The signature takes `(name, args)` rather than
/// `&ToolCall` so both the CLI `ToolCall` and the core `Block::ToolCall`
/// can use it without converting to a common type first.
///
/// Missing or malformed arguments: **do not guess**. The tool itself will
/// report the error to the model; inventing a "looks fine" summary here would
/// only mislead the human.
pub fn describe_call(name: &str, args: &str) -> String {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(args) else {
        return String::new();
    };
    if name == "UpdatePlan" {
        if let Some(actions) = parsed["actions"].as_array().filter(|a| !a.is_empty()) {
            let tools = actions
                .iter()
                .filter_map(|a| a["tool"].as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return clip(&format!("{} actions: {tools}", actions.len()), 72);
        }
        return String::new();
    }
    // MCP tools: the server owns the argument names, so nothing is picked out
    // as "the intent" — the arguments are shown as they are, compactly, because
    // this line is also what an approval prompt shows, and approving a call to
    // an outside program without seeing its arguments is signing blind.
    if name.starts_with("mcp__") {
        let Some(obj) = parsed.as_object() else {
            return String::new();
        };
        let parts: Vec<String> = obj
            .iter()
            .map(|(k, v)| {
                let v = match v {
                    serde_json::Value::String(s) => {
                        format!("{:?}", s.split_whitespace().collect::<Vec<_>>().join(" "))
                    }
                    other => other.to_string(),
                };
                format!("{k}: {v}")
            })
            .collect();
        return clip(&parts.join(", "), 72);
    }
    if name == "ReadMany" {
        return clip(
            &parsed
                .get("files")
                .and_then(|v| v.as_array())
                .map(|files| {
                    files
                        .iter()
                        .filter_map(|v| v.get("path").and_then(|p| p.as_str()))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default(),
            72,
        );
    }
    let Some(raw) = intent_arg(name, &parsed) else {
        return String::new();
    };

    // Commands often contain newlines and runs of spaces; flatten to one line
    // so the TUI row height is not blown up.
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    clip(&flat, 72)
}

/// Which argument carries the intent of this call.
///
/// The summary and the permission check share this mapping — two copies would
/// eventually diverge, and that divergence shows up as "the summary shows A,
/// the permission check looks at B": what the user sees is not what the
/// system is gating.
pub(crate) fn intent_arg<'a>(name: &str, args: &'a serde_json::Value) -> Option<&'a str> {
    let key = match name {
        "Bash" | "Verify" => "command",
        "CodeIntel" => "path",
        "ToolSearch" => "query",
        "Read" | "Write" | "Edit" => "path",
        "Search" | "Glob" => "pattern",
        // The two network tools: search intent is the query, fetch intent is the URL
        "WebSearch" => "query",
        "WebFetch" => "url",
        "Task" => "prompt",
        "Process" => "session_id",
        "TaskControl" => "action",
        "Skill" => "name",
        _ => return None,
    };
    args.get(key).and_then(|v| v.as_str())
}

/// Max display width of a single line, in characters.
///
/// A line can be hundreds of thousands of characters (minified JSON/JS);
/// without clipping, that one line blows up the TUI.
const MAX_LINE_CHARS: usize = 160;

/// Max lines of a tool result. More than this is just scrolling; people do not read it.
const DEFAULT_MAX_LINES: usize = 8;

/// Display preview of a tool result, already indented.
///
/// An empty string means there is nothing to show (callers skip rather than
/// emitting an empty indented block).
pub fn preview_output(content: &str) -> String {
    preview_output_lines(content, DEFAULT_MAX_LINES)
}

/// Same as [`preview_output`], with a caller-chosen line cap.
pub fn preview_output_lines(content: &str, max_lines: usize) -> String {
    let trimmed = content.trim_end();
    if trimmed.is_empty() {
        return String::new();
    }

    let total = trimmed.lines().count();
    let mut out = String::new();
    let mut shown = 0usize;

    for line in trimmed.lines() {
        if shown >= max_lines {
            break;
        }
        // Every line must go through sanitize — ANSI colour codes in command
        // output are normal; dumping them into ratatui renders as garbage
        let _ = writeln!(out, "  │ {}", clip(&sanitize(line), MAX_LINE_CHARS));
        shown += 1;
    }

    if total > shown {
        let _ = writeln!(out, "  │ … {total} lines total");
    }
    out
}

/// Strip terminal control sequences and handle carriage-return overwrites.
///
/// Both exist for the TUI: ratatui does not parse ANSI (it would show as
/// garbage), and `\r` is how progress bars work — a terminal only shows
/// whatever follows the last `\r`, while rendering the raw line would stack
/// every update on top of each other.
fn sanitize(line: &str) -> String {
    // Progress bar: keep only what follows the last CR, matching the terminal
    let line = match line.rfind('\r') {
        Some(i) => &line[i + 1..],
        None => line,
    };

    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            // Other controls (bell, backspace, …) have no meaning in a text UI; drop them
            if !c.is_control() || c == '\t' {
                out.push(c);
            }
            continue;
        }
        // ESC [ ... ends at a character in @-~ ; ESC ] ... BEL/ST is OSC
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                let mut prev = '\0';
                for c in chars.by_ref() {
                    if c == '\u{7}' || (prev == '\x1b' && c == '\\') {
                        break;
                    }
                    prev = c;
                }
            }
            // Other ESC sequences have a single introducer character
            _ => {}
        }
    }
    out
}

/// Truncate on a **character** boundary and add an ellipsis. Slicing by bytes
/// through CJK would produce U+FFFD.
fn clip(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let head: String = s.chars().take(max_chars).collect();
    format!("{head}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- call summary ----

    #[test]
    fn describes_each_builtin_by_its_intent_parameter() {
        assert_eq!(
            describe_call("Bash", r#"{"command":"cargo test"}"#),
            "cargo test"
        );
        assert_eq!(
            describe_call("Read", r#"{"path":"src/main.rs"}"#),
            "src/main.rs"
        );
        // Write carries both path and content; the summary must take path,
        // otherwise the entire file contents are dumped into one UI row
        assert_eq!(
            describe_call("Write", r#"{"path":"a.txt","content":"很长很长"}"#),
            "a.txt"
        );
        assert_eq!(describe_call("Task", r#"{"prompt":"查一下"}"#), "查一下");
        // The two network tools: search shows the query, fetch shows the URL —
        // getting this wrong dumps an entire page body into one UI row
        assert_eq!(
            describe_call("WebSearch", r#"{"query":"rust 缓存"}"#),
            "rust 缓存"
        );
        assert_eq!(
            describe_call("WebFetch", r#"{"url":"https://example.com/a"}"#),
            "https://example.com/a"
        );
    }

    #[test]
    fn command_newlines_are_flattened_to_one_line() {
        let d = describe_call("Bash", r#"{"command":"echo a\necho b"}"#);
        assert_eq!(d, "echo a echo b");
        assert!(!d.contains('\n'));
    }

    #[test]
    fn long_arguments_are_truncated_on_char_boundaries() {
        let args = serde_json::json!({ "prompt": "命".repeat(200) }).to_string();
        let d = describe_call("Task", &args);
        assert_eq!(d.chars().count(), 73); // 72 + ellipsis
        assert!(d.ends_with('…'));
        assert!(!d.contains('\u{FFFD}'));
    }

    #[test]
    fn missing_or_malformed_arguments_yield_no_preview() {
        assert_eq!(describe_call("Read", "{}"), "");
        assert_eq!(describe_call("Read", r#"{"path":123}"#), "");
        // MCP tools show their arguments as given, no guessing which one matters.
        assert_eq!(
            describe_call("mcp__foo__bar", r#"{"path":"x","n":2}"#),
            r#"n: 2, path: "x""#
        );
        assert_eq!(describe_call("mcp__foo__bar", "[1]"), "");
    }

    // ---- result preview ----

    #[test]
    fn short_output_is_shown_in_full_with_a_gutter() {
        let p = preview_output("first line\nsecond line");
        // Indentation makes tool output distinguishable from model prose at a glance
        assert_eq!(p, "  │ first line\n  │ second line\n");
    }

    #[test]
    fn empty_output_produces_no_block_at_all() {
        // Otherwise every empty tool result would leave a blank indented row
        assert_eq!(preview_output(""), "");
        assert_eq!(preview_output("   \n\n"), "");
    }

    #[test]
    fn long_output_is_capped_with_a_line_count() {
        let content = (1..=100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let p = preview_output_lines(&content, 3);
        assert!(p.contains("line 1"));
        assert!(p.contains("line 3"));
        assert!(!p.contains("line 4"));
        // The user must be told it was truncated, or they will think the command only printed 3 lines
        assert!(p.contains("100 lines total"));
    }

    #[test]
    fn one_enormous_line_cannot_blow_up_the_pane() {
        // Minified JS / compacted JSON is one line of hundreds of thousands of characters
        let p = preview_output(&"x".repeat(500_000));
        assert!(p.chars().count() < 300, "a single line must be clipped");
    }

    #[test]
    fn ansi_colour_codes_are_stripped() {
        // ratatui does not parse ANSI; rendering it raw is garbage
        let p = preview_output("\x1b[31merror\x1b[0m: file not found");
        assert_eq!(p, "  │ error: file not found\n");
    }

    #[test]
    fn carriage_returns_collapse_like_a_terminal() {
        // Progress bars overwrite the same line with \r; rendering raw would stack every update
        let p = preview_output("10%\r55%\r100% done");
        assert_eq!(p, "  │ 100% done\n");
    }

    #[test]
    fn other_control_characters_are_dropped() {
        let p = preview_output("a\x07b\x08c\td");
        assert_eq!(p, "  │ abc\td\n");
    }

    #[test]
    fn osc_sequences_are_stripped_too() {
        // OSC sequences such as terminal-title setters end at BEL; leaving them
        // in place would swallow the following text as well
        let p = preview_output("\x1b]0;title\x07body");
        assert_eq!(p, "  │ body\n");
    }
}
