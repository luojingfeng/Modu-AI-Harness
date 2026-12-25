//! Local telemetry of actual harness events; timestamps are receipt times.
use modu_protocol::{Event, PlanItemStatus, PlanItemView, UsageView};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 只有后端保证未修改配置的明确拒绝允许直接重试；通用错误不能冒充成功或确定失败。
pub fn model_error_is_uncertain(message: &str, fatal: bool) -> bool {
    fatal || message != modu_protocol::MODEL_CHANGE_BUSY_MESSAGE
}

/// 删除失败时只说下一步，不把服务端路径或英文原文摊到界面上。
pub fn model_delete_error(message: &str) -> String {
    if message.contains("is active") {
        "这个模型正在使用，请先切换到其他模型再删除。".into()
    } else if message.contains("busy") {
        "有会话仍在运行，请先停止后再删除模型。".into()
    } else if message.contains("no saved model") {
        "没有找到已保存的模型配置。".into()
    } else {
        "模型没有删除，请稍后重试。".into()
    }
}

/// 切换期间保留已确认的模型名，明确显示等待状态，不提前宣称成功。
pub fn model_button_label(live: bool, current: &str, pending: bool) -> String {
    if !live {
        "本地演示".into()
    } else if pending {
        format!("正在切换… · {current}")
    } else {
        current.into()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    Interrupted,
    Failed,
    Disconnected,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentState {
    Running,
    Done,
    Failed,
    Interrupted,
    Unknown,
}
impl AgentState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "运行中",
            Self::Done => "已完成",
            Self::Failed => "失败",
            Self::Interrupted => "已中断",
            Self::Unknown => "状态未知",
        }
    }
}
pub struct Agent {
    pub id: u64,
    pub parent: Option<u64>,
    pub depth: u32,
    pub topic: String,
    pub state: AgentState,
    pub tokens: u64,
    pub last_activity: String,
    started: Instant,
    finished: Option<Instant>,
}
impl Agent {
    pub fn elapsed(&self) -> Duration {
        self.finished
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(self.started)
    }
}
#[derive(Default)]
pub struct Activity {
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
    pub usage: Option<UsageView>,
    pub context: Option<(u64, u64)>,
    pub swarm: Option<(u32, u32, u32)>,
    pub goal: Option<String>,
    pub agents: Vec<Agent>,
    pub overflowed: bool,
    pub outcome: Option<Outcome>,
    reply_carry: String,
    hide_tool_preview: bool,
    hide_plan_rows: bool,
    started: Option<Instant>,
    finished: Option<Instant>,
    lines: String,
    plan_tail: String,
    pub streamed_plan: Option<Vec<PlanItemView>>,
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}
fn tail(text: &str, max: usize) -> String {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}
impl Activity {
    pub fn begin(&mut self) {
        self.started = Some(Instant::now());
        self.finished = None;
        self.started_at_ms = Some(now_ms());
        self.finished_at_ms = None;
        self.usage = None;
        self.outcome = None;
        self.agents.clear();
        self.overflowed = false;
        self.lines.clear();
        self.plan_tail.clear();
        self.streamed_plan = None;
        self.reply_carry.clear();
        self.hide_tool_preview = false;
        self.hide_plan_rows = false;
    }
    pub fn elapsed(&self) -> Duration {
        self.started
            .map(|s| {
                self.finished
                    .unwrap_or_else(Instant::now)
                    .saturating_duration_since(s)
            })
            .unwrap_or_default()
    }
    pub fn needs_tick(&self) -> bool {
        self.started.is_some() && self.finished.is_none()
    }
    pub fn stop(&mut self) {
        if self.started.is_some() && self.finished.is_none() {
            self.finished = Some(Instant::now());
            self.finished_at_ms = Some(now_ms());
        }
    }
    fn end(&mut self, outcome: Outcome) {
        self.stop();
        self.outcome = Some(outcome);
        for agent in &mut self.agents {
            if agent.state == AgentState::Running {
                agent.state = if outcome == Outcome::Interrupted {
                    AgentState::Interrupted
                } else {
                    AgentState::Unknown
                };
                agent.finished = Some(Instant::now());
            }
        }
    }
    pub fn detach(&mut self) {
        if self.needs_tick() {
            self.end(Outcome::Disconnected);
        }
    }
    pub fn observe(&mut self, event: &Event) {
        match event {
            Event::Delta { .. } | Event::ActivityState { .. }
                if self.started.is_none() || self.finished.is_some() =>
            {
                self.begin()
            }
            Event::TurnComplete { usage, .. } => {
                self.usage = Some(*usage);
                self.end(Outcome::Completed);
            }
            Event::TurnFailed { .. } | Event::Error { fatal: true, .. } => {
                self.end(Outcome::Failed)
            }
            Event::Interrupted { .. } => self.end(Outcome::Interrupted),
            Event::ContextUsage {
                used_tokens,
                window,
                ..
            } => self.context = Some((*used_tokens, *window)),
            Event::SwarmLimits {
                max_concurrent,
                max_total,
                max_depth,
                ..
            } => self.swarm = Some((*max_concurrent, *max_total, *max_depth)),
            Event::GoalState { objective, .. } => {
                self.goal = objective.as_ref().map(|s| s.chars().take(512).collect())
            }
            Event::PlanState { .. } => {
                self.plan_tail.clear();
                self.streamed_plan = None;
            }
            _ => {}
        }
    }
    fn agent(&mut self, id: u64) -> Option<&mut Agent> {
        if let Some(index) = self.agents.iter().position(|a| a.id == id) {
            return self.agents.get_mut(index);
        }
        if self.agents.len() >= 64 {
            self.overflowed = true;
            let index = self
                .agents
                .iter()
                .position(|a| a.state != AgentState::Running)?;
            self.agents.remove(index);
        }
        self.agents.push(Agent {
            id,
            parent: None,
            depth: 1,
            topic: String::new(),
            state: AgentState::Running,
            tokens: 0,
            last_activity: String::new(),
            started: Instant::now(),
            finished: None,
        });
        self.agents.last_mut()
    }
    fn lifecycle(&mut self, line: &str) {
        let Some(rest) = line
            .trim()
            .strip_prefix("[subagent #")
            .and_then(|s| s.strip_suffix(']'))
        else {
            return;
        };
        let Some((id, rest)) = rest.split_once(' ') else {
            return;
        };
        let Ok(id) = id.parse() else {
            return;
        };
        let (head, body) = rest.split_once('|').unwrap_or((rest, ""));
        let mut words = head.split_whitespace();
        let Some(action) = words.next() else {
            return;
        };
        if !matches!(action, "started" | "usage" | "finished" | "failed") {
            return;
        }
        let Some(agent) = self.agent(id) else {
            return;
        };
        match action {
            "started" => {
                agent.topic = body.trim().chars().take(512).collect();
                for word in words {
                    if let Some(d) = word.strip_prefix('d').and_then(|s| s.parse().ok()) {
                        agent.depth = d;
                    }
                    if let Some(p) = word.strip_prefix('p').and_then(|s| s.parse().ok()) {
                        agent.parent = Some(p);
                    }
                }
            }
            "usage" | "finished" | "failed" => {
                if let Some(tokens) = body.split_whitespace().next().and_then(|s| s.parse().ok()) {
                    agent.tokens = tokens;
                }
                if action != "usage" {
                    agent.state = if action == "finished" {
                        AgentState::Done
                    } else {
                        AgentState::Failed
                    };
                    agent.finished = Some(Instant::now());
                }
                if action == "failed" {
                    agent.last_activity = body.trim().chars().take(256).collect();
                }
            }
            _ => {}
        }
    }
    pub fn ingest_delta(&mut self, text: &str) -> String {
        let mut display = String::new();
        for (index, part) in text.split('\u{1e}').enumerate() {
            if index > 0
                && let Some((id, content)) =
                    part.strip_prefix("SA").and_then(|s| s.split_once('\u{1f}'))
                && let Ok(id) = id.parse::<u64>()
            {
                if let Some(agent) = self.agent(id) {
                    agent.last_activity = tail(content, 1024).chars().take(256).collect();
                }
                continue;
            }
            display.push_str(part);
        }
        self.lines.push_str(&display);
        while let Some(end) = self.lines.find('\n') {
            let line = self.lines[..end].to_owned();
            self.lines.drain(..=end);
            self.lifecycle(&line);
        }
        self.lines = tail(&self.lines, 8192);
        self.plan_tail.push_str(&display);
        self.plan_tail = tail(&self.plan_tail, 65536);
        if let Some(plan) = parse_plan(&self.plan_tail) {
            self.streamed_plan = Some(plan);
        }
        self.filter_reply(&display)
    }

