//! Long-task loop: goal-driven multi-phase execution.
//!
//! # Difference from [`crate::agent`]
//!
//! `agent::AgentLoop` covers model↔tool round-trips **inside one user request**;
//! this module covers **cross-turn** goal progress — decompose, execute, review,
//! decompose again, until the goal is met or a stop condition fires.
//!
//! # Stop gates, off by default
//!
//! The danger of a long task is "looks busy, makes no progress", and one gate
//! cannot catch every shape of it: an iteration cap cannot catch a stuck
//! iteration, a total timeout cannot catch fast idle spinning. So the budget
//! carries **iteration cap, total timeout, per-iteration timeout** — but every
//! one of them defaults to **off** ([`LoopBudget`]'s fields are `Option`s).
//!
//! Off is the deliberate default: a gate that fires mid-work hands back a
//! half-finished goal, and the user asked for long runs not to be cut off. The
//! gates stay available for a caller that wants a fuse; *something* must still
//! stop a loop, and that something is review ([`ReviewVerdict`]) or the user's
//! interrupt.
//!
//! # Terminal state comes from review
//!
//! The executor cannot declare success — that would be the examinee grading
//! themselves. The [`ReviewVerdict`] from review is the only source of a terminal state.

use std::time::Duration;

/// Phase the loop is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalPhase {
    /// Goal received, not yet decomposed.
    Received,
    /// Todo list generated.
    TodoGenerated,
    /// Todos executed; waiting for review.
    TodoExecuted,
    /// Reviewed; waiting to continue or finish.
    Reviewed,
    /// Terminated.
    Finished(StopKind),
}

/// Why it stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopKind {
    /// Review judged complete.
    Complete,
    /// Review judged blocked.
    Blocked,
    /// Review judged failed.
    Failed,
    /// User cancelled.
    Cancelled,
    /// Hit the iteration cap — usually spinning in place.
    MaxIterations,
    /// Over the total time limit.
    Timeout,
    /// Goal budget (tokens or time) exhausted.
    ///
    /// Unlike `Timeout`: timeout is the loop's own gate; budget exhaustion
    /// comes from [`crate::Goal`] accounting — that one needs a human to add budget.
    BudgetLimited,
}

impl StopKind {
    /// Whether this counts as a successful finish.
    pub fn is_success(self) -> bool {
        matches!(self, StopKind::Complete)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            StopKind::Complete => "complete",
            StopKind::Blocked => "blocked",
            StopKind::Failed => "failed",
            StopKind::Cancelled => "cancelled",
            StopKind::MaxIterations => "max_iterations",
            StopKind::Timeout => "timeout",
            StopKind::BudgetLimited => "budget_limited",
        }
    }
}

/// Review verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewVerdict {
    /// Goal met.
    Complete,
    /// Not yet; another round is needed.
    Incomplete,
    /// Blocked on an external condition.
    Blocked,
    /// Cannot be completed.
    Failed,
}

/// Time and iteration limits for the loop. Every limit is optional; `None` means
/// "no limit", and that is the default for all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopBudget {
    /// Minimum iterations. Stops review from declaring complete too early.
    ///
    /// A floor rather than a ceiling, so it is not optional: it is what keeps
    /// "review says done" from ending a goal before any work happened.
    pub min_iterations: u32,
    /// Maximum iterations. `None` = run until review or the user stops it.
    pub max_iterations: Option<u32>,
    /// Total time limit for the whole goal. `None` = no limit.
    pub timeout: Option<Duration>,
    /// Time limit for one iteration. `None` = no limit.
    pub iteration_timeout: Option<Duration>,
}

impl Default for LoopBudget {
    fn default() -> Self {
        Self {
            min_iterations: 1,
            max_iterations: None,
            timeout: None,
            iteration_timeout: None,
        }
    }
}

/// Long-task loop state machine.
#[derive(Debug, Clone)]
pub struct GoalLoop {
    phase: GoalPhase,
    budget: LoopBudget,
    /// Completed iteration count.
    iterations: u32,
}

