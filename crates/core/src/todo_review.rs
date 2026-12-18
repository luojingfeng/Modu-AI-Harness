use crate::Plan;

/// Marker emitted by the dedicated TODO reviewer.
pub const TODO_REVIEW_MARKER: &str = "TODO_STATUS:";

/// Prefix for reviewer and automatic-repair turns kept in the audit log but hidden from the
/// conversational transcript. They are harness messages, not messages written by the user.
pub const TODO_REVIEW_INTERNAL_PREFIX: &str = "[TODO review gate — internal]";

/// Verdict from the completion reviewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TodoReviewVerdict {
    Complete,
    Incomplete,
    Blocked,
    Failed,
}

impl TodoReviewVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Incomplete => "incomplete",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
        }
    }
}

impl std::fmt::Display for TodoReviewVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Check both execution coverage and directly verifiable delivery claims.
pub fn todo_review_instruction(plan: &Plan) -> String {
    format!(
        "{TODO_REVIEW_INTERNAL_PREFIX}\n\
         You are the dedicated TODO completion reviewer for this session.\n\
         Review the entire session transcript available to you: the original user requirements,\n\
         assistant messages, tool calls and results, command output, and the latest final response.\n\
         Do not use tools and do not perform work in this review pass.\n\n\
         Current TODO candidate:\n{render}\n\
         Check whether each current TODO item was actually executed, using concrete evidence.\n\
         The displayed status is bookkeeping, not execution evidence: an unchecked item may\n\
         already be finished. Return complete only if both the original requested outcomes and every applicable item are evidenced, even when a status\n\
         was left in_progress; never infer completion from the assistant's final wording alone.\n\
         Also check the explicit original requirements against observable delivery: requested output paths\n\
         must exist at those exact paths; reported test counts must match the actual test output;\n\
         data-derived numerical claims must agree with independent input or command evidence.\n\
         A bare requested output filename means the workspace root. An allowed subdirectory does not satisfy that root path.\n\
         For a stated total with component amounts, recompute the sum of any listed components\n\
         and compare it to the stated total; flag a mismatch as TODO_CORRECTION on the deliverable\n\
         item. When a TODO explicitly requires independent calculation, require a separate command result derived from original inputs;\n\
         the report's own prose or numbers are not that evidence. Flag a missing required calculation\n\
         as TODO_MISSING on the calculation item, even if the report was written.\n\
         Do not invent acceptance criteria, require new tasks, or silently treat model-authored assertions\n\
         as independent proof. Known expected test failures are acceptable when accurately reported.\n\
         In an isolated child checkout, the host creates patch artifact IDs only after the child settles.\n\
         Check the child's requested file paths and Write/Read/Verify evidence; do not require a\n\
         host-created artifact ID in the child's own final answer. The parent receives those IDs\n\
         in the Task or RunWorkflow receipt after settlement.\n\
         Actual tool execution with a returned warning, error, timeout, or failure counts as executed.\n\
         Execution evidence is not proof that the requested outcome was achieved: a failed parser does not complete calculation or workbook delivery.\n\
         Compare against the original request even if TODO wording was changed to attempted checks; do not accept replacing required deliverables with a blocker report.\n\
         A candidate inventory, blank draft, or validation of its structure does not complete a request for actual calculated results.\n\
         A later assistant-authored plan or summary cannot narrow user requirements; only an explicit user change can do that.\n\
         Completed analysis, written conclusions, or generated content also count without tool calls.\n\
         An actual check that identifies missing drawings, inputs, or an external blocker counts too.\n\
         Preserve and disclose risks and unresolved results; never require re-execution to clear them.\n\
         A checked box, intention, or unsupported claim alone is not execution. For a compound item,\n\
         identify only the specific unexecuted part; protect all already executed parts.\n\
         Use incomplete only for a definite skipped action, missing requested artifact, or a factual\n\
         contradiction with available evidence. Uncertain history or missing\n\
         evidence is blocked, not an instruction to repeat work.\n\n\
         Output one verdict line using exactly one of these forms:\n\
         {TODO_REVIEW_MARKER} complete\n\
         {TODO_REVIEW_MARKER} incomplete\n\
         {TODO_REVIEW_MARKER} blocked - execution coverage cannot be determined\n\
         {TODO_REVIEW_MARKER} failed - review itself failed\n\
         For incomplete, append one line per definite omission or correction using the 1-based TODO number:\n\
         TODO_MISSING: 2 - specific action never executed and evidence that it was skipped\n\
         TODO_CORRECTION: 2 - requested deliverable path or factual claim that contradicts evidence\n\
         Do not put already executed expected failures in TODO_MISSING or TODO_CORRECTION.\n",
        render = plan.render()
    )
}