    /// Drop a trailing hidden fragment at the end of a turn. Prose is already emitted.
    pub fn finish_reply_filter(&mut self) -> String {
        let pending = std::mem::take(&mut self.reply_carry);
        let hidden = self.partial_might_be_hidden(&pending);
        self.hide_tool_preview = false;
        self.hide_plan_rows = false;
        if hidden { String::new() } else { pending }
    }

    fn filter_reply(&mut self, chunk: &str) -> String {
        self.reply_carry.push_str(chunk);
        let mut out = String::new();
        while let Some(end) = self.reply_carry.find('\n') {
            let line = self.reply_carry[..end].to_owned();
            self.reply_carry.drain(..=end);
            if let Some(visible) = self.classify_line(&line) {
                out.push_str(&visible);
                out.push('\n');
            }
        }
        if !self.partial_might_be_hidden(&self.reply_carry) {
            out.push_str(&self.reply_carry);
            self.reply_carry.clear();
        }
        out
    }

    fn classify_line(&mut self, line: &str) -> Option<String> {
        if self.hide_tool_preview {
            if line.trim().is_empty() || is_tool_preview(line) {
                return None;
            }
            self.hide_tool_preview = false;
        }
        if self.hide_plan_rows {
            if is_plan_row(line) {
                return None;
            }
            self.hide_plan_rows = false;
        }
        if is_tool_headline(line) {
            self.hide_tool_preview = true;
            return None;
        }
        if line.trim_start().starts_with("Todo list (") {
            self.hide_plan_rows = true;
            return None;
        }
        if is_harness_notice(line) {
            return None;
        }
        Some(line.to_owned())
    }