impl GoalLoop {
    pub fn new(budget: LoopBudget) -> Self {
        Self {
            phase: GoalPhase::Received,
            budget,
            iterations: 0,
        }
    }

    /// Resume from a completed iteration count.
    ///
    /// Phase is treated as [`GoalPhase::Reviewed`]: the previous review already
    /// passed; the next move is [`Self::begin_iteration`]. An interrupt in the
    /// middle of execute or review does not count as complete, so that round
    /// runs again — safer than pretending it ran.
    pub fn resume(budget: LoopBudget, iterations: u32) -> Self {
        Self {
            phase: GoalPhase::Reviewed,
            budget,
            iterations,
        }
    }

    pub fn phase(&self) -> GoalPhase {
        self.phase
    }

    pub fn iterations(&self) -> u32 {
        self.iterations
    }

    pub fn budget(&self) -> LoopBudget {
        self.budget
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.phase, GoalPhase::Finished(_))
    }

    /// Start an iteration: generate todos.
    ///
    /// Call [`Self::check_timeouts`] first.
    pub fn begin_iteration(&mut self) -> Result<(), LoopError> {
        if self.is_finished() {
            return Err(LoopError::Finished);
        }
        if self
            .budget
            .max_iterations
            .is_some_and(|max| self.iterations >= max)
        {
            self.finish(StopKind::MaxIterations);
            return Err(LoopError::MaxIterations);
        }
        self.phase = GoalPhase::TodoGenerated;
        Ok(())
    }

    /// Todos have finished executing.
    pub fn mark_executed(&mut self) -> Result<(), LoopError> {
        if self.phase != GoalPhase::TodoGenerated {
            return Err(LoopError::WrongPhase {
                expected: "todo_generated",
                actual: self.phase,
            });
        }
        self.phase = GoalPhase::TodoExecuted;
        Ok(())
    }

    /// Submit a review verdict. This is the **only** entry that can produce a terminal state.
    ///
    /// Returns the current phase: `Finished` means the loop has stopped.
    pub fn review(&mut self, verdict: ReviewVerdict) -> GoalPhase {
        if self.is_finished() {
            return self.phase;
        }
        self.phase = GoalPhase::Reviewed;
        self.iterations = self.iterations.saturating_add(1);

        match verdict {
            ReviewVerdict::Complete => {
                // Refuse to finish before the minimum: review declaring complete too early is a common failure
                if self.iterations < self.budget.min_iterations {
                    self.phase = GoalPhase::Reviewed;
                    return self.phase;
                }
                self.finish(StopKind::Complete)
            }
            ReviewVerdict::Blocked => self.finish(StopKind::Blocked),
            ReviewVerdict::Failed => self.finish(StopKind::Failed),
            ReviewVerdict::Incomplete => {
                if self
                    .budget
                    .max_iterations
                    .is_some_and(|max| self.iterations >= max)
                {
                    return self.finish(StopKind::MaxIterations);
                }
                // Back to "ready to generate" for the next round
                self.phase = GoalPhase::Reviewed;
                self.phase
            }
        }
    }

    /// External cancel.
    pub fn cancel(&mut self) -> GoalPhase {
        self.finish(StopKind::Cancelled)
    }

    /// Check time gates. `total` is since the goal started; `iteration` is since this round started.
    ///
    /// Time is injected by the caller, not read from a clock — that keeps the
    /// logic testable and avoids sampling the system clock on the hot path.
    pub fn check_timeouts(&mut self, total: Duration, iteration: Duration) -> Option<StopKind> {
        if self.is_finished() {
            return None;
        }
        if self.budget.timeout.is_some_and(|limit| total >= limit) {
            self.finish(StopKind::Timeout);
            return Some(StopKind::Timeout);
        }
        if self
            .budget
            .iteration_timeout
            .is_some_and(|limit| iteration >= limit)
        {
            self.finish(StopKind::Timeout);
            return Some(StopKind::Timeout);
        }
        None
    }

    fn finish(&mut self, kind: StopKind) -> GoalPhase {
        self.phase = GoalPhase::Finished(kind);
        self.phase
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopError {
    Finished,
    MaxIterations,
    WrongPhase {
        expected: &'static str,
        actual: GoalPhase,
    },
}

impl std::fmt::Display for LoopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoopError::Finished => write!(f, "Loop has finished"),
            LoopError::MaxIterations => write!(f, "Iteration cap reached"),
            LoopError::WrongPhase { expected, actual } => {
                write!(f, "Wrong phase: expected {expected}, current {actual:?}")
            }
        }
    }
}

