//! Todo list.
//!
//! # Why "at most one in progress" is a hard constraint, not a hint
//!
//! With several unfinished items open, the model has **no basis** for picking
//! the next one — the list degrades from "plan" to "decoration". So this is a
//! refusal, not a warning, and the reason must **say how to fix it**: a bare
//! "no" makes the model retry as-is and burn a whole turn in a dead loop
//! (same lesson as `permission.rs`).
//!
//! # Why there is an item cap
//!
//! The list is copied back into the model's context on every update, so its
//! size is token cost. Hundreds of items steadily eat the window, and that
//! granularity is no longer a plan.

use std::fmt;
use std::fmt::Write as _;

/// Status of a list item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
}

impl PlanStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PlanStatus::Pending => "pending",
            PlanStatus::InProgress => "in_progress",
            PlanStatus::Completed => "completed",
        }
    }

    /// Parse a status name from the model. Unknown returns `None`; the caller
    /// errors — silently falling back to `Pending` turns "I thought I marked it
    /// done" into a silent lie.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(PlanStatus::Pending),
            "in_progress" | "inprogress" | "doing" => Some(PlanStatus::InProgress),
            "completed" | "done" => Some(PlanStatus::Completed),
            _ => None,
        }
    }

    /// Terminal mark.
    pub fn mark(self) -> &'static str {
        match self {
            PlanStatus::Pending => "[ ]",
            PlanStatus::InProgress => "[▶]",
            PlanStatus::Completed => "[x]",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanItem {
    pub step: String,
    pub status: PlanStatus,
}

/// Max items a list may hold.
pub const MAX_PLAN_ITEMS: usize = 50;

/// Why validation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    Empty,
    TooManyItems(usize),
    BlankStep(usize),
    MultipleInProgress(Vec<usize>),
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlanError::Empty => write!(
                f,
                "Plan cannot be empty: at least one item. A list with no steps is not a plan."
            ),
            PlanError::TooManyItems(n) => write!(
                f,
                "Plan has {n} items, over the cap of {MAX_PLAN_ITEMS}. Merge into coarser steps — \
                 the list is copied back into context on every update, and hundreds of items will eat the window."
            ),
            PlanError::BlankStep(i) => write!(
                f,
                "Item {} has an empty step. Every item must say **what to do**.",
                i + 1
            ),
            PlanError::MultipleInProgress(idx) => {
                let n: Vec<String> = idx.iter().map(|i| (i + 1).to_string()).collect();
                write!(
                    f,
                    "{} items marked in_progress (items {}). At most one may be in progress: \
                     with several unfinished items there is no basis for picking the next one. \
                     Set the rest back to pending and keep only the item you are **doing right now**.",
                    idx.len(),
                    n.join(", ")
                )
            }
        }
    }
}

impl std::error::Error for PlanError {}

/// A todo list.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    items: Vec<PlanItem>,
}

