//! Server-Sent Events parsing.
//!
//! # Why this is its own module, and heavily tested
//!
//! Network segments **do not respect message boundaries**: one SSE event's
//! JSON may arrive in three pieces, or three events may share one TCP
//! packet. This is the most common streaming-client bug source, and the
//! symptoms are subtle (occasional dropped characters, JSON parse errors)
//! and extremely hard to reproduce.
//!
//! The parser must therefore be a stateful incremental one: feed arbitrarily
//! split bytes, emit the same complete events.

/// Incremental SSE parser.
///
/// Follows the [SSE spec](https://html.spec.whatwg.org/multipage/server-sent-events.html)
/// for the subset we need: accumulate `data:` lines, a blank line ends an
/// event. `event:` / `id:` / `retry:` fields are ignored — the provider puts
/// the type inside the data JSON and does not depend on the SSE event name.
#[derive(Debug, Default)]
pub struct SseParser {
    /// Residual bytes that have not yet formed a line.
    line_buf: String,
    /// Data lines accumulated for the current event.
    data_buf: String,
    /// Whether the previous line was `data:` (spec: insert a newline).
    seen_data: bool,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of bytes and return event data **completed** by this
    /// batch.
    ///
    /// Incomplete remainder stays in the internal buffer for the next call.
    pub fn push(&mut self, chunk: &str) -> Vec<String> {
        let mut out = Vec::new();
        self.line_buf.push_str(chunk);

        // Only complete lines; the last fragment may have been cut, leave it
        while let Some(nl) = self.line_buf.find('\n') {
            let mut line = self.line_buf[..nl].to_string();
            self.line_buf.drain(..=nl);

            // Tolerate CRLF
            if line.ends_with('\r') {
                line.pop();
            }
            self.handle_line(&line, &mut out);
        }
        out
    }

    /// Call when the stream ends: flush a possible last line (no trailing
    /// newline).
    pub fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.line_buf.is_empty() {
            let line = std::mem::take(&mut self.line_buf);
            self.handle_line(line.trim_end_matches('\r'), &mut out);
        }
        // The spec allows the last event to omit the trailing blank line
        self.flush_event(&mut out);
        out
    }

    fn handle_line(&mut self, line: &str, out: &mut Vec<String>) {
        if line.is_empty() {
            self.flush_event(out);
            return;
        }
        // Comment lines (leading colon) are keep-alives; drop them
        if line.starts_with(':') {
            return;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            // Spec: strip a single leading space after `data:`, keep extras
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            if self.seen_data {
                self.data_buf.push('\n');
            }
            self.data_buf.push_str(value);
            self.seen_data = true;
        }
        // event: / id: / retry: are ignored
    }

    fn flush_event(&mut self, out: &mut Vec<String>) {
        if self.seen_data {
            out.push(std::mem::take(&mut self.data_buf));
            self.seen_data = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_single_event() {
        let mut p = SseParser::new();
        let events = p.push("data: {\"a\":1}\n\n");
        assert_eq!(events, vec!["{\"a\":1}".to_string()]);
    }

    #[test]
    fn parses_multiple_events_in_one_chunk() {
        let mut p = SseParser::new();
        let events = p.push("data: one\n\ndata: two\n\ndata: three\n\n");
        assert_eq!(events, vec!["one", "two", "three"]);
    }

    #[test]
    fn reassembles_an_event_split_across_chunks() {
        // The critical case: JSON sliced into arbitrary network fragments
        let mut p = SseParser::new();
        assert!(p.push("data: {\"text\":\"你").is_empty());
        assert!(p.push("好").is_empty());
        assert!(p.push("世界\"}").is_empty());
        assert!(p.push("\n").is_empty());
        let events = p.push("\n");
        assert_eq!(events, vec!["{\"text\":\"你好世界\"}".to_string()]);
    }

    #[test]
    fn splits_at_every_possible_boundary() {
        // Exhaust every split point: the result must be identical
        let payload = "data: {\"delta\":\"abc\"}\n\ndata: {\"done\":true}\n\n";
        let expected = vec![
            "{\"delta\":\"abc\"}".to_string(),
            "{\"done\":true}".to_string(),
        ];

        for split in 0..=payload.len() {
            let mut p = SseParser::new();
            let mut got = p.push(&payload[..split]);
            got.extend(p.push(&payload[split..]));
            got.extend(p.finish());
            assert_eq!(
                got, expected,
                "inconsistent result when split at byte {split}"
            );
        }
    }

    #[test]
    fn handles_crlf_line_endings() {
        let mut p = SseParser::new();
        let events = p.push("data: hello\r\n\r\n");
        assert_eq!(events, vec!["hello".to_string()]);
    }

    #[test]
    fn ignores_comment_heartbeat_lines() {
        // Anthropic sends `: ping` keep-alives; they must not pollute the stream
        let mut p = SseParser::new();
        let events = p.push(": ping\n\ndata: real\n\n");
        assert_eq!(events, vec!["real".to_string()]);
    }

    #[test]
    fn ignores_event_and_id_fields() {
        let mut p = SseParser::new();
        let events = p.push("event: content_block_delta\nid: 42\ndata: payload\n\n");
        assert_eq!(events, vec!["payload".to_string()]);
    }

    #[test]
    fn joins_multiple_data_lines_with_newline() {
        // Spec: multiple data lines of the same event are joined with \n
        let mut p = SseParser::new();
        let events = p.push("data: line1\ndata: line2\n\n");
        assert_eq!(events, vec!["line1\nline2".to_string()]);
    }

    #[test]
    fn strips_exactly_one_leading_space() {
        let mut p = SseParser::new();
        let events = p.push("data:  two spaces\n\n");
        assert_eq!(events, vec![" two spaces".to_string()]);
    }

    #[test]
    fn preserves_data_without_leading_space() {
        let mut p = SseParser::new();
        let events = p.push("data:tight\n\n");
        assert_eq!(events, vec!["tight".to_string()]);
    }

    #[test]
    fn finish_flushes_a_trailing_event_without_blank_line() {
        // If the connection drops mid-event, accumulated data must not be lost
        let mut p = SseParser::new();
        assert!(p.push("data: dangling").is_empty());
        assert_eq!(p.finish(), vec!["dangling".to_string()]);
    }

    #[test]
    fn finish_on_empty_parser_yields_nothing() {
        let mut p = SseParser::new();
        assert!(p.finish().is_empty());
    }

    #[test]
    fn blank_lines_without_data_do_not_emit_empty_events() {
        let mut p = SseParser::new();
        assert!(p.push("\n\n\n").is_empty());
        assert!(p.push("event: only_type\n\n").is_empty());
    }

    #[test]
    fn handles_utf8_split_mid_character_gracefully() {
        // Note: this parser takes &str; the caller must keep UTF-8 boundaries.
        // Here we check that multi-byte characters survive a reasonable split.
        let mut p = SseParser::new();
        let mut got = p.push("data: 中文");
        got.extend(p.push("文本\n\n"));
        assert_eq!(got, vec!["中文文本".to_string()]);
    }
}