impl std::error::Error for LoopError {}

/// First line of every user-role turn the goal loop writes on the user's
/// behalf: the execution nudges, the review instruction, a rotation seed.
///
/// The model needs those turns; the user never typed them. Replay drops turns
/// starting with this, so a reconnect does not show them as the user's own
/// messages (it used to: two invented `›` rows per round).
pub const GOAL_INTERNAL_PREFIX: &str = "[goal loop — internal]";

/// First line of the turn that starts a goal. Its second line is the command
/// the user typed (`/goal …`, `/research …`); replay shows only that line.
pub const GOAL_START_PREFIX: &str = "[goal loop — start]";

/// Marker the model must emit during review.
///
/// Fixed marker, not free-form: the verdict is **control-flow input**; a parse
/// failure makes loop behavior unpredictable. Prefer requiring the format over
/// guessing natural-language intent.
pub const VERDICT_MARKER: &str = "GOAL_STATUS:";

/// Generate the review instruction.
pub fn review_instruction(objective: &str) -> String {
    format!(
        "{GOAL_INTERNAL_PREFIX}\n\
         Review whether the current goal is met.\n\
         Goal: {objective}\n\n\
         Output exactly one verdict line, in one of these forms:\n\
         {VERDICT_MARKER} complete\n\
         {VERDICT_MARKER} incomplete - what is still needed\n\
         {VERDICT_MARKER} blocked - what is blocking\n\
         {VERDICT_MARKER} failed - why it cannot be completed\n\n\
         Criterion: write complete only if the goal is **fully achieved**. \
         Partial progress, or anything still needing verification, is incomplete. \
         Write blocked (not incomplete) if every remaining gap requires human confirmation, \
         stakeholder sign-off, credentials, or external input the agent cannot resolve on its own."
    )
}

/// Parse a review verdict from model output.
///
/// Case-insensitive; other text around the marker is allowed — the model often
/// explains first, then gives the verdict.
pub fn parse_verdict(text: &str) -> Option<ReviewVerdict> {
    parse_verdict_with_reason(text).map(|(v, _)| v)
}

/// The verdict and the reviewer's reason after it (`incomplete - <reason>`).
///
/// **The last verdict line wins.** Reviewers explain before they conclude, and
/// some restate the four allowed forms first; taking the first line would read
/// a restated `complete` as the verdict and finish a goal that is not done.
///
/// Markdown decoration is ignored: `**GOAL_STATUS: complete**`, a backticked
/// line, a quoted or bulleted one. Models format the line they were told to
/// emit; rejecting the decoration made three such rounds stop a finished goal
/// as "blocked: no verdict".
pub fn parse_verdict_with_reason(text: &str) -> Option<(ReviewVerdict, Option<String>)> {
    text.lines().rev().find_map(verdict_line)
}

fn undecorated(line: &str) -> &str {
    line.trim()
        .trim_start_matches(|c: char| {
            matches!(c, '*' | '`' | '_' | '>' | '#' | '-' | '•') || c.is_whitespace()
        })
        .trim_end_matches(|c: char| matches!(c, '*' | '`' | '_') || c.is_whitespace())
}

