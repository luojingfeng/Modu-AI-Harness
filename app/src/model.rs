use modu_protocol::{Event, ModelRowView, PlanItemView, UndoFile};
use std::collections::VecDeque;

pub const MAX_MESSAGES: usize = 256;
pub const MAX_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
pub const MAX_SESSIONS: usize = 16;

/// Retry the pending session's project, never the currently selected tab's.
pub fn pending_workspace(sessions: &[Session]) -> Option<&str> {
    sessions
        .iter()
        .find(|s| s.id.is_none() && !s.archived)
        .map(|s| s.workspace.as_str())
}

#[derive(Clone, Debug)]
pub struct Message {
    pub id: usize,
    pub role: &'static str,
    pub text: String,
}

#[derive(Default)]
pub struct Transcript {
    pub messages: VecDeque<Message>,
    pub bytes: usize,
    pub dropped: usize,
    next_id: usize,
}

impl Transcript {
    pub fn push(&mut self, text: String) {
        self.add("Modu", text);
    }

    pub fn add(&mut self, role: &'static str, text: String) {
        let text = bounded_tail(&text, MAX_MESSAGE_BYTES);
        self.bytes += text.len();
        self.messages.push_back(Message {
            id: self.next_id,
            role,
            text,
        });
        self.next_id += 1;
        self.trim();
    }

    pub fn delta(&mut self, text: &str, new_message: bool) {
        if new_message || self.messages.back().is_none_or(|m| m.role != "Modu") {
            self.add("Modu", String::new());
        }
        if let Some(last) = self.messages.back_mut() {
            self.bytes -= last.text.len();
            last.text.push_str(text);
            last.text = bounded_tail(&last.text, MAX_MESSAGE_BYTES);
            self.bytes += last.text.len();
        }
        self.trim();
    }

    fn trim(&mut self) {
        while self.messages.len() > MAX_MESSAGES || self.bytes > MAX_BYTES {
            if let Some(message) = self.messages.pop_front() {
                self.bytes -= message.text.len();
                self.dropped += 1;
            }
        }
    }
}