/// Prompt the executor to repair what the review found.
pub fn todo_repair_instruction(
    plan: &Plan,
    verdict: TodoReviewVerdict,
    review_text: &str,
    attempt: u32,
) -> String {
    // A reviewer may be verbose. Keep the automatic repair message bounded so a bad review
    // cannot consume the whole context window or echo an untrusted transcript indefinitely.
    let report: String = review_text.chars().take(4_000).collect();
    format!(
        "{TODO_REVIEW_INTERNAL_PREFIX}\n\
         The dedicated TODO review found `{verdict}`. This is automatic repair attempt {attempt}.\n\
         Continue executing ONLY the explicit TODO_MISSING omissions or TODO_CORRECTION defects below.\n\
         Do not repeat already executed items or executed parts of a compound item.\n\
         Warnings, errors, timeouts, failures, and identified missing inputs count as execution;\n\
         retain their disclosures. A failed attempt does not satisfy an unmet requested outcome; keep the affected items unfinished.\n\
         For a correction, inspect the actual independent inputs or command result, then amend only\n\
         the affected requested deliverable. Do not validate a generated claim against itself.\n\
         Do not expand this pass into additional requirements from skills.\n\
         This is the only follow-up execution pass. A new completion claim requires one final review\n\
         before delivery. Execute the specified work and disclose unresolved results; do not replace original outcomes with attempt-only TODO wording.\n\
         Current TODO list:\n{render}\n\
         Reviewer report:\n{report}\n\n\
         Execute only the specified omissions or corrections and update the TODO list accurately. Before declaring complete,\n\
         self-audit execution coverage and corrected claims. Do not mark an\n\
         item complete just because you intend to do it; actually do it first.",
        render = plan.render(),
        report = if report.trim().is_empty() {
            "(The reviewer returned no usable details; inspect every item yourself.)"
        } else {
            &report
        },
    )
}

/// Only validated, item-addressed omissions or factual corrections authorize repair.
/// Return sanitized lines, never forward unrelated reviewer prose as repair instructions.
pub fn todo_missing_actions(text: &str, plan: &Plan) -> Option<String> {
    if parse_todo_review(text) != Some(TodoReviewVerdict::Incomplete) {
        return None;
    }
    let mut missing = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(rest) = line
            .strip_prefix("TODO_MISSING:")
            .or_else(|| line.strip_prefix("TODO_CORRECTION:"))
        {
            let (number, action) = rest.split_once(" - ")?;
            let index = number.trim().parse::<usize>().ok()?;
            if index == 0 || index > plan.items().len() || action.trim().is_empty() {
                return None;
            }
            missing.push(line);
        }
    }
    (!missing.is_empty()).then(|| missing.join("\n"))
}

