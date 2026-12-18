//! Standing user-directive extraction and premature-stop continuation detection.
//!
//! # Why this exists
//!
//! In long agentic sessions, users frequently issue standing execution mandates
//! such as *"后续不需要我授权，只要返回结论有建议的下一步就自动执行"* or
//! *"don't ask for confirmation, keep executing next steps until done"*.
//!
//! Two failure modes routinely break those mandates:
//! 1. **Directive decay**: after many tool turns or context compaction, the
//!    user's standing policy gets buried under tool output or dropped by a
//!    lossy summary.
//! 2. **Premature stop with unexecuted next steps**: the model fabricates an
//!    artificial "session length / time's up" stop, writes a section titled
//!    `### 自动继续的下一步（无需再确认）` listing concrete local actions, and
//!    emits zero tool calls.
//!
//! This module stays pure (zero I/O deps) so both the core runtime and unit
//! tests can deterministically track standing user mandates and detect
//! premature stops without false-triggering on legitimate completions or
//! genuine external blockers.

use crate::goal_loop::GOAL_INTERNAL_PREFIX;
use crate::prompt::fnv1a;
use crate::todo_review::TODO_REVIEW_INTERNAL_PREFIX;
use crate::turn::{Block, Role, Turn};

/// Prefix for harness-generated auto-continuation prompts kept in history for
/// auditability and model context, but hidden from user-facing transcript replay.
pub const AUTO_CONTINUE_INTERNAL_PREFIX: &str = "[auto-continue — internal]";

/// Default maximum consecutive auto-continuations per user request.
pub const DEFAULT_MAX_AUTO_CONTINUES: u32 = 8;

/// Maximum recoveries for an unfulfilled immediate-action announcement when the
/// user has not explicitly enabled standing auto-continue.
pub const MAX_ANNOUNCEMENT_RECOVERIES: u32 = 2;

const MAX_PINNED_MANDATES: usize = 8;
const MAX_MANDATE_CHARS: usize = 220;

/// A recorded standing user instruction / constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingDirective {
    pub text: String,
    pub turn_seq: u32,
}

/// Tracks standing execution mandates and key constraints from real user turns.
///
/// Rebuilt on session resume and preserved across context compaction so long
/// runs never forget explicit user authorizations or hard constraints.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UserDirectiveTracker {
    auto_continue_next_steps: Option<StandingDirective>,
    pinned_mandates: Vec<StandingDirective>,
    turn_seq: u32,
}