impl Plan {
    /// Validate and construct.
    pub fn validate(items: Vec<PlanItem>) -> Result<Self, PlanError> {
        if items.is_empty() {
            return Err(PlanError::Empty);
        }
        if items.len() > MAX_PLAN_ITEMS {
            return Err(PlanError::TooManyItems(items.len()));
        }
        if let Some(i) = items.iter().position(|it| it.step.trim().is_empty()) {
            return Err(PlanError::BlankStep(i));
        }
        let in_progress: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.status == PlanStatus::InProgress)
            .map(|(i, _)| i)
            .collect();
        if in_progress.len() > 1 {
            return Err(PlanError::MultipleInProgress(in_progress));
        }
        Ok(Self { items })
    }

    pub fn items(&self) -> &[PlanItem] {
        &self.items
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The current in-progress item, or `None`.
    pub fn current(&self) -> Option<&PlanItem> {
        self.items
            .iter()
            .find(|it| it.status == PlanStatus::InProgress)
    }

    /// `(done, total)`.
    pub fn progress(&self) -> (usize, usize) {
        let done = self
            .items
            .iter()
            .filter(|it| it.status == PlanStatus::Completed)
            .count();
        (done, self.items.len())
    }

    /// All complete.
    pub fn is_complete(&self) -> bool {
        !self.items.is_empty()
            && self
                .items
                .iter()
                .all(|it| it.status == PlanStatus::Completed)
    }

    /// Render a human-readable list.
    ///
    /// This text is both a **tool result** (the model confirms it edited correctly)
    /// and **progress for a person**, so both needs apply: status marks are
    /// glanceable, steps stay as written.
    pub fn render(&self) -> String {
        let (done, total) = self.progress();
        let mut out = format!("Todo list ({done}/{total} done)\n");
        for (i, item) in self.items.iter().enumerate() {
            let _ = writeln!(out, "  {}. {} {}", i + 1, item.status.mark(), item.step);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(s: &str, st: PlanStatus) -> PlanItem {
        PlanItem {
            step: s.into(),
            status: st,
        }
    }

    #[test]
    fn a_normal_plan_is_accepted() {
        let p = Plan::validate(vec![
            step("probe the code", PlanStatus::Completed),
            step("change the handler", PlanStatus::InProgress),
            step("add tests", PlanStatus::Pending),
        ])
        .unwrap();
        assert_eq!(p.progress(), (1, 3));
        assert_eq!(p.current().unwrap().step, "change the handler");
        assert!(!p.is_complete());
    }

    #[test]
    fn two_items_in_progress_are_refused_with_actionable_advice() {
        // Watershed for whether the list can be used as a "plan": with two items
        // open, the model has no basis for picking the next one
        let err = Plan::validate(vec![
            step("A", PlanStatus::InProgress),
            step("B", PlanStatus::InProgress),
        ])
        .unwrap_err();

        assert_eq!(err, PlanError::MultipleInProgress(vec![0, 1]));
        let msg = err.to_string();
        // A bare "no" makes the model retry as-is and burn a whole turn in a dead loop
        assert!(msg.contains("items 1, 2"), "must name which items: {msg}");
        assert!(msg.contains("pending"), "must say how to fix: {msg}");
    }

    #[test]
    fn an_empty_plan_is_refused() {
        assert_eq!(Plan::validate(vec![]).unwrap_err(), PlanError::Empty);
    }

    #[test]
    fn a_blank_step_is_refused_and_names_the_position() {
        let err = Plan::validate(vec![
            step("A", PlanStatus::Pending),
            step("   ", PlanStatus::Pending),
        ])
        .unwrap_err();
        assert_eq!(err, PlanError::BlankStep(1));
        assert!(err.to_string().contains("Item 2"), "{err}");
    }

    #[test]
    fn an_oversized_plan_is_refused_before_it_eats_the_window() {
        let items: Vec<PlanItem> = (0..MAX_PLAN_ITEMS + 1)
            .map(|i| step(&format!("step {i}"), PlanStatus::Pending))
            .collect();
        assert_eq!(
            Plan::validate(items).unwrap_err(),
            PlanError::TooManyItems(MAX_PLAN_ITEMS + 1)
        );
    }

    #[test]
    fn exactly_the_limit_is_still_accepted() {
        // The boundary itself must pass, or the cap is an off-by-one
        let items: Vec<PlanItem> = (0..MAX_PLAN_ITEMS)
            .map(|i| step(&format!("step {i}"), PlanStatus::Pending))
            .collect();
        assert!(Plan::validate(items).is_ok());
    }

    #[test]
    fn status_names_parse_the_documented_spellings() {
        assert_eq!(PlanStatus::parse("pending"), Some(PlanStatus::Pending));
        assert_eq!(
            PlanStatus::parse("In_Progress"),
            Some(PlanStatus::InProgress)
        );
        assert_eq!(PlanStatus::parse("done"), Some(PlanStatus::Completed));
        // Unknown stays unknown — silently falling back to pending turns
        // "I thought I marked it done" into a silent lie
        assert_eq!(PlanStatus::parse("差不多完成了"), None);
    }

    #[test]
    fn the_rendered_plan_shows_progress_and_every_step() {
        let p = Plan::validate(vec![
            step("probe", PlanStatus::Completed),
            step("change code", PlanStatus::InProgress),
            step("add tests", PlanStatus::Pending),
        ])
        .unwrap();
        let text = p.render();
        assert!(text.contains("1/3 done"), "{text}");
        assert!(text.contains("[x] probe"), "{text}");
        assert!(text.contains("[▶] change code"), "{text}");
        assert!(text.contains("[ ] add tests"), "{text}");
    }

    #[test]
    fn an_all_completed_plan_reports_complete() {
        let p = Plan::validate(vec![step("A", PlanStatus::Completed)]).unwrap();
        assert!(p.is_complete());
        assert_eq!(p.progress(), (1, 1));
        assert!(p.current().is_none());
    }

    #[test]
    fn a_plan_with_no_in_progress_item_is_fine() {
        // Not started yet, or just finished everything — both are legal
        let p = Plan::validate(vec![step("A", PlanStatus::Pending)]).unwrap();
        assert!(p.current().is_none());
        assert!(!p.is_complete());
    }
}
