//! Deterministic, zero-dependency JSON object repair for model-generated tool
//! arguments.
//!
//! Handles the common failure modes emitted by frontier and open-weight models
//! (DeepSeek, Qwen, GLM, truncated streams):
//! - Markdown code fences (`` ```json ... ``` ``) and leading/trailing prose
//! - Trailing commas before `}` or `]`
//! - Unescaped raw newlines / tabs inside string literals
//! - Unterminated strings and unclosed `{` / `[` containers
//!
//! Only returns `Some(repaired)` when the result is syntactically a JSON object
//! (`{ ... }`), guaranteeing callers like Anthropic `tool_use.input` never
//! receive non-object primitives (`[]`, `"x"`, `123`, `null`).

/// Attempt to repair a malformed JSON object string into valid JSON text.
///
/// Returns `None` if no JSON object start (`{`) can be found or the repaired
/// text still cannot form a structurally balanced JSON object.
pub fn repair_json_object(input: &str) -> Option<String> {
    let trimmed = strip_markdown_fence(input.trim());
    let start = trimmed.find('{')?;
    let slice = &trimmed[start..];

    // Pass 1: sanitize raw control characters inside strings and track
    // container / string state so we can close truncated payloads cleanly.
    let mut cleaned = String::with_capacity(slice.len() + 16);
    let mut stack: Vec<char> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    let chars = slice.chars().peekable();

    for ch in chars {
        if in_string {
            if escaped {
                // Preserve valid JSON escapes; drop stray backslash before
                // invalid escape chars by escaping the backslash itself.
                if matches!(ch, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' | 'u') {
                    cleaned.push('\\');
                    cleaned.push(ch);
                } else {
                    cleaned.push('\\');
                    cleaned.push('\\');
                    cleaned.push(ch);
                }
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => {
                    in_string = false;
                    cleaned.push('"');
                }
                '\n' => cleaned.push_str("\\n"),
                '\r' => cleaned.push_str("\\r"),
                '\t' => cleaned.push_str("\\t"),
                c if (c as u32) < 0x20 => {}
                c => cleaned.push(c),
            }
            continue;
        }

        match ch {
            '"' => {
                in_string = true;
                cleaned.push('"');
            }
            '{' => {
                stack.push('}');
                cleaned.push('{');
            }
            '[' => {
                stack.push(']');
                cleaned.push('[');
            }
            '}' | ']' => {
                if stack.last() == Some(&ch) {
                    stack.pop();
                    cleaned.push(ch);
                    if stack.is_empty() {
                        break;
                    }
                }
            }
            c => cleaned.push(c),
        }
    }

    if escaped {
        // Drop dangling trailing backslash at EOF inside a string.
    }
    if in_string {
        cleaned.push('"');
    }

    // Pass 2: remove trailing commas before `}` / `]` (outside strings) and
    // trim dangling trailing commas/colons before auto-closing open containers.
    let mut no_trailing = remove_trailing_commas(&cleaned);
    loop {
        let trimmed_end = no_trailing.trim_end();
        if let Some(stripped) = trimmed_end.strip_suffix(',') {
            no_trailing = stripped.to_string();
        } else if let Some(stripped) = trimmed_end.strip_suffix(':') {
            no_trailing = format!("{stripped}:null");
            break;
        } else {
            if trimmed_end.len() != no_trailing.len() {
                no_trailing = trimmed_end.to_string();
            }
            break;
        }
    }

    // Close any unclosed `{` / `[` containers in LIFO order.
    while let Some(closer) = stack.pop() {
        no_trailing.push(closer);
    }

    let final_str = remove_trailing_commas(&no_trailing);
    let final_trimmed = final_str.trim();
    if final_trimmed.starts_with('{') && final_trimmed.ends_with('}') {
        Some(final_trimmed.to_string())
    } else {
        None
    }
}

fn strip_markdown_fence(s: &str) -> &str {
    let Some(rest) = s.strip_prefix("```") else {
        return s;
    };
    let after_lang = match rest.find('\n') {
        Some(nl) => &rest[nl + 1..],
        None => rest,
    };
    after_lang
        .trim_end()
        .strip_suffix("```")
        .unwrap_or(after_lang)
        .trim()
}

fn remove_trailing_commas(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0;

    while i < bytes.len() {
        let ch = s[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += ch_len;
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += ch_len;
            continue;
        }
        if ch == ',' {
            // Look ahead past ASCII whitespace for `}` or `]`.
            let mut j = i + ch_len;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r') {
                j += 1;
            }
            if j < bytes.len() && matches!(bytes[j], b'}' | b']') {
                i += ch_len;
                continue;
            }
        }
        out.push(ch);
        i += ch_len;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_markdown_fenced_and_trailing_comma() {
        let raw = "```json\n{\"path\": \"src/lib.rs\", \"lines\": [1, 2,],}\n```";
        let repaired = repair_json_object(raw).unwrap();
        assert_eq!(repaired, r#"{"path": "src/lib.rs", "lines": [1, 2]}"#);
    }

    #[test]
    fn repairs_unclosed_string_and_container() {
        let raw = "{\"command\": \"echo hello";
        let repaired = repair_json_object(raw).unwrap();
        assert_eq!(repaired, r#"{"command": "echo hello"}"#);
    }

    #[test]
    fn escapes_raw_newlines_inside_strings() {
        let raw = "{\"content\": \"line1\nline2\"}";
        let repaired = repair_json_object(raw).unwrap();
        assert_eq!(repaired, r#"{"content": "line1\nline2"}"#);
    }

    #[test]
    fn rejects_non_object_inputs() {
        assert_eq!(repair_json_object("[1, 2, 3]"), None);
        assert_eq!(repair_json_object("\"hello\""), None);
        assert_eq!(repair_json_object("null"), None);
    }
}