impl UserDirectiveTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe a turn from the session stream. Only real user messages affect
    /// standing directives; assistant replies and internal harness turns are ignored.
    pub fn record(&mut self, turn: &Turn) {
        if turn.role() != Role::User {
            return;
        }
        let mut combined = String::new();
        for block in turn.blocks() {
            let Block::Text(text) = block else { continue };
            let trimmed = text.trim();
            if trimmed.is_empty() || is_internal_user_text(trimmed) {
                continue;
            }
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(trimmed);
        }
        if combined.is_empty() {
            return;
        }
        self.turn_seq = self.turn_seq.saturating_add(1);
        let seq = self.turn_seq;

        // Evaluate explicit revocation before activation so phrases like
        // "不要自动执行下一步" cleanly turn auto-continue OFF.
        if mentions_auto_continue_revoke(&combined) {
            self.auto_continue_next_steps = None;
        } else if mentions_auto_continue_enable(&combined) {
            self.auto_continue_next_steps = Some(StandingDirective {
                text: truncate_chars(&combined, MAX_MANDATE_CHARS),
                turn_seq: seq,
            });
        }

        if is_standing_mandate(&combined) {
            let snippet = truncate_chars(&combined, MAX_MANDATE_CHARS);
            if self
                .pinned_mandates
                .last()
                .is_none_or(|prev| prev.text != snippet)
            {
                self.pinned_mandates.push(StandingDirective {
                    text: snippet,
                    turn_seq: seq,
                });
                if self.pinned_mandates.len() > MAX_PINNED_MANDATES {
                    let drop_n = self.pinned_mandates.len() - MAX_PINNED_MANDATES;
                    self.pinned_mandates.drain(..drop_n);
                }
            }
        }
    }

    /// Whether the user has an active standing authorization to automatically
    /// execute suggested next steps without pausing for confirmation.
    pub fn auto_continue_active(&self) -> bool {
        self.auto_continue_next_steps.is_some()
    }

    /// Verbatim user quote that enabled standing auto-continue, if active.
    pub fn auto_continue_quote(&self) -> Option<&str> {
        self.auto_continue_next_steps
            .as_ref()
            .map(|d| d.text.as_str())
    }

    pub fn pinned_mandates(&self) -> &[StandingDirective] {
        &self.pinned_mandates
    }

    /// Render a compact reminder block for compaction preservation and
    /// auto-continuation nudges. Returns `None` when no standing directives exist.
    pub fn render_reminder(&self) -> Option<String> {
        if self.auto_continue_next_steps.is_none() && self.pinned_mandates.is_empty() {
            return None;
        }
        let mut out = String::from("<active_user_directives>\n");
        if let Some(auto) = &self.auto_continue_next_steps {
            out.push_str(&format!(
                "- STANDING AUTO-EXECUTION ACTIVE: \"{}\"\n  (Do NOT stop to ask for confirmation or list unexecuted next steps when local tools can execute them now.)\n",
                auto.text
            ));
        }
        for mandate in &self.pinned_mandates {
            if self
                .auto_continue_next_steps
                .as_ref()
                .is_some_and(|a| a.text == mandate.text)
            {
                continue;
            }
            out.push_str(&format!(
                "- Standing user constraint: \"{}\"\n",
                mandate.text
            ));
        }
        out.push_str("</active_user_directives>");
        Some(out)
    }
}

/// Classification of a premature stop detected on a tool-less assistant reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrematureStopKind {
    /// Standing auto-continue is active, and the assistant stopped while listing
    /// executable next steps or deferring work to a future round.
    UnexecutedNextSteps { excerpt: String, fingerprint: u64 },
    /// Even without standing auto-continue, the assistant announced an immediate
    /// action it is about to execute right now, yet emitted zero tool calls.
    UnfulfilledActionAnnouncement { excerpt: String, fingerprint: u64 },
}

impl PrematureStopKind {
    pub fn fingerprint(&self) -> u64 {
        match self {
            Self::UnexecutedNextSteps { fingerprint, .. }
            | Self::UnfulfilledActionAnnouncement { fingerprint, .. } => *fingerprint,
        }
    }

    pub fn excerpt(&self) -> &str {
        match self {
            Self::UnexecutedNextSteps { excerpt, .. }
            | Self::UnfulfilledActionAnnouncement { excerpt, .. } => excerpt,
        }
    }
}

/// Inspect the completed text of a tool-less assistant turn and decide whether
/// the model stopped prematurely instead of invoking tools.
pub fn detect_premature_stop(
    reply_text: &str,
    auto_continue_active: bool,
) -> Option<PrematureStopKind> {
    let prose = strip_code_fences(reply_text);
    let trimmed = prose.trim();
    if trimmed.is_empty() {
        return None;
    }

    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }

    // 1. Standing auto-continue mode: catch explicit "next steps" sections or
    //    deferred-execution promises when no external human blocker stops tools.
    if auto_continue_active
        && let Some(excerpt) = extract_unexecuted_next_steps(&lines)
        && !is_blocked_on_external_input(&excerpt)
        && !is_whole_reply_externally_blocked(&lines)
    {
        let fp = fnv1a(normalize_for_fingerprint(&excerpt).as_bytes());
        return Some(PrematureStopKind::UnexecutedNextSteps {
            excerpt,
            fingerprint: fp,
        });
    }

    // 2. Universal recovery: catch the classic LLM premature-EOS bug where the
    //    final sentence explicitly announces an immediate local tool action
    //    ("我现在开始执行…", "Let me now run…") and then emits zero tool calls.
    if let Some(excerpt) = detect_unfulfilled_announcement(&lines)
        && !is_blocked_on_external_input(&excerpt)
    {
        let fp = fnv1a(normalize_for_fingerprint(&excerpt).as_bytes());
        return Some(PrematureStopKind::UnfulfilledActionAnnouncement {
            excerpt,
            fingerprint: fp,
        });
    }

    None
}