    fn partial_might_be_hidden(&self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        if self.hide_tool_preview {
            let trimmed = text.trim_start_matches([' ', '\t']);
            if trimmed.is_empty()
                || "  │".starts_with(text)
                || text.starts_with("  │")
                || text.starts_with('│')
                || trimmed.starts_with('│')
            {
                return true;
            }
        }
        let trimmed = text.trim_start();
        if trimmed.starts_with('⚙') || "⚙".starts_with(trimmed) {
            return true;
        }
        if "Todo list (".starts_with(trimmed) || trimmed.starts_with("Todo list (") {
            return true;
        }
        if self.hide_plan_rows
            && trimmed.chars().next().is_some_and(|c| c.is_ascii_digit())
            && trimmed.len() < 24
        {
            return true;
        }
        if "[subagent #".starts_with(trimmed) || trimmed.starts_with("[subagent #") {
            return true;
        }
        if let Some(rest) = trimmed.strip_prefix('[')
            && !rest.contains(']')
            && text.len() < 240
            && notice_prefix_possible(rest)
        {
            return true;
        }
        false
    }
}

fn is_tool_headline(line: &str) -> bool {
    line.trim_start().starts_with('⚙')
}

fn is_tool_preview(line: &str) -> bool {
    line.trim_start().starts_with('│')
}

fn is_plan_row(line: &str) -> bool {
    let Some((index, rest)) = line.trim().split_once(". ") else {
        return false;
    };
    !index.is_empty()
        && index.chars().all(|c| c.is_ascii_digit())
        && (rest.starts_with("[x]") || rest.starts_with("[ ]") || rest.starts_with("[▶]"))
}

fn is_harness_notice(line: &str) -> bool {
    let line = line.trim();
    if line.starts_with("[subagent #") {
        return true;
    }
    let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return false;
    };
    notice_prefix_possible(inner)
        && NOTICE_PREFIXES
            .iter()
            .any(|prefix| inner.starts_with(prefix))
}

const NOTICE_PREFIXES: &[&str] = &[
    "TODO review:",
    "delivery check:",
    "context limit reached",
    "provider server error",
    "Collecting unfinished",
    "background agents",
    "background command",
    "Goal stopped:",
    "Goal finished:",
    "Goal round ",
    "Hit iteration cap",
    "Goal token budget",
    "Review:",
    "no goal to resume",
];

fn notice_prefix_possible(rest: &str) -> bool {
    NOTICE_PREFIXES
        .iter()
        .any(|prefix| prefix.starts_with(rest) || rest.starts_with(prefix))
}