/// Parse the explicit reviewer marker. Natural-language claims without the marker are not enough.
pub fn parse_todo_review(text: &str) -> Option<TodoReviewVerdict> {
    let mut verdict = None;
    for line in text.lines() {
        let upper = line.trim().to_ascii_uppercase();
        let Some(rest) = upper.strip_prefix(TODO_REVIEW_MARKER) else {
            continue;
        };
        if verdict.is_some() {
            return None;
        }
        verdict = match rest.split_whitespace().next()? {
            "COMPLETE" => Some(TodoReviewVerdict::Complete),
            "INCOMPLETE" => Some(TodoReviewVerdict::Incomplete),
            "BLOCKED" => Some(TodoReviewVerdict::Blocked),
            "FAILED" => Some(TodoReviewVerdict::Failed),
            _ => None,
        };
        verdict?;
    }
    verdict
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Plan, PlanItem, PlanStatus};

    fn plan() -> Plan {
        Plan::validate(vec![
            PlanItem {
                step: "inspect the implementation".into(),
                status: PlanStatus::Completed,
            },
            PlanItem {
                step: "run the regression tests".into(),
                status: PlanStatus::Completed,
            },
        ])
        .unwrap()
    }

    #[test]
    fn review_instruction_contains_the_full_candidate_plan_and_strict_marker() {
        let prompt = todo_review_instruction(&plan());
        assert!(
            prompt.contains("1. [x] inspect the implementation"),
            "{prompt}"
        );
        assert!(
            prompt.contains("2. [x] run the regression tests"),
            "{prompt}"
        );
        assert!(prompt.contains(TODO_REVIEW_MARKER), "{prompt}");
        assert!(
            prompt.to_ascii_lowercase().contains("concrete evidence"),
            "{prompt}"
        );
        assert!(
            prompt.contains("host creates patch artifact IDs only after"),
            "{prompt}"
        );
        assert!(prompt.contains("A bare requested output filename means the workspace root"));
        assert!(prompt.contains("An allowed subdirectory does not satisfy that root path"));
    }

    #[test]
    fn only_explicit_in_range_omissions_allow_repair() {
        let p = plan();
        assert_eq!(
            todo_missing_actions(
                "TODO_STATUS: incomplete\nQuality concern\nTODO_MISSING: 2 - second input never inspected",
                &p
            ),
            Some("TODO_MISSING: 2 - second input never inspected".into())
        );
        assert_eq!(
            todo_missing_actions(
                "TODO_STATUS: incomplete\nTODO_CORRECTION: 2 - reported test count contradicts the actual runner output",
                &p
            ),
            Some(
                "TODO_CORRECTION: 2 - reported test count contradicts the actual runner output"
                    .into()
            )
        );
        for report in [
            "TODO_STATUS: incomplete - warnings remain",
            "TODO_STATUS: blocked\nTODO_MISSING: 1 - unknown",
            "TODO_STATUS: incomplete\nTODO_MISSING: 0 - skipped",
            "TODO_STATUS: incomplete\nTODO_MISSING: 3 - skipped",
            "TODO_STATUS: incomplete\nTODO_MISSING: 1 - ",
            "TODO_STATUS: complete\nTODO_STATUS: incomplete\nTODO_MISSING: 1 - skipped",
        ] {
            assert_eq!(todo_missing_actions(report, &p), None, "{report}");
        }
    }

    #[test]
    fn review_checks_explicit_deliverables_and_independent_numeric_evidence() {
        let prompt = todo_review_instruction(&plan());
        assert!(prompt.contains("requested output paths"));
        assert!(prompt.contains("test counts"));
        assert!(prompt.contains("recompute the sum of any listed components"));
        assert!(prompt.contains("separate command result derived from original inputs"));
        assert!(prompt.contains("TODO_CORRECTION:"));
        assert!(prompt.contains("expected test failures"));
    }

    #[test]
    fn coverage_contract_accepts_executed_risks_and_protects_executed_parts() {
        let review = todo_review_instruction(&plan());
        assert!(review.contains("warning, error, timeout, or failure counts as executed"));
        assert!(review.contains("Completed analysis, written conclusions"));
        assert!(review.contains("Uncertain history or missing"));
        let repair = todo_repair_instruction(
            &plan(),
            TodoReviewVerdict::Incomplete,
            "TODO_MISSING: 2 - second input never inspected",
            1,
        );
        assert!(repair.contains("Do not repeat already executed items"));
        assert!(repair.contains("ONLY the explicit TODO_MISSING omissions"));
    }

    #[test]
    fn parser_accepts_only_explicit_todo_status_marker() {
        assert_eq!(
            parse_todo_review("I checked it.\nTODO_STATUS: complete"),
            Some(TodoReviewVerdict::Complete)
        );
        assert_eq!(
            parse_todo_review("TODO_STATUS: incomplete - missing test"),
            Some(TodoReviewVerdict::Incomplete)
        );
        assert_eq!(parse_todo_review("looks complete"), None);
        assert_eq!(parse_todo_review("TODO_STATUS: maybe"), None);
    }

    #[test]
    fn repair_instruction_requires_execution_and_self_audit() {
        let prompt = todo_repair_instruction(
            &plan(),
            TodoReviewVerdict::Incomplete,
            "Missing evidence that the tests were actually run.",
            2,
        );
        let lower = prompt.to_ascii_lowercase();
        assert!(lower.contains("continue executing"), "{prompt}");
        assert!(lower.contains("before declaring complete"), "{prompt}");
        assert!(prompt.contains("Missing evidence"), "{prompt}");
        assert!(prompt.contains("attempt 2"), "{prompt}");
    }
}