fn verdict_line(line: &str) -> Option<(ReviewVerdict, Option<String>)> {
    let line = undecorated(line);
    let head = line.get(..VERDICT_MARKER.len())?;
    if !head.eq_ignore_ascii_case(VERDICT_MARKER) {
        return None;
    }
    let rest = line[VERDICT_MARKER.len()..]
        .trim_start_matches(|c: char| matches!(c, '*' | '`' | '_') || c.is_whitespace());
    let word: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase();
    let verdict = match word.as_str() {
        "COMPLETE" => ReviewVerdict::Complete,
        "INCOMPLETE" => ReviewVerdict::Incomplete,
        "BLOCKED" => ReviewVerdict::Blocked,
        "FAILED" => ReviewVerdict::Failed,
        _ => return None,
    };
    let after = rest[word.len()..]
        .trim_start_matches(|c: char| matches!(c, '*' | '`' | '_') || c.is_whitespace());
    let reason = after
        .strip_prefix(['-', '—', ':', '–'])
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(|r| {
            const MAX_REASON_CHARS: usize = 2_000;
            let mut chars = r.chars();
            let head: String = chars.by_ref().take(MAX_REASON_CHARS).collect();
            if chars.next().is_some() {
                format!("{head}… (truncated)")
            } else {
                head
            }
        });
    Some((verdict, reason))
}

/// Whether two review reasons ask for the same thing.
///
/// Character-bigram overlap rather than equality: a reviewer that keeps asking
/// for the same missing piece rarely words it identically twice. Works for
/// Chinese and English alike, which word splitting would not.
pub fn reasons_similar(a: &str, b: &str) -> bool {
    fn grams(s: &str) -> std::collections::HashSet<(char, char)> {
        let chars: Vec<char> = s
            .chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect();
        chars.windows(2).map(|w| (w[0], w[1])).collect()
    }
    let (ga, gb) = (grams(a), grams(b));
    if ga.is_empty() || gb.is_empty() {
        return ga.is_empty() && gb.is_empty();
    }
    // Overlap against the shorter reason: a reviewer that asks for the same
    // thing and adds a clause is still asking for the same thing.
    let shared = ga.intersection(&gb).count() as f64;
    shared / ga.len().min(gb.len()) as f64 >= 0.6
}

/// Worker-session rotation threshold (fraction of the context window).
///
/// Default: 62.5%.
/// On long tasks **rotating the worker session is cheaper than compacting**:
/// compact costs an LLM call and loses information; a clean worker is just
/// handing the task context again.
pub const WORKER_ROTATE_THRESHOLD: f64 = 0.625;