fn bounded_tail(text: &str, max: usize) -> String {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

#[derive(Clone)]
pub struct Approval {
    pub id: u64,
    pub tool: String,
    pub preview: String,
    pub reason: String,
}

pub struct Session {
    pub activity: crate::status::Activity,
    pub hidden: bool,
    pub history: crate::history::HistoryPage,
    pub effort: Option<String>,
    pub effort_ladder: Vec<String>,
    pub workspace: String,
    pub archived: bool,
    pub id: Option<u64>,
    pub title: String,
    /// A name chosen in the sidebar. The first message must not replace it.
    pub title_locked: bool,
    pub transcript: Transcript,
    pub busy: bool,
    pub phase: String,
    pub error: Option<String>,
    pub approvals: VecDeque<Approval>,
    pub question: Option<(u64, modu_protocol::QuestionPrompt)>,
    pub plan: Vec<PlanItemView>,
    pub files: Vec<UndoFile>,
    pub models: Vec<ModelRowView>,
    pub model: String,
    pub tokens: u64,
    pub stream_started: bool,
}

impl Session {
    pub fn removable(&self) -> bool {
        !self.hidden
            && !self.busy
            && !self.history.restoring
            && !self.history.loading
            && self.approvals.is_empty()
            && self.question.is_none()
    }

    /// Only release this window's cache; never delete a workspace or server log.
    pub fn close_local(&mut self) -> bool {
        if !self.removable() {
            return false;
        }
        let workspace = self.workspace.clone();
        *self = Self::new("新会话", None);
        self.workspace = workspace;
        self.hidden = true;
        self.archived = true;
        true
    }
    /// Rename the window session. Empty names are rejected; 40 characters is the sidebar limit.
    pub fn rename_title(&mut self, raw: &str) -> Result<(), &'static str> {
        let title = raw.trim();
        if title.is_empty() {
            return Err("会话名称不能为空");
        }
        if title.chars().count() > 40 {
            return Err("会话名称最多 40 个字");
        }
        self.title = title.to_string();
        self.title_locked = true;
        Ok(())
    }

    pub fn history_writable(&self) -> bool {
        !self.archived
            && !self.history.restoring
            && !self.history.loading
            && !self.history.viewing_past()
    }
    pub fn new(title: impl Into<String>, id: Option<u64>) -> Self {
        Self {
            activity: Default::default(),
            hidden: false,
            history: Default::default(),
            effort: None,
            effort_ladder: vec![],
            archived: false,
            workspace: String::new(),
            id,
            title: title.into(),
            title_locked: false,
            transcript: Transcript::default(),
            busy: false,
            phase: "就绪".into(),
            error: None,
            approvals: VecDeque::new(),
            question: None,
            plan: vec![],
            files: vec![],
            models: vec![],
            model: "服务端默认模型".into(),
            tokens: 0,
            stream_started: false,
        }
    }

    pub fn begin(&mut self, text: String) {
        self.activity.begin();
        if self.transcript.messages.is_empty() && !self.title_locked {
            self.title = text.chars().take(20).collect();
        }
        self.transcript.add("你", text);
        self.busy = true;
        self.stream_started = false;
        self.error = None;
        self.phase = "思考中".into();
    }

    /// Never subscribe stale numeric IDs after a connection loss: a restarted
    /// server can reuse them. Keep the transcript, but require a new session.
    pub fn detach(&mut self) {
        self.activity.detach();
        self.history.restoring = false;
        self.history.loading = false;
        self.history.pending = None;
        self.archived = true;
        self.id = None;
        self.busy = false;
        self.phase = "连接已断开 · 原任务状态未知，此会话只读".into();
        self.approvals.clear();
        self.question = None;
    }

    pub fn apply(&mut self, event: Event) -> bool {
        if self.id != Some(event.session()) {
            return false;
        }
        self.activity.observe(&event);
        match event {
            Event::Delta { text, .. } => {
                let text = self.activity.ingest_delta(&text);
                if let Some(plan) = self.activity.streamed_plan.take() {
                    self.plan = plan;
                }
                if !text.is_empty() {
                    self.transcript.delta(&text, !self.stream_started);
                    self.stream_started = true;
                }
                self.busy = true;
                self.phase = "正在回复".into();
            }
            // 后台子代理完成后，服务端自己开的一轮：没有用户消息，照常接收回复。
            Event::AutoTurn { .. } => {
                self.activity.begin();
                self.transcript
                    .add("Modu", "后台子代理已完成，继续处理它们的结果。".into());
                self.busy = true;
                self.stream_started = false;
                self.error = None;
                self.phase = "处理后台结果".into();
            }
            Event::TurnComplete { usage, .. } => {
                self.flush_reply_tail();
                self.tokens = usage.prompt_tokens + usage.completion_tokens;
                self.finish("已完成");
            }
            Event::Interrupted { .. } => {
                self.flush_reply_tail();
                self.finish("已停止");
            }
            Event::TurnFailed { message, .. } => {
                self.flush_reply_tail();
                self.finish("发生错误");
                self.error = Some(message);
            }
            Event::Error { message, fatal, .. } => {
                if fatal {
                    self.finish("会话不可用");
                }
                self.error = Some(message);
            }
            Event::ActivityState { state, .. } => {
                self.phase = match state.as_str() {
                    "thinking" => "正在思考",
                    "working" => "正在执行",
                    "checking" => "正在检查",
                    "searching" => "正在检索",
                    "reading" => "正在阅读",
                    "writing" => "正在修改",
                    "executing" => "正在执行",
                    "planning" => "正在规划",
                    other => other,
                }
                .into();
            }
            Event::ApprovalNeeded {
                request_id,
                tool,
                preview,
                reason,
                agent,
                ..
            } => {
                // 几个子代理同时要权限时，得说清是哪一个在要。
                let preview = match agent {
                    Some(tag) => format!("{preview}\n（来自子代理 #{} · {}）", tag.id, tag.topic),
                    None => preview,
                };
                if !self.approvals.iter().any(|a| a.id == request_id) {
                    self.approvals.push_back(Approval {
                        id: request_id,
                        tool,
                        preview,
                        reason,
                    });
                }
                self.phase = "等待批准".into();
            }
            Event::QuestionNeeded {
                request_id, prompt, ..
            } => {
                self.question = Some((request_id, prompt));
                self.phase = "等待回答".into();
            }
            Event::PlanState { items, .. } => self.plan = items,
            Event::EffortSet {
                requested, ladder, ..
            } => {
                self.effort = Some(requested);
                self.effort_ladder = ladder;
            }
            Event::UndoList { files, .. } => self.files = files,
            Event::ModelsListed { rows, .. } => {
                if let Some(row) = rows.iter().find(|r| r.active) {
                    self.model = row.model.clone();
                }
                self.models = rows;
            }
            Event::ModelDeleted { name, .. } => {
                self.models
                    .retain(|row| !row.name.eq_ignore_ascii_case(&name));
            }
            Event::ModelInUse { row, .. } => self.model = row.model,
            Event::ContextUsage { used_tokens, .. } => self.tokens = used_tokens,
            _ => {}
        }
        true
    }

    fn flush_reply_tail(&mut self) {
        let tail = self.activity.finish_reply_filter();
        if !tail.is_empty() {
            self.transcript.delta(&tail, !self.stream_started);
        }
    }

    pub fn finish(&mut self, phase: &str) {
        self.activity.stop();
        self.busy = false;
        self.stream_started = false;
        self.approvals.clear();
        self.question = None;
        self.phase = phase.into();
    }
}

