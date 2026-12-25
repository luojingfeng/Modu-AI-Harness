//! Bounded page navigation; never reuse a numeric session across connections.
use crate::model::Transcript;
use modu_protocol::{RoleView, TurnView};

pub const PAGE_SIZE: usize = 64;

/// Undo must work even when there are no connected/open server sessions.
pub fn restore_catalog_row(
    rows: &mut Vec<modu_protocol::SessionSummary>,
    row: modu_protocol::SessionSummary,
) {
    if !rows.iter().any(|existing| existing.id == row.id) {
        rows.push(row);
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.updated_at_ms));
}

#[derive(Default)]
pub struct HistoryPage {
    pub restoring: bool,
    pub source_id: Option<String>,
    pub loading: bool,
    pub pending: Option<usize>,
    pub from: usize,
    pub next: usize,
    pub total: usize,
    pub loaded: bool,
}

impl HistoryPage {
    pub fn accept(&mut self, from: usize, next: usize, total: usize) -> bool {
        let Some(expected) = self.pending else {
            return false;
        };
        if (expected != usize::MAX && expected.min(total) != from) || from > next || next > total {
            return false;
        }
        self.from = from;
        self.next = next;
        self.total = total;
        self.loading = false;
        self.pending = None;
        self.loaded = true;
        true
    }
    pub fn viewing_past(&self) -> bool {
        self.loaded && self.next < self.total
    }
}

pub fn transcript(turns: Vec<TurnView>) -> Transcript {
    let mut out = Transcript::default();
    for turn in turns {
        // Tool traces stay on the server. The conversation shows the user's
        // text and the assistant's own words.
        if turn.is_tool_result || matches!(turn.role, RoleView::Tool | RoleView::System) {
            continue;
        }
        let role = match turn.role {
            RoleView::User => "你",
            RoleView::Assistant => "Modu",
            RoleView::Tool | RoleView::System => continue,
        };
        let text = if role == "Modu" {
            crate::status::visible_reply(&turn.text)
        } else {
            turn.text
        };
        if !text.trim().is_empty() {
            out.add(role, text);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn undo_restores_catalog_without_a_live_session_or_duplicate_rows() {
        let row = modu_protocol::SessionSummary {
            id: "log".into(),
            title: "task".into(),
            cwd: "/project".into(),
            model: "test".into(),
            updated_at_ms: 42,
        };
        let mut rows = vec![];
        restore_catalog_row(&mut rows, row.clone());
        restore_catalog_row(&mut rows, row);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "log");
    }
    #[test]
    fn pages_reject_unsolicited_and_stale_replies() {
        let mut p = HistoryPage::default();
        assert!(!p.accept(0, 64, 128));
        p.pending = Some(64);
        p.loading = true;
        assert!(!p.accept(0, 64, 128));
        assert!(p.accept(64, 128, 128));
        assert!(!p.loading);
        assert!(!p.viewing_past());
        p.pending = Some(0);
        assert!(p.accept(0, 64, 128));
        assert!(p.viewing_past());
    }
    #[test]
    fn tail_and_empty_filtered_pages_keep_raw_cursor() {
        let mut p = HistoryPage {
            pending: Some(usize::MAX),
            ..Default::default()
        };
        assert!(p.accept(73, 137, 137));
        p.pending = Some(9);
        assert!(p.accept(9, 73, 137));
        assert_eq!(p.next, 73);
    }
    #[test]
    fn cursor_clamps_when_server_history_shrinks() {
        let mut p = HistoryPage {
            pending: Some(128),
            loading: true,
            ..Default::default()
        };
        assert!(p.accept(80, 80, 80));
        assert!(!p.loading);
    }
    #[test]
    fn restored_roles_and_tool_calls_are_not_lost() {
        let turns = vec![
            TurnView {
                role: RoleView::Assistant,
                text: "说明".into(),
                tokens: 0,
                tool_calls: vec!["Read(main.rs)".into()],
                output_preview: String::new(),
                is_tool_result: false,
                tool_call_ids: vec![],
                tool_results: vec![],
            },
            TurnView {
                role: RoleView::Tool,
                text: "完整输出".into(),
                tokens: 0,
                tool_calls: vec![],
                output_preview: "摘要".into(),
                is_tool_result: true,
                tool_call_ids: vec![],
                tool_results: vec![],
            },
        ];
        let t = transcript(turns);
        assert_eq!(t.messages.len(), 1);
        assert_eq!(t.messages[0].role, "Modu");
        assert_eq!(t.messages[0].text, "说明");
        assert!(!t.messages[0].text.contains("Read"));
    }
}