/// Assistant text with tool headlines, previews, and harness status lines removed.
pub fn visible_reply(text: &str) -> String {
    let mut activity = Activity::default();
    let mut out = activity.filter_reply(text);
    out.push_str(&activity.finish_reply_filter());
    out
}
fn parse_plan(text: &str) -> Option<Vec<PlanItemView>> {
    let (_, rest) = text.rsplit_once("Todo list (")?;
    let (header, body) = rest.split_once('\n')?;
    let total: usize = header
        .split_once('/')?
        .1
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    if !(1..=64).contains(&total) {
        return None;
    }
    let mut items = Vec::new();
    for line in body.split_inclusive('\n').take(total) {
        if !line.ends_with('\n') {
            return None;
        }
        let (_, item) = line.trim().split_once(". ")?;
        let (mark, step) = item.split_once(']')?;
        let status = match mark {
            "[x" => PlanItemStatus::Completed,
            "[▶" => PlanItemStatus::InProgress,
            "[ " => PlanItemStatus::Pending,
            _ => return None,
        };
        if step.trim().is_empty() {
            return None;
        }
        items.push(PlanItemView {
            step: step.trim().into(),
            status,
        });
    }
    (items.len() == total && items.iter().any(|i| i.status != PlanItemStatus::Completed))
        .then_some(items)
}
pub fn duration_label(value: Duration) -> String {
    let seconds = value.as_secs();
    if seconds >= 3600 {
        format!(
            "{}h {:02}m {:02}s",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else if seconds >= 60 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}
pub fn timestamp_label(ms: u64) -> String {
    let seconds = ms / 1000 % 86400;
    format!(
        "{:02}:{:02}:{:02} UTC",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Session;
    use modu_protocol::{Event, PlanItemStatus, UsageView};

    #[test]
    fn model_busy_rejection_can_be_retried_but_unknown_failures_stay_guarded() {
        assert!(!model_error_is_uncertain(
            "session is busy — wait before changing models",
            false
        ));
        assert!(model_error_is_uncertain(
            "session is busy — wait before changing models",
            true
        ));
        assert!(model_error_is_uncertain(
            "could not write models.json",
            false
        ));
        assert!(model_error_is_uncertain(
            "unrelated provider failure",
            false
        ));
    }

    #[test]
    fn model_button_reports_pending_without_claiming_a_successful_switch() {
        assert_eq!(
            model_button_label(true, "old-model", true),
            "正在切换… · old-model"
        );
        assert_eq!(model_button_label(true, "new-model", false), "new-model");
        assert_eq!(model_button_label(false, "old-model", true), "本地演示");
    }

    #[test]
    fn model_delete_errors_name_the_next_step() {
        assert!(
            model_delete_error("`gpt` is active — switch to another model before deleting it")
                .contains("切换")
        );
        assert!(
            model_delete_error("a session is busy — stop it before deleting models")
                .contains("停止")
        );
        assert!(model_delete_error("no saved model called `ghost`").contains("没有找到"));
        assert!(
            !model_delete_error("could not write /Users/secret/models.json").contains("secret")
        );
    }

    #[test]
    fn failed_restore_detach_releases_only_local_loading_state() {
        let mut s = Session::new("restore", Some(7));
        s.history.restoring = true;
        s.history.loading = true;
        s.history.pending = Some(usize::MAX);
        assert!(!s.removable());
        s.detach();
        assert!(!s.history_writable());
        assert!(!s.history.restoring && !s.history.loading && s.history.pending.is_none());
        assert!(s.close_local());
    }

    #[test]
    fn state_is_bounded_session_scoped_and_plan_confirmation_authoritative() {
        let mut s = Session::new("task", Some(7));
        s.begin("run".into());
        assert!(!s.apply(Event::Delta {
            session: 8,
            text: "[subagent #900 started]\n".into()
        }));
        assert!(s.activity.agents.is_empty());
        for id in 0..100 {
            s.apply(Event::Delta {
                session: 7,
                text: format!("[subagent #{id} started]\n"),
            });
        }
        assert_eq!(s.activity.agents.len(), 64);
        assert!(s.activity.overflowed);
        s.apply(Event::Delta {
            session: 7,
            text: "[subagent #0 failed | 99 tokens]\n".into(),
        });
        assert_eq!(s.activity.agents[0].state, AgentState::Failed);
        assert_eq!(s.activity.agents[0].tokens, 99);
        s.apply(Event::PlanState {
            session: 7,
            items: vec![PlanItemView {
                step: "done".into(),
                status: PlanItemStatus::Completed,
            }],
        });
        s.apply(Event::Delta {
            session: 7,
            text: "normal answer".into(),
        });
        assert_eq!(s.plan[0].status, PlanItemStatus::Completed);
        s.apply(Event::TurnComplete {
            session: 7,
            usage: UsageView::default(),
        });
        assert_eq!(s.activity.agents[1].state, AgentState::Unknown);
        assert!(!s.activity.needs_tick());
    }

    #[test]
    fn real_turn_events_freeze_elapsed_and_preserve_nonfatal_work() {
        let mut s = Session::new("task", Some(7));
        s.begin("hello".into());
        assert!(s.activity.started_at_ms.is_some());
        assert!(s.activity.needs_tick());
        s.apply(Event::Error {
            session: 7,
            message: "nonfatal".into(),
            fatal: false,
        });
        assert!(s.activity.needs_tick());
        s.apply(Event::TurnComplete {
            session: 7,
            usage: UsageView {
                prompt_tokens: 12,
                completion_tokens: 4,
                ..Default::default()
            },
        });
        let elapsed = s.activity.elapsed();
        assert!(!s.activity.needs_tick());
        assert_eq!(s.activity.elapsed(), elapsed);
        assert_eq!(s.activity.usage.unwrap().completion_tokens, 4);
        assert!(s.activity.finished_at_ms.is_some());
    }

    #[test]
    fn subagent_wire_is_removed_from_parent_and_terminal_states_are_real() {
        let mut s = Session::new("task", Some(7));
        s.begin("run".into());
        for text in [
            "[subagent #9 started d2 p3 | verify]\n",
            "\u{1e}SA9\u{1f}reading file",
            "[subagent #9 usage | 21 tokens]\n",
            "[subagent #9 finished | 22 tokens this turn]\n",
        ] {
            s.apply(Event::Delta {
                session: 7,
                text: text.into(),
            });
        }
        let child = &s.activity.agents[0];
        assert_eq!(child.id, 9);
        assert_eq!(child.parent, Some(3));
        assert_eq!(child.state, AgentState::Done);
        assert_eq!(child.tokens, 22);
        assert!(
            !s.transcript
                .messages
                .back()
                .unwrap()
                .text
                .contains("reading file")
        );
        s.apply(Event::Delta {
            session: 7,
            text: "[subagent #10 started | other]\n".into(),
        });
        s.apply(Event::Interrupted { session: 7 });
        assert_eq!(s.activity.agents[1].state, AgentState::Interrupted);
        assert_eq!(s.activity.outcome, Some(Outcome::Interrupted));
    }

    #[test]
    fn failed_disconnect_and_split_plan_are_not_fabricated_completion() {
        let mut s = Session::new("task", Some(7));
        s.begin("run".into());
        s.apply(Event::Delta {
            session: 7,
            text: "Todo list (0/2 done)\n1. [▶] read\n2. [".into(),
        });
        assert!(s.plan.is_empty());
        s.apply(Event::Delta {
            session: 7,
            text: " ] test\n".into(),
        });
        assert_eq!(s.plan.len(), 2);
        assert_eq!(s.plan[0].status, PlanItemStatus::InProgress);
        s.apply(Event::Delta {
            session: 7,
            text: "Todo list (2/2 done)\n1. [x] read\n2. [x] test\n".into(),
        });
        assert_eq!(s.plan[0].status, PlanItemStatus::InProgress);
        s.apply(Event::TurnFailed {
            session: 7,
            message: "failed".into(),
        });
        assert_eq!(s.activity.outcome, Some(Outcome::Failed));
        s.begin("again".into());
        s.apply(Event::Delta {
            session: 7,
            text: "[subagent #1 started | test]\n".into(),
        });
        s.detach();
        assert_eq!(s.activity.outcome, Some(Outcome::Disconnected));
        assert_eq!(s.activity.agents[0].state, AgentState::Unknown);
    }

    #[test]
    fn tool_traces_stay_out_of_the_reply_and_context_can_leave_zero() {
        let mut s = Session::new("task", Some(7));
        s.apply(Event::ContextUsage {
            session: 7,
            used_tokens: 0,
            window: 1_000_000,
        });
        s.begin("看一下".into());
        for text in [
            "我先看目录。",
            "\n⚙ Ba",
            "sh(ls)\n  │ secret.md\n  │ … 2 lines total\n",
            "目录里有说明。\n",
            "\n[TODO review: 核对回复与未完成清单（仅一次）]\n",
            "结论写在这里。",
        ] {
            s.apply(Event::Delta {
                session: 7,
                text: text.into(),
            });
        }
        s.apply(Event::ContextUsage {
            session: 7,
            used_tokens: 96_685,
            window: 1_000_000,
        });
        s.apply(Event::TurnComplete {
            session: 7,
            usage: UsageView {
                prompt_tokens: 96_685,
                completion_tokens: 3020,
                ..Default::default()
            },
        });
        let text = &s.transcript.messages[1].text;
        assert!(text.contains("我先看目录。"), "{text}");
        assert!(text.contains("目录里有说明。"), "{text}");
        assert!(text.contains("结论写在这里。"), "{text}");
        assert!(!text.contains('⚙'), "{text}");
        assert!(!text.contains("Bash"), "{text}");
        assert!(!text.contains('│'), "{text}");
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("TODO review"), "{text}");
        assert_eq!(s.activity.context, Some((96_685, 1_000_000)));
    }
}