/// Whether the worker session should rotate.
pub fn should_rotate_worker(context_used: u64, context_window: u64) -> bool {
    if context_window == 0 {
        return false;
    }
    context_used as f64 / context_window as f64 >= WORKER_ROTATE_THRESHOLD
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loop_with(max_iter: u32) -> GoalLoop {
        GoalLoop::new(LoopBudget {
            max_iterations: Some(max_iter),
            ..Default::default()
        })
    }

    #[test]
    fn starts_received_and_unfinished() {
        let l = loop_with(10);
        assert_eq!(l.phase(), GoalPhase::Received);
        assert!(!l.is_finished());
        assert_eq!(l.iterations(), 0);
    }

    #[test]
    fn happy_path_reaches_complete() {
        let mut l = loop_with(10);
        l.begin_iteration().unwrap();
        assert_eq!(l.phase(), GoalPhase::TodoGenerated);
        l.mark_executed().unwrap();
        assert_eq!(l.phase(), GoalPhase::TodoExecuted);

        let phase = l.review(ReviewVerdict::Complete);
        assert_eq!(phase, GoalPhase::Finished(StopKind::Complete));
        assert!(l.is_finished());
        assert_eq!(l.iterations(), 1);
    }

    #[test]
    fn incomplete_verdict_loops_back_for_another_round() {
        let mut l = loop_with(10);
        l.begin_iteration().unwrap();
        l.mark_executed().unwrap();
        l.review(ReviewVerdict::Incomplete);
        assert!(!l.is_finished(), "incomplete must not stop");

        // Can start the next round
        l.begin_iteration().unwrap();
        l.mark_executed().unwrap();
        let phase = l.review(ReviewVerdict::Complete);
        assert_eq!(phase, GoalPhase::Finished(StopKind::Complete));
        assert_eq!(l.iterations(), 2);
    }

    #[test]
    fn iteration_limit_stops_a_loop_that_never_finishes() {
        // The important test: when review keeps saying "not done", someone must stop it
        let mut l = loop_with(3);
        for _ in 0..10 {
            if l.begin_iteration().is_err() {
                break;
            }
            l.mark_executed().unwrap();
            l.review(ReviewVerdict::Incomplete);
            if l.is_finished() {
                break;
            }
        }
        assert!(l.is_finished());
        assert_eq!(l.phase(), GoalPhase::Finished(StopKind::MaxIterations));
        assert!(l.iterations() <= 3);
    }

    #[test]
    fn blocked_and_failed_are_terminal() {
        for (verdict, expected) in [
            (ReviewVerdict::Blocked, StopKind::Blocked),
            (ReviewVerdict::Failed, StopKind::Failed),
        ] {
            let mut l = loop_with(10);
            l.begin_iteration().unwrap();
            l.mark_executed().unwrap();
            assert_eq!(l.review(verdict), GoalPhase::Finished(expected));
            assert!(l.is_finished());
        }
    }

    #[test]
    fn cancellation_is_always_available() {
        let mut l = loop_with(10);
        l.begin_iteration().unwrap();
        assert_eq!(l.cancel(), GoalPhase::Finished(StopKind::Cancelled));
        assert!(l.is_finished());
    }

    #[test]
    fn the_default_budget_has_no_cap_and_no_deadline() {
        // 默认既不封顶也不计时：长目标一直跑到 review 判定完成、或用户取消。
        // 闸门仍然可以显式打开（上面的 timeout/cap 用例就是），只是默认不开。
        let budget = LoopBudget::default();
        assert_eq!(budget.max_iterations, None);
        assert_eq!(budget.timeout, None);
        assert_eq!(budget.iteration_timeout, None);

        let mut l = GoalLoop::new(budget);
        for _ in 0..1000 {
            l.begin_iteration().unwrap();
            l.mark_executed().unwrap();
            l.review(ReviewVerdict::Incomplete);
        }
        assert_eq!(l.iterations(), 1000);
        assert!(!l.is_finished());

        // 一年零一天、单轮一整天：都不构成停止条件
        assert_eq!(
            l.check_timeouts(
                Duration::from_secs(86_400 * 366),
                Duration::from_secs(86_400)
            ),
            None
        );
        assert!(!l.is_finished());
    }

    #[test]
    fn total_timeout_fires() {
        let mut l = GoalLoop::new(LoopBudget {
            timeout: Some(Duration::from_secs(100)),
            ..Default::default()
        });
        assert_eq!(
            l.check_timeouts(Duration::from_secs(99), Duration::ZERO),
            None
        );
        assert_eq!(
            l.check_timeouts(Duration::from_secs(100), Duration::ZERO),
            Some(StopKind::Timeout)
        );
        assert!(l.is_finished());
    }

    #[test]
    fn per_iteration_timeout_fires_independently() {
        // Total timeout cannot catch "one round stuck" — 3 hours vs 3 days is a different problem
        let mut l = GoalLoop::new(LoopBudget {
            timeout: Some(Duration::from_secs(1_000_000)),
            iteration_timeout: Some(Duration::from_secs(60)),
            ..Default::default()
        });
        assert_eq!(
            l.check_timeouts(Duration::from_secs(1), Duration::from_secs(60)),
            Some(StopKind::Timeout)
        );
    }

    #[test]
    fn timeout_checks_are_noops_after_finishing() {
        let mut l = loop_with(10);
        l.cancel();
        assert_eq!(
            l.check_timeouts(Duration::from_secs(999999), Duration::ZERO),
            None
        );
    }

    #[test]
    fn min_iterations_blocks_a_premature_complete() {
        // Review declaring complete too early is a common failure; the min-iteration gate catches it
        let mut l = GoalLoop::new(LoopBudget {
            min_iterations: 3,
            max_iterations: Some(10),
            ..Default::default()
        });
        for expected_iterations in 1..=2 {
            l.begin_iteration().unwrap();
            l.mark_executed().unwrap();
            let phase = l.review(ReviewVerdict::Complete);
            assert_ne!(
                phase,
                GoalPhase::Finished(StopKind::Complete),
                "round {expected_iterations} must not be allowed to finish (min 3)"
            );
            assert_eq!(l.iterations(), expected_iterations);
        }

        l.begin_iteration().unwrap();
        l.mark_executed().unwrap();
        assert_eq!(
            l.review(ReviewVerdict::Complete),
            GoalPhase::Finished(StopKind::Complete)
        );
    }

    #[test]
    fn wrong_phase_transitions_are_rejected() {
        let mut l = loop_with(10);
        // Mark executed before generating todos
        assert!(matches!(
            l.mark_executed(),
            Err(LoopError::WrongPhase { .. })
        ));
    }

    #[test]
    fn begin_iteration_after_finish_is_rejected() {
        let mut l = loop_with(10);
        l.cancel();
        assert_eq!(l.begin_iteration(), Err(LoopError::Finished));
    }

    #[test]
    fn review_after_finish_is_a_noop() {
        let mut l = loop_with(10);
        l.cancel();
        let before = l.iterations();
        assert_eq!(
            l.review(ReviewVerdict::Complete),
            GoalPhase::Finished(StopKind::Cancelled)
        );
        assert_eq!(l.iterations(), before, "must not count after terminal");
    }

    #[test]
    fn stop_kinds_report_success_correctly() {
        assert!(StopKind::Complete.is_success());
        for k in [
            StopKind::Blocked,
            StopKind::Failed,
            StopKind::Cancelled,
            StopKind::MaxIterations,
            StopKind::Timeout,
        ] {
            assert!(!k.is_success(), "{k:?} must not count as success");
        }
    }

    #[test]
    fn worker_rotation_triggers_at_the_threshold() {
        // 62.5%: rotate before 2/3, don't wait for bloat
        let window = 100_000;
        assert!(!should_rotate_worker(60_000, window));
        assert!(should_rotate_worker(62_500, window));
        assert!(should_rotate_worker(90_000, window));
    }

    #[test]
    fn parses_each_verdict_kind() {
        assert_eq!(
            parse_verdict("GOAL_STATUS: complete"),
            Some(ReviewVerdict::Complete)
        );
        assert_eq!(
            parse_verdict("GOAL_STATUS: incomplete - 还需要跑测试"),
            Some(ReviewVerdict::Incomplete)
        );
        assert_eq!(
            parse_verdict("GOAL_STATUS: blocked - 缺少 API key"),
            Some(ReviewVerdict::Blocked)
        );
        assert_eq!(
            parse_verdict("GOAL_STATUS: failed - 依赖不可用"),
            Some(ReviewVerdict::Failed)
        );
    }

    #[test]
    fn verdict_parsing_is_case_insensitive() {
        assert_eq!(
            parse_verdict("goal_status: COMPLETE"),
            Some(ReviewVerdict::Complete)
        );
        assert_eq!(
            parse_verdict("Goal_Status: Complete"),
            Some(ReviewVerdict::Complete)
        );
    }

    #[test]
    fn verdict_parsing_survives_surrounding_prose() {
        // The model often explains first, then gives the verdict
        let text = "我检查了所有测试。\n\n\
                    三个模块都已通过。\n\n\
                    GOAL_STATUS: complete";
        assert_eq!(parse_verdict(text), Some(ReviewVerdict::Complete));
    }

    #[test]
    fn verdict_parsing_handles_leading_whitespace() {
        assert_eq!(
            parse_verdict("    GOAL_STATUS: complete"),
            Some(ReviewVerdict::Complete)
        );
    }

    #[test]
    fn unparseable_output_yields_none() {
        // Prefer "cannot parse" over guessing — a wrong guess makes the loop decide wrongly
        assert_eq!(parse_verdict("我觉得差不多完成了"), None);
        assert_eq!(parse_verdict(""), None);
        assert_eq!(parse_verdict("GOAL_STATUS: 也许吧"), None);
    }

    #[test]
    fn review_instruction_contains_the_marker_and_the_objective() {
        let s = review_instruction("把所有测试跑通");
        assert!(s.contains(VERDICT_MARKER));
        assert!(s.contains("把所有测试跑通"));
        // Must state the criterion, or the model tends to declare complete too loosely
        assert!(s.contains("fully achieved"));
    }

    #[test]
    fn worker_rotation_handles_degenerate_window() {
        // Window 0 must not panic (div by zero) or mis-trigger
        assert!(!should_rotate_worker(100, 0));
        assert!(!should_rotate_worker(0, 100_000));
    }

    #[test]
    fn resume_continues_the_iteration_budget_instead_of_resetting_it() {
        let mut l = GoalLoop::resume(
            LoopBudget {
                max_iterations: Some(3),
                ..Default::default()
            },
            2,
        );
        assert_eq!(l.iterations(), 2);
        assert_eq!(l.phase(), GoalPhase::Reviewed);
        l.begin_iteration().unwrap();
        l.mark_executed().unwrap();
        l.review(ReviewVerdict::Incomplete);
        assert_eq!(l.phase(), GoalPhase::Finished(StopKind::MaxIterations));
    }

    #[test]
    fn resume_at_the_cap_refuses_another_iteration() {
        let mut l = GoalLoop::resume(
            LoopBudget {
                max_iterations: Some(2),
                ..Default::default()
            },
            2,
        );
        assert_eq!(l.begin_iteration(), Err(LoopError::MaxIterations));
        assert!(l.is_finished());
    }

    #[test]
    fn decorated_and_restated_verdicts_parse_to_the_final_one() {
        assert_eq!(
            parse_verdict("**GOAL_STATUS: complete**"),
            Some(ReviewVerdict::Complete)
        );
        assert_eq!(
            parse_verdict("`GOAL_STATUS: incomplete - run the tests`"),
            Some(ReviewVerdict::Incomplete)
        );
        assert_eq!(
            parse_verdict("> GOAL_STATUS: **blocked** — no API key"),
            Some(ReviewVerdict::Blocked)
        );
        assert_eq!(
            parse_verdict("- goal_status: Failed: impossible"),
            Some(ReviewVerdict::Failed)
        );
        // A reviewer restating the allowed forms before concluding.
        let text = "Allowed:\nGOAL_STATUS: complete\nGOAL_STATUS: incomplete - …\n\nThe tests still fail.\nGOAL_STATUS: incomplete - fix the failing test";
        assert_eq!(
            parse_verdict_with_reason(text),
            Some((
                ReviewVerdict::Incomplete,
                Some("fix the failing test".into())
            ))
        );
        assert_eq!(parse_verdict("GOAL_STATUS: completely unsure"), None);
        assert_eq!(
            parse_verdict("I would write GOAL_STATUS: complete later"),
            None
        );
    }

    #[test]
    fn similar_reasons_are_recognised_across_rewording() {
        assert!(reasons_similar(
            "还需要运行集成测试并确认通过",
            "需要运行集成测试，确认全部通过"
        ));
        assert!(reasons_similar(
            "write the remaining report section",
            "the remaining report section still needs writing"
        ));
        assert!(!reasons_similar(
            "write the report",
            "fix the failing parser test"
        ));
    }

    #[test]
    fn multi_item_review_reasons_over_300_chars_are_not_silently_chopped() {
        let long = "需完成：".to_string() + &"①核实具体问题；".repeat(60); // > 480 chars
        let line = format!("GOAL_STATUS: incomplete - {long}");
        let (verdict, reason) = parse_verdict_with_reason(&line).unwrap();
        assert_eq!(verdict, ReviewVerdict::Incomplete);
        assert_eq!(reason.as_deref(), Some(long.as_str()));

        let huge = "a".repeat(2_500);
        let (_, clipped) =
            parse_verdict_with_reason(&format!("GOAL_STATUS: incomplete - {huge}")).unwrap();
        let clipped = clipped.unwrap();
        assert!(clipped.ends_with("… (truncated)"), "{clipped}");
        assert!(clipped.chars().count() < 2_020);
    }
}
