use modu_core::{Block, Role, Turn};
use modu_protocol::{Event, RoleView, SessionId, TurnView};

const PAGE_BYTES: usize = 1024 * 1024;
const TEXT_BYTES: usize = 64 * 1024;
const MARKER: &str = "\n[历史内容已截断；完整内容保留在服务端会话记录中]";

fn prefix(text: &str, cap: usize) -> &str {
    let mut end = text.len().min(cap);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn append(out: &mut String, text: &str, cap: usize) -> bool {
    let remaining = cap.saturating_sub(out.len());
    let part = prefix(text, remaining);
    out.push_str(part);
    part.len() != text.len()
}

/// How background results start when the harness hands them to the model
/// (`[Background task result]` / `[Background task results; …]`).
pub(crate) const BACKGROUND_RESULTS_PREFIX: &str = "[Background task result";

/// `[Background agents #3, #5 reported back]` from the receipts' task ids.
pub(crate) fn background_notice(text: &str) -> String {
    let mut ids: Vec<u64> = Vec::new();
    for part in text.split("\"task_id\":").skip(1) {
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(id) = digits.parse()
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return "[Background agents reported back]".into();
    }
    let list = ids
        .iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[Background agents {list} reported back]")
}

/// The one projection of a stored turn into what a client shows — used by
/// `GetWindow` and `GetHistoryPage` alike (there used to be three copies, and
/// they drifted). Each borrowed block is bounded before allocating or parsing
/// tool arguments, so a huge turn is never duplicated whole.
pub(super) fn view(turn: &Turn) -> TurnView {
    // The turn that started a goal replays as the command the user typed
    // (`/goal …`, `/research …`), not as the contract the model was given.
    if turn.role() == Role::User
        && let Some(Block::Text(text)) = turn.blocks().first()
        && let Some(rest) = text.strip_prefix(modu_core::GOAL_START_PREFIX)
    {
        let command = rest
            .trim_start_matches('\n')
            .split("\n\n<goal_contract>")
            .next()
            .unwrap_or("")
            .to_string();
        return TurnView {
            role: RoleView::User,
            text: command,
            tokens: turn.tokens(),
            tool_calls: Vec::new(),
            output_preview: String::new(),
            is_tool_result: false,
            tool_call_ids: Vec::new(),
            tool_results: Vec::new(),
        };
    }
    // Background results handed to the model by the harness, not the user's
    // words: replay them as one notice line naming the agents.
    if turn.role() == Role::User
        && let Some(Block::Text(text)) = turn.blocks().first()
        && text.starts_with(BACKGROUND_RESULTS_PREFIX)
    {
        return TurnView {
            role: RoleView::System,
            text: background_notice(text),
            tokens: turn.tokens(),
            tool_calls: Vec::new(),
            output_preview: String::new(),
            is_tool_result: false,
            tool_call_ids: Vec::new(),
            tool_results: Vec::new(),
        };
    }
    let mut text = String::new();
    let mut output_preview = String::new();
    let mut tool_calls = Vec::new();
    let mut calls_bytes = 0;
    let mut truncated = false;
    for block in turn.blocks() {
        match block {
            Block::Text(value) | Block::ToolResult { content: value, .. } => {
                if !text.is_empty() {
                    truncated |= append(&mut text, "\n", TEXT_BYTES);
                }
                truncated |= append(&mut text, value, TEXT_BYTES);
                if matches!(block, Block::ToolResult { .. }) {
                    truncated |= append(
                        &mut output_preview,
                        &modu_tools::preview_output(prefix(value, 4096)),
                        4096,
                    );
                }
            }
            Block::Image { media_type, .. } => {
                truncated |= media_type.len() > 128;
                truncated |= append(
                    &mut text,
                    &format!("[image: {}]", prefix(media_type, 128)),
                    TEXT_BYTES,
                );
            }
            Block::ToolCall { name, args, .. } => {
                if calls_bytes >= 8192 || tool_calls.len() >= 64 {
                    truncated = true;
                    continue;
                }
                let mut call = String::new();
                truncated |= append(&mut call, name, 1024);
                let summary = if args.len() <= 8192 {
                    modu_tools::describe_call(prefix(name, 1024), args)
                } else {
                    truncated = true;
                    prefix(args, 1024).to_string()
                };
                if !summary.is_empty() {
                    call.push('(');
                    truncated |= append(&mut call, &summary, 2047);
                    call.push(')');
                }
                truncated |= call.len() > 8192 - calls_bytes;
                let call = prefix(&call, 8192 - calls_bytes).to_owned();
                calls_bytes += call.len();
                tool_calls.push(call);
            }
            _ => {}
        }
    }
    if truncated {
        text.push_str(MARKER);
    }
    let (mut tool_call_ids, mut tool_results) = modu_protocol::tool_detail(turn, |content| {
        let mut out = String::new();
        append(
            &mut out,
            &modu_tools::preview_output(prefix(content, 4096)),
            4096,
        );
        out
    });
    // Keep the ids parallel to the (bounded) call summaries.
    tool_call_ids.truncate(tool_calls.len());
    tool_results.truncate(64);
    TurnView {
        role: match turn.role() {
            Role::System => RoleView::System,
            Role::User => RoleView::User,
            Role::Assistant => RoleView::Assistant,
            Role::Tool => RoleView::Tool,
        },
        text,
        output_preview,
        tool_calls,
        tokens: turn.tokens(),
        is_tool_result: turn.is_tool_result(),
        tool_call_ids,
        tool_results,
    }
}

pub(super) fn page<'a>(
    session: SessionId,
    requested: usize,
    len: usize,
    total: usize,
    source: impl Iterator<Item = &'a Turn>,
) -> Event {
    let len = len.clamp(1, 64);
    let from = if requested == usize::MAX {
        total.saturating_sub(len)
    } else {
        requested.min(total)
    };
    let mut next = from;
    let mut turns = Vec::new();
    // Conservative fixed envelope allowance covers five varints, vector length
    // and enum tag on both 32-bit and 64-bit peers.
    let mut bytes = 128;
    for (index, turn) in source.enumerate().skip(from).take(len) {
        if super::is_internal_todo_review_turn(turn) {
            next = index + 1;
            continue;
        }
        let row = view(turn);
        let row_bytes = postcard::to_allocvec(&row)
            .expect("TurnView serialization")
            .len();
        if bytes + row_bytes > PAGE_BYTES.min(modu_protocol::MAX_FRAME_BYTES) {
            break;
        }
        bytes += row_bytes;
        turns.push(row);
        next = index + 1;
    }
    Event::HistoryPage {
        session,
        from,
        next,
        total,
        turns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn history_page_bounds_tail_and_wire() {
        let turns: Vec<_> = (0..130).map(|i| Turn::user(i.to_string())).collect();
        let event = page(7, usize::MAX, 999, turns.len(), turns.iter());
        assert!(
            matches!(&event, Event::HistoryPage { from: 66, next: 130, total: 130, turns, .. } if turns.len() == 64 && turns[0].text == "66")
        );
        let bytes = postcard::to_allocvec(&event).unwrap();
        let framed = modu_protocol::encode_frame(modu_protocol::FrameKind::Event, &bytes).unwrap();
        let (_, payload) = modu_protocol::decode_frame(&framed).unwrap();
        assert_eq!(postcard::from_bytes::<Event>(payload).unwrap(), event);
        assert!(
            matches!(page(7, 500, 0, turns.len(), turns.iter()), Event::HistoryPage { from: 130, next: 130, turns, .. } if turns.is_empty())
        );
    }
    #[test]
    fn history_page_large_unicode_is_explicit_and_bounded() {
        let turns: Vec<_> = (0..64).map(|_| Turn::user("界".repeat(100_000))).collect();
        let event = page(1, 0, 64, turns.len(), turns.iter());
        if let Event::HistoryPage { next, turns, .. } = &event {
            assert!(*next > 0 && *next < 64);
            assert!(turns[0].text.contains("历史内容已截断"));
        } else {
            panic!("expected history page");
        }
        assert!(postcard::to_allocvec(&event).unwrap().len() <= PAGE_BYTES);
    }
    #[test]
    fn history_page_internal_only_page_advances_raw_cursor() {
        let turns = [
            Turn::user(format!("{} hidden", modu_core::TODO_REVIEW_INTERNAL_PREFIX)),
            Turn::user("visible"),
        ];
        assert!(
            matches!(page(1, 0, 1, turns.len(), turns.iter()), Event::HistoryPage { from: 0, next: 1, total: 2, turns, .. } if turns.is_empty())
        );
        assert!(
            matches!(page(1, 1, 1, turns.len(), turns.iter()), Event::HistoryPage { from: 1, next: 2, turns, .. } if turns[0].text == "visible")
        );
    }
    #[test]
    fn history_page_continuation_does_not_skip_large_turns() {
        let turns: Vec<_> = (0..35)
            .map(|i| Turn::user(format!("{i}:{}", "x".repeat(70_000))))
            .collect();
        let mut cursor = 0;
        let mut seen = Vec::new();
        while cursor < turns.len() {
            let Event::HistoryPage {
                next, turns: rows, ..
            } = page(1, cursor, 64, turns.len(), turns.iter())
            else {
                unreachable!()
            };
            assert!(next > cursor);
            seen.extend(
                rows.into_iter()
                    .map(|r| r.text.split(':').next().unwrap().parse::<usize>().unwrap()),
            );
            cursor = next;
        }
        assert_eq!(seen, (0..35).collect::<Vec<_>>());
    }

    #[test]
    fn history_page_tool_views_keep_call_and_result_semantics() {
        let turns = [
            Turn::new(
                Role::Assistant,
                vec![Block::ToolCall {
                    id: "1".into(),
                    name: "Read".into(),
                    args: r#"{"file_path":"/tmp/demo.rs"}"#.into(),
                }],
                5,
            ),
            Turn::new(
                Role::Tool,
                vec![Block::ToolResult {
                    call_id: "1".into(),
                    content: "file content".into(),
                    is_error: false,
                }],
                3,
            ),
        ];
        let Event::HistoryPage { turns, .. } = page(1, 0, 64, turns.len(), turns.iter()) else {
            unreachable!()
        };
        assert!(turns[0].tool_calls[0].contains("Read"));
        assert!(turns[1].is_tool_result);
        assert_eq!(turns[1].text, "file content");
        assert!(turns[1].output_preview.contains("file content"));
    }
}