/// Build the internal continuation prompt appended when a premature stop is caught.
pub fn build_auto_continue_nudge(
    kind: &PrematureStopKind,
    directives: &UserDirectiveTracker,
    attempt: u32,
    max_attempts: u32,
) -> String {
    let mut out = format!(
        "{AUTO_CONTINUE_INTERNAL_PREFIX}\n\
         Automatic continuation ({attempt}/{max_attempts}).\n"
    );
    if let Some(reminder) = directives.render_reminder() {
        out.push_str(&reminder);
        out.push('\n');
    }
    match kind {
        PrematureStopKind::UnexecutedNextSteps { excerpt, .. } => {
            out.push_str(
                "Your previous response stopped without tool calls while still proposing concrete next steps:\n",
            );
            out.push_str(excerpt);
            out.push_str(
                "\n\nExecute those next steps IMMEDIATELY using tools now. \
                 Do NOT stop because of perceived session length or say \"I will proceed next round\", \
                 and do NOT ask for confirmation. \
                 Only finish when the requested objective/targets are verified complete with no remaining executable next steps, \
                 or when a genuine external blocker (missing credentials, disconnected hardware, or an ambiguous business decision that tools cannot resolve) makes further execution impossible — in that case state only the exact blocker.",
            );
        }
        PrematureStopKind::UnfulfilledActionAnnouncement { excerpt, .. } => {
            out.push_str(
                "Your previous response announced an immediate action without issuing any tool calls:\n",
            );
            out.push_str(excerpt);
            out.push_str(
                "\n\nIssue the actual tool call(s) now to perform that action instead of stopping with an announcement.",
            );
        }
    }
    out
}