#[cfg(test)]
mod removal_tests {
    use super::*;
    #[test]
    fn removing_a_tab_is_local_and_rejects_running_or_restoring_sessions() {
        let mut session = Session::new("task", Some(4));
        session.begin("keep project files".into());
        assert!(!session.close_local());
        assert!(!session.hidden);
        session.finish("done");
        session.history.restoring = true;
        assert!(!session.close_local());
        session.history.restoring = false;
        assert!(session.close_local());
        assert!(session.hidden && session.archived);
        assert_eq!(session.id, None);
        assert!(session.transcript.messages.is_empty());
        assert!(!session.history_writable());
        assert!(!session.apply(Event::Delta {
            session: 4,
            text: "late".into()
        }));
    }

    #[test]
    fn a_chosen_name_survives_the_first_message_and_rejects_a_blank_name() {
        let mut named = Session::new("开始一个任务", None);
        assert!(named.rename_title("  调研报告  ").is_ok());
        assert_eq!(named.title, "调研报告");
        named.begin("请先只读查看项目结构，介绍主要模块与启动方式".into());
        assert_eq!(named.title, "调研报告");
        assert!(named.rename_title("   ").is_err());
        assert!(named.rename_title(&"名".repeat(41)).is_err());
        assert_eq!(named.title, "调研报告");

        let mut fresh = Session::new("开始一个任务", None);
        fresh.begin("请先只读查看项目结构，介绍主要模块与启动方式".into());
        assert_eq!(fresh.title, "请先只读查看项目结构，介绍主要模块与启动");
        assert_eq!(fresh.title.chars().count(), 20);
        assert!(!fresh.title_locked);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_creation_keeps_its_project_across_tab_switch_and_reconnect() {
        let mut a = Session::new("A", Some(1));
        a.workspace = "/project/a".into();
        a.detach();
        let mut b = Session::new("B", None);
        b.workspace = "/project/b".into();
        b.error = Some("creation failed".into());
        assert_eq!(pending_workspace(&[a, b]), Some("/project/b"));
    }

    #[test]
    fn failed_or_disconnected_restore_never_becomes_writable_empty_context() {
        let mut s = Session::new("saved task", None);
        s.history.restoring = true;
        s.history.loading = true;
        assert!(!s.history_writable());
        s.id = Some(8);
        s.history.loading = false;
        assert!(
            !s.history_writable(),
            "queue failure is not a successful resume"
        );
        s.detach();
        assert!(!s.history_writable());
        let mut confirmed = Session::new("restored", Some(9));
        confirmed.history.restoring = false;
        confirmed.history.loading = true;
        assert!(!confirmed.history_writable());
        confirmed.history.pending = Some(usize::MAX);
        assert!(confirmed.history.accept(0, 12, 12));
        assert!(confirmed.history_writable());
        confirmed.history.pending = Some(0);
        assert!(confirmed.history.accept(0, 12, 24));
        assert!(
            !confirmed.history_writable(),
            "must return to latest before sending"
        );
    }

    #[test]
    fn disconnected_session_is_read_only_and_rejects_old_events() {
        let mut s = Session::new("keep history", Some(5));
        s.begin("hello".into());
        s.detach();
        assert!(s.archived);
        assert_eq!(s.id, None);
        assert!(!s.busy);
        assert!(s.phase.contains("未知"));
        assert_eq!(s.transcript.messages[0].text, "hello");
        assert!(!s.apply(Event::Delta {
            session: 5,
            text: "new server unrelated task".into()
        }));
    }

    #[test]
    fn long_history_keeps_a_bounded_utf8_tail() {
        let mut history = Transcript::default();
        for _ in 0..20_000 {
            history.push("中文消息".repeat(100));
        }
        assert!(!history.messages.is_empty());
        assert!(history.messages.len() <= 256);
        assert!(history.bytes <= 2 * 1024 * 1024);
        assert!(history.messages.back().unwrap().text.ends_with("中文消息"));
    }

    #[test]
    fn oversized_stream_is_bounded_and_other_sessions_are_ignored() {
        let mut session = Session::new("test", Some(7));
        assert!(!session.apply(Event::Delta {
            session: 8,
            text: "wrong".into()
        }));
        for _ in 0..100 {
            session.apply(Event::Delta {
                session: 7,
                text: "汉".repeat(1000),
            });
        }
        assert_eq!(session.transcript.messages.len(), 1);
        assert!(session.transcript.bytes <= MAX_MESSAGE_BYTES);
        assert!(session.transcript.messages[0].text.ends_with('汉'));
        session.apply(Event::Interrupted { session: 7 });
        assert!(!session.busy);
    }

    #[test]
    fn successive_turns_never_merge_assistant_messages() {
        let mut s = Session::new("test", Some(1));
        s.begin("one".into());
        s.apply(Event::Delta {
            session: 1,
            text: "first".into(),
        });
        s.apply(Event::TurnComplete {
            session: 1,
            usage: Default::default(),
        });
        s.begin("two".into());
        s.apply(Event::Delta {
            session: 1,
            text: "second".into(),
        });
        assert_eq!(s.transcript.messages.len(), 4);
        assert_eq!(s.transcript.messages[1].text, "first");
        assert_eq!(s.transcript.messages[3].text, "second");
    }

    #[test]
    fn nonfatal_error_keeps_execution_and_pending_approval() {
        let mut s = Session::new("running", Some(1));
        s.begin("work".into());
        s.apply(Event::ApprovalNeeded {
            session: 1,
            request_id: 9,
            tool: "Bash".into(),
            preview: "command".into(),
            reason: "approval required".into(),
            agent: None,
        });
        s.apply(Event::Error {
            session: 1,
            message: "invalid setting".into(),
            fatal: false,
        });
        assert!(s.busy);
        assert_eq!(s.approvals.front().unwrap().id, 9);
        s.apply(Event::Error {
            session: 1,
            message: "session closed".into(),
            fatal: true,
        });
        assert!(!s.busy);
    }
}