fn is_internal_user_text(text: &str) -> bool {
    [
        TODO_REVIEW_INTERNAL_PREFIX,
        GOAL_INTERNAL_PREFIX,
        AUTO_CONTINUE_INTERNAL_PREFIX,
        "[answer cut off",
        "[Background task",
        "[Completion review:",
        "[Context compaction]",
        "Continue executing the original goal using the available tools.",
        "Review whether the current goal is met.\nGoal:",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
}

fn mentions_auto_continue_revoke(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let zh_revoke = [
        "别自动执行",
        "不要自动执行",
        "停止自动执行",
        "取消自动执行",
        "关闭自动执行",
        "不要自动继续",
        "别自动继续",
        "停止自动继续",
        "每步都问我",
        "每步问我",
        "每步确认",
        "先需要我确认",
        "需要我授权后再",
        "先停一下",
        "先暂停",
        "暂停自动",
    ];
    let en_revoke = [
        "stop auto-execut",
        "stop auto execut",
        "disable auto-continue",
        "disable auto continue",
        "don't auto-execute",
        "do not auto-execute",
        "ask before proceeding",
        "ask me before each step",
        "wait for my confirmation",
        "pause before next step",
    ];
    zh_revoke.iter().any(|p| text.contains(p)) || en_revoke.iter().any(|p| lower.contains(p))
}

fn mentions_auto_continue_enable(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();

    // Direct standalone phrases (both Chinese and English).
    let direct_zh = [
        "自动执行下一步",
        "自动继续执行",
        "自动推进下一步",
        "一直做到完成",
        "不要停下来问我",
        "不用问我直接执行",
        "无需确认直接执行",
        "无需再确认",
        "不需要我授权",
        "不用我授权",
        "无需我授权",
        "全权授权",
    ];
    let direct_en = [
        "auto-execute next step",
        "auto execute next step",
        "execute next steps automatically",
        "execute the next step automatically",
        "continue automatically without asking",
        "proceed automatically without asking",
        "don't ask for confirmation",
        "do not ask for confirmation",
        "don't stop until",
        "do not stop until",
        "keep going automatically",
    ];

    if direct_zh.iter().any(|p| text.contains(p)) || direct_en.iter().any(|p| lower.contains(p)) {
        // Guard: "不需要我授权" alone could appear in a question like "这步需要我授权吗";
        // require an action/continuation intent when matched only via authorization phrasing.
        let has_action = [
            "自动执行",
            "自动继续",
            "直接执行",
            "继续执行",
            "一直做",
            "全部做完",
            "下一步",
            "不要停",
            "auto",
            "execute",
            "continue",
            "proceed",
            "keep going",
            "until",
        ]
        .iter()
        .any(|p| text.contains(p) || lower.contains(p));
        if has_action {
            return true;
        }
    }

    // Compositional match: (standing/next-step cue) + (auto/direct execution cue).
    // Handles colloquial inputs and typos such as
    // "后续不需要我授权 至少返回结论有建议的下一步  就自动执行".
    let has_next_cue = [
        "下一步",
        "后续",
        "建议",
        "未完成",
        "next step",
        "follow-up",
        "remaining",
    ]
    .iter()
    .any(|p| text.contains(p) || lower.contains(p));
    let has_auto_cue = [
        "自动执行",
        "自动继续",
        "自动推进",
        "直接执行",
        "直接继续",
        "不要停",
        "不用等我",
        "不用问我",
        "无需确认",
        "不需要确认",
        "automatically",
        "auto-execute",
        "without asking",
        "without confirmation",
    ]
    .iter()
    .any(|p| text.contains(p) || lower.contains(p));

    has_next_cue && has_auto_cue
}

fn is_standing_mandate(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let zh = [
        "后续",
        "以后",
        "一律",
        "不要改动",
        "不要修改",
        "禁止",
        "务必",
        "必须",
        "不需要我授权",
        "自动执行",
    ];
    let en = [
        "from now on",
        "always ",
        "never ",
        "do not modify",
        "don't modify",
        "must ",
        "automatically",
    ];
    zh.iter().any(|p| text.contains(p)) || en.iter().any(|p| lower.contains(p))
}

fn strip_code_fences(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn is_next_step_heading_or_cue(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let clean = line
        .trim_start_matches('#')
        .trim_start_matches(['*', '-', '•', ' ']);
    let clean_lower = clean.to_ascii_lowercase();

    // Strong headings / explicit deferred-next-step statements.
    let strong_zh = [
        "建议的下一步",
        "自动继续的下一步",
        "下一步建议",
        "下一步动作",
        "下一步计划",
        "下一步（",
        "下一步(",
        "下一步：",
        "下一步:",
        "后续建议",
        "后续步骤",
        "后续动作",
        "待执行的下一步",
        "剩余下一步",
        "下轮继续",
        "下一轮继续",
        "下一轮将",
        "是否需要我继续",
        "是否继续执行",
        "需要我继续",
        "如需继续",
        "如果你同意",
        "如确认后",
    ];
    let strong_en = [
        "next steps",
        "next step:",
        "recommended next",
        "suggested next",
        "follow-up steps",
        "remaining steps",
        "proceed next round",
        "will proceed next",
        "i'll proceed next",
        "would you like me to continue",
        "shall i continue",
        "should i proceed",
        "let me know if you want me to",
    ];
    if strong_zh.iter().any(|p| line.contains(p)) || strong_en.iter().any(|p| lower.contains(p)) {
        return true;
    }

    // Markdown heading whose title contains "下一步" or "后续" (excluding past tense "已执行下一步").
    let is_heading = line.starts_with('#')
        || (line.starts_with("**")
            && (line.ends_with("**") || line.ends_with("：**") || line.ends_with(":**")));
    if is_heading {
        let past_tense = clean.contains("已完成")
            || clean.contains("已自动执行")
            || clean.contains("已执行")
            || clean_lower.contains("completed")
            || clean_lower.contains("executed");
        if !past_tense
            && (clean.contains("下一步")
                || clean.contains("后续")
                || clean_lower.contains("next step")
                || clean_lower.contains("follow-up"))
        {
            return true;
        }
    }
    false
}

fn is_list_item(line: &str) -> bool {
    if line.starts_with("- ") || line.starts_with("* ") || line.starts_with("• ") {
        return true;
    }
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i > 0
        && i < bytes.len()
        && (bytes[i] == b'.' || bytes[i] == b')' || line[i..].starts_with('、'))
}

fn extract_unexecuted_next_steps(lines: &[&str]) -> Option<String> {
    // Search from the end backwards so an earlier heading like "已自动执行本轮建议的下一步"
    // does not overshadow the actual unexecuted "自动继续的下一步" section near the end.
    for idx in (0..lines.len()).rev() {
        let line = lines[idx];
        // Skip past-tense report headers like "## 已自动执行本轮建议的下一步"
        if line.contains("已自动执行")
            || line.contains("已执行本轮")
            || line.contains("已按建议完成")
        {
            continue;
        }
        if is_next_step_heading_or_cue(line) {
            let mut block = vec![line];
            for &next in lines.iter().skip(idx + 1).take(8) {
                if next.starts_with('#') {
                    break;
                }
                if is_list_item(next) || block.len() < 4 {
                    block.push(next);
                } else {
                    break;
                }
            }
            let joined = block.join("\n");
            return Some(truncate_chars(&joined, 600));
        }
    }
    None
}

fn detect_unfulfilled_announcement(lines: &[&str]) -> Option<String> {
    let tail_start = lines.len().saturating_sub(3);
    for &line in &lines[tail_start..] {
        if line.ends_with('?') || line.ends_with('？') {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        let zh_announce = [
            "接下来我立即",
            "接下来我将立即",
            "接下来我将直接",
            "我现在开始执行",
            "我现在立即",
            "现在开始执行",
            "立即开始执行",
            "下面我将直接",
            "马上开始执行",
            "现在去修改",
            "现在去执行",
        ];
        let en_announce = [
            "let me now ",
            "i will now run",
            "i'll now run",
            "i will now edit",
            "i'll now edit",
            "i will now execute",
            "i'll now execute",
            "proceeding to execute",
            "starting execution now",
            "executing the next step now",
        ];
        if zh_announce.iter().any(|p| line.contains(p))
            || en_announce.iter().any(|p| lower.contains(p))
        {
            return Some(truncate_chars(line, 300));
        }
    }
    None
}

fn is_blocked_on_external_input(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let blockers_zh = [
        "请插入",
        "请连接",
        "请登录",
        "请提供",
        "需要你提供",
        "需要您提供",
        "请给出",
        "请告知",
        "请选择",
        "缺少凭据",
        "缺少api",
        "缺少 api",
        "缺少密钥",
        "需要人工",
        "无法自行获取",
    ];
    let blockers_en = [
        "please provide",
        "please log in",
        "please sign in",
        "please connect",
        "missing credentials",
        "missing api key",
        "requires your input",
        "waiting for your input",
        "which option do you prefer",
        "cannot proceed without your",
    ];
    blockers_zh.iter().any(|p| text.contains(p)) || blockers_en.iter().any(|p| lower.contains(p))
}

fn is_whole_reply_externally_blocked(lines: &[&str]) -> bool {
    // Only treat the whole reply as externally blocked if the trailing conclusion
    // explicitly reports an unresolvable external blocker and asks the user to intervene.
    let tail = lines[lines.len().saturating_sub(4)..].join("\n");
    is_blocked_on_external_input(&tail)
}

fn normalize_for_fingerprint(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_xian_session_directive_enables_auto_continue_and_catches_premature_stop() {
        let mut tracker = UserDirectiveTracker::new();
        tracker.record(&Turn::user(
            "后续不需要我授权 至少返回结论有建议的下一步  就自动执行",
        ));
        assert!(tracker.auto_continue_active());
        assert!(
            tracker
                .auto_continue_quote()
                .unwrap()
                .contains("不需要我授权")
        );

        // Actual final assistant text from session-1797128633364-76549-3.jsonl line 3820:
        let reply = "\
## 已自动执行本轮建议的下一步（视图白名单、块内非闭合构件、线块去重）

| 构件 | 数量 | 重量 t | 清单 | 偏差 |
|---|---|---|---|---|
| 钢梁 | 805 | 366.24 | ≈1,900 | −81% |
| **合计** | **1,484** | **1,747.94** | **4,236.40** | **41.3%** |

### 自动继续的下一步（无需再确认）

1. 大块拆解：对上弦/下弦视图的 INSERT 块做“块内多段线展开”，按长度/方向聚类成弦杆与腹杆，逐条取截面；
2. 檩条/系杆分流：按图层（SS-PURLIN vs SS-BEAM）与长度阈值分类；
3. 标注半径扩大 + 构件表补号后重跑，目标覆盖 ≥90%。";

        let detected = detect_premature_stop(reply, tracker.auto_continue_active())
            .expect("must catch unexecuted next steps");
        assert!(matches!(
            detected,
            PrematureStopKind::UnexecutedNextSteps { .. }
        ));
        assert!(detected.excerpt().contains("大块拆解"));
        assert!(!detected.excerpt().contains("已自动执行本轮"));

        let nudge = build_auto_continue_nudge(&detected, &tracker, 1, 8);
        assert!(nudge.starts_with(AUTO_CONTINUE_INTERNAL_PREFIX));
        assert!(nudge.contains("不需要我授权"));
        assert!(nudge.contains("大块拆解"));
    }

    #[test]
    fn revocation_turns_off_standing_auto_continue() {
        let mut tracker = UserDirectiveTracker::new();
        tracker.record(&Turn::user("后续有建议的下一步就自动执行，不用问我"));
        assert!(tracker.auto_continue_active());

        tracker.record(&Turn::user("先停一下，别自动执行了，每步确认"));
        assert!(!tracker.auto_continue_active());
    }

    #[test]
    fn clean_final_answer_without_next_steps_does_not_trigger() {
        let reply = "\
## 全部建模与算量已完成

- 钢柱：1,129.6 t（偏差 +0.4%）
- 钢梁：1,892.0 t（偏差 −0.4%）
- 所有交付文件已写入 `model_steel.ifc` 与 `算量汇总.xlsx`。";
        assert!(detect_premature_stop(reply, true).is_none());
    }

    #[test]
    fn external_blocker_does_not_loop_auto_continue() {
        let reply = "\
### 下一步

1. 请插入移动硬盘后我才能读取 `/Volumes/backup` 里的招标清单文件。";
        assert!(detect_premature_stop(reply, true).is_none());
    }

    #[test]
    fn code_fence_mentioning_next_steps_does_not_false_trigger() {
        let reply = "\
已更新文档模板：
```markdown
### Next steps
1. Run cargo test
```
修改已完成并通过校验。";
        assert!(detect_premature_stop(reply, true).is_none());
    }

    #[test]
    fn unfulfilled_immediate_action_announcement_is_caught_even_without_standing_directive() {
        let reply = "定位到了问题所在，我现在开始执行修复并重跑测试。";
        let detected = detect_premature_stop(reply, false)
            .expect("must catch immediate announcement with zero tool calls");
        assert!(matches!(
            detected,
            PrematureStopKind::UnfulfilledActionAnnouncement { .. }
        ));
    }

    #[test]
    fn internal_turns_never_alter_user_directives() {
        let mut tracker = UserDirectiveTracker::new();
        tracker.record(&Turn::user(format!(
            "{AUTO_CONTINUE_INTERNAL_PREFIX}\nAutomatic continuation"
        )));
        tracker.record(&Turn::user(format!(
            "{TODO_REVIEW_INTERNAL_PREFIX}\n后续自动执行下一步"
        )));
        assert!(!tracker.auto_continue_active());
        assert!(tracker.pinned_mandates().is_empty());
    }
}
