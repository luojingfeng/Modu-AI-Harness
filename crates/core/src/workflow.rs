//! Legacy phase workflows and conversion to the dependency task graph.
//!
//! Phase barriers remain compatible, while `to_task_graph` permits a bounded
//! pool of reusable workers to execute all jobs without spending new identities.

use std::fmt;
use std::fmt::Write as _;

/// Max phases in one workflow.
pub const MAX_PHASES: usize = 8;

/// Max tasks in one phase.
pub const MAX_TASKS_PER_PHASE: usize = 32;

/// Max jobs in one workflow (workers can be reused between jobs).
pub const MAX_TOTAL_AGENTS: usize = 100;

/// Workflow size tier.
///
/// Workflow size is a **hint**, not a hard
/// cap; the constants above are what actually refuse. Default `Medium`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkflowSize {
    /// Fewer than 5 agents. Small tasks with a clear boundary.
    Small,
    /// Fewer than 10 agents.
    #[default]
    Medium,
    /// Fewer than 50 agents.
    Large,
    /// No hint; only [`MAX_TOTAL_AGENTS`] applies.
    Unrestricted,
}

impl WorkflowSize {
    /// Suggested agent cap for this tier.
    pub fn agent_hint(self) -> usize {
        match self {
            WorkflowSize::Small => 5,
            WorkflowSize::Medium => 10,
            WorkflowSize::Large => 50,
            WorkflowSize::Unrestricted => MAX_TOTAL_AGENTS,
        }
    }

    /// Parse from a config string. Unknown returns `None`; the caller errors —
    /// silently falling back to the default makes a typo look like "size is mysteriously wrong".
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "small" => Some(WorkflowSize::Small),
            "medium" | "mid" => Some(WorkflowSize::Medium),
            "large" => Some(WorkflowSize::Large),
            "unrestricted" | "none" | "off" => Some(WorkflowSize::Unrestricted),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            WorkflowSize::Small => "small",
            WorkflowSize::Medium => "medium",
            WorkflowSize::Large => "large",
            WorkflowSize::Unrestricted => "unrestricted",
        }
    }
}

/// One task to dispatch inside a phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowTask {
    /// Task description for the sub-agent. Must be self-contained — it cannot see the main conversation.
    pub prompt: String,
    /// Whether to inherit the parent's context. Default: no.
    pub inherit_context: bool,
    /// Whether this task gets its own git checkout.
    ///
    /// Tasks in a phase run **concurrently**, and several lanes often touch the
    /// same files ("add logging to these three modules"). Sharing one checkout,
    /// the later write silently overwrites the earlier — the easiest way to lose
    /// work in parallel orchestration — so this switch defaults off and must be
    /// turned on explicitly.
    pub isolation: bool,
}

/// One phase. Tasks inside a phase run **concurrently**; the next phase starts only after all finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phase {
    pub title: String,
    pub tasks: Vec<WorkflowTask>,
}

/// A workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workflow {
    name: String,
    phases: Vec<Phase>,
    /// Total agents this workflow will spawn.
    total_agents: usize,
}

/// Why validation failed.
///
/// Every variant **says how to fix it**: a bare "no" makes the model retry as-is
/// and burn a whole turn in a dead loop (same lesson as `permission.rs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowError {
    NoName,
    NoPhases,
    TooManyPhases(usize),
    EmptyPhase(usize),
    TooManyTasks {
        phase: usize,
        got: usize,
    },
    BlankPrompt {
        phase: usize,
        task: usize,
    },
    OverAgentBudget {
        wanted: usize,
        hint: usize,
        size: WorkflowSize,
    },
}

impl fmt::Display for WorkflowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkflowError::NoName => write!(
                f,
                "Workflow is missing a name. Give it a short name — it shows up in progress \
                 display and distinguishes concurrent workflows."
            ),
            WorkflowError::NoPhases => write!(
                f,
                "Workflow has no phases. Add at least one phase, each holding a group of tasks to run in parallel."
            ),
            WorkflowError::TooManyPhases(n) => write!(
                f,
                "{n} phases, over the cap of {MAX_PHASES}. Phases are barriers (a later phase reads \
                 the previous phase's output), so the phase count is the serial round count — merge into coarser phases."
            ),
            WorkflowError::EmptyPhase(i) => write!(
                f,
                "Phase {} has no tasks. An empty phase only waits on a barrier; delete it \
                 or put tasks in it.",
                i + 1
            ),
            WorkflowError::TooManyTasks { phase, got } => write!(
                f,
                "Phase {} has {got} tasks, over the per-phase cap of {MAX_TASKS_PER_PHASE}. \
                 They all start at once; split into multiple phases.",
                phase + 1
            ),
            WorkflowError::BlankPrompt { phase, task } => write!(
                f,
                "Phase {} task {} has an empty prompt. Each sub-agent only sees the text \
                 you write for it; an empty description leaves it with nothing to do.",
                phase + 1,
                task + 1
            ),
            WorkflowError::OverAgentBudget { wanted, hint, size } => write!(
                f,
                "This workflow would spawn {wanted} sub-agents, over the {} size hint of {hint}. \
                 Narrow the scope (merge tasks or drop phases), or raise the size tier \
                 (set MODU_WORKFLOW_SIZE, currently {}).",
                size.as_str(),
                size.as_str()
            ),
        }
    }
}

impl std::error::Error for WorkflowError {}

impl Workflow {
    /// Validate and construct.
    pub fn validate(
        name: String,
        phases: Vec<Phase>,
        size: WorkflowSize,
    ) -> Result<Self, WorkflowError> {
        if name.trim().is_empty() {
            return Err(WorkflowError::NoName);
        }
        if phases.is_empty() {
            return Err(WorkflowError::NoPhases);
        }
        if phases.len() > MAX_PHASES {
            return Err(WorkflowError::TooManyPhases(phases.len()));
        }

        let mut total = 0usize;
        for (pi, phase) in phases.iter().enumerate() {
            if phase.tasks.is_empty() {
                return Err(WorkflowError::EmptyPhase(pi));
            }
            if phase.tasks.len() > MAX_TASKS_PER_PHASE {
                return Err(WorkflowError::TooManyTasks {
                    phase: pi,
                    got: phase.tasks.len(),
                });
            }
            if let Some(ti) = phase.tasks.iter().position(|t| t.prompt.trim().is_empty()) {
                return Err(WorkflowError::BlankPrompt {
                    phase: pi,
                    task: ti,
                });
            }
            total += phase.tasks.len();
        }

        let hint = size.agent_hint();
        if total > hint {
            return Err(WorkflowError::OverAgentBudget {
                wanted: total,
                hint,
                size,
            });
        }

        Ok(Self {
            name: name.trim().to_string(),
            phases,
            total_agents: total,
        })
    }

    /// Convert legacy phase barriers to a DAG. Jobs may reuse a bounded worker pool.
    pub fn to_task_graph(&self) -> Result<crate::TaskGraph, crate::TaskGraphError> {
        let mut nodes = Vec::new();
        let mut previous = Vec::new();
        for (pi, phase) in self.phases.iter().enumerate() {
            let mut current = Vec::new();
            for (ti, task) in phase.tasks.iter().enumerate() {
                let id = format!("phase-{}-task-{}", pi + 1, ti + 1);
                let mut node = crate::TaskNode::new(id.clone(), task.prompt.clone());
                node.deps = previous.clone();
                node.context = if task.inherit_context {
                    crate::ContextMode::Fork
                } else {
                    crate::ContextMode::Fresh
                };
                node.isolation = if task.isolation {
                    crate::TaskIsolation::Worktree
                } else {
                    crate::TaskIsolation::Shared
                };
                current.push(id);
                nodes.push(node);
            }
            previous = current;
        }
        crate::TaskGraph::new(nodes)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn phases(&self) -> &[Phase] {
        &self.phases
    }

    /// Legacy count of jobs, not the number of distinct worker identities needed.
    pub fn total_agents(&self) -> usize {
        self.total_agents
    }

    /// Largest per-phase task count — i.e. peak concurrency.
    pub fn peak_concurrency(&self) -> usize {
        self.phases.iter().map(|p| p.tasks.len()).max().unwrap_or(0)
    }

    /// Render a human-readable outline.
    pub fn render(&self) -> String {
        let mut out = format!(
            "Workflow \"{}\": {} phases, {} sub-agents total (peak concurrency {})\n",
            self.name,
            self.phases.len(),
            self.total_agents,
            self.peak_concurrency()
        );
        for (i, phase) in self.phases.iter().enumerate() {
            let _ = writeln!(
                out,
                "  Phase {} — {} ({} items)",
                i + 1,
                phase.title,
                phase.tasks.len()
            );
            for task in &phase.tasks {
                let _ = writeln!(out, "      · {}", first_line(&task.prompt));
            }
        }
        out
    }
}

/// First line of a task description, for the outline — the full text would fill the screen.
fn first_line(s: &str) -> String {
    let line = s.trim().lines().next().unwrap_or("").trim();
    if line.chars().count() > 60 {
        let clipped: String = line.chars().take(60).collect();
        format!("{clipped}…")
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(p: &str) -> WorkflowTask {
        WorkflowTask {
            prompt: p.into(),
            inherit_context: false,
            isolation: false,
        }
    }

    fn phase(title: &str, n: usize) -> Phase {
        Phase {
            title: title.into(),
            tasks: (0..n).map(|i| task(&format!("task {i}"))).collect(),
        }
    }

    fn build(phases: Vec<Phase>) -> Result<Workflow, WorkflowError> {
        Workflow::validate("test-flow".into(), phases, WorkflowSize::Large)
    }

    #[test]
    fn legacy_phases_convert_to_dependency_barriers() {
        let w = build(vec![phase("a", 2), phase("b", 1)]).unwrap();
        let mut g = w.to_task_graph().unwrap();
        let a = g.claim(crate::AgentId(1), 0, 100).unwrap().unwrap();
        assert!(
            g.claim(crate::AgentId(2), 0, 100).unwrap().is_none(),
            "legacy shared tasks have no ownership proof"
        );
        g.complete(&a, 1).unwrap();
        assert_eq!(g.ready_ids(), vec!["phase-1-task-2"]);
        let b = g.claim(crate::AgentId(1), 1, 100).unwrap().unwrap();
        g.complete(&b, 2).unwrap();
        assert_eq!(g.ready_ids(), vec!["phase-2-task-1"]);
    }

    #[test]
    fn a_normal_workflow_is_accepted_and_counts_its_agents() {
        let w = build(vec![phase("investigate", 3), phase("review", 1)]).unwrap();
        assert_eq!(w.phases().len(), 2);
        assert_eq!(w.total_agents(), 4);
        assert_eq!(w.peak_concurrency(), 3);
    }

    #[test]
    fn an_empty_workflow_is_refused() {
        assert_eq!(build(vec![]).unwrap_err(), WorkflowError::NoPhases);
        assert_eq!(
            Workflow::validate("  ".into(), vec![phase("A", 1)], WorkflowSize::Large).unwrap_err(),
            WorkflowError::NoName
        );
    }

    #[test]
    fn an_empty_phase_is_refused_because_a_barrier_with_nothing_behind_it_is_dead_time() {
        let err = build(vec![phase("A", 2), phase("empty", 0)]).unwrap_err();
        assert_eq!(err, WorkflowError::EmptyPhase(1));
        assert!(err.to_string().contains("Phase 2"), "{err}");
    }

    #[test]
    fn a_blank_task_prompt_is_refused_and_names_the_position() {
        let bad = Phase {
            title: "A".into(),
            tasks: vec![task("ok"), task("   ")],
        };
        let err = build(vec![bad]).unwrap_err();
        assert_eq!(err, WorkflowError::BlankPrompt { phase: 0, task: 1 });
        assert!(err.to_string().contains("Phase 1 task 2"), "{err}");
    }

    #[test]
    fn too_many_phases_is_refused_with_the_reason() {
        let phases: Vec<Phase> = (0..MAX_PHASES + 1)
            .map(|i| phase(&format!("p{i}"), 1))
            .collect();
        let err = build(phases).unwrap_err();
        assert_eq!(err, WorkflowError::TooManyPhases(MAX_PHASES + 1));
        // Reason must explain why phase count is a scarce resource: it is the serial round count
        assert!(err.to_string().contains("barrier"), "{err}");
    }

    #[test]
    fn too_many_tasks_in_one_phase_is_refused() {
        let err = build(vec![phase("A", MAX_TASKS_PER_PHASE + 1)]).unwrap_err();
        assert!(matches!(err, WorkflowError::TooManyTasks { phase: 0, .. }));
    }

    #[test]
    fn the_size_guideline_bounds_the_total_agent_count() {
        // Size tier is a hint, not a hard cap — but over it, name the tier and how to raise it
        let err = Workflow::validate(
            "big-flow".into(),
            vec![phase("A", 12)],
            WorkflowSize::Medium,
        )
        .unwrap_err();
        match err {
            WorkflowError::OverAgentBudget { wanted, hint, size } => {
                assert_eq!(wanted, 12);
                assert_eq!(hint, WorkflowSize::Medium.agent_hint());
                assert_eq!(size, WorkflowSize::Medium);
                // Must say how to adjust, or the model only retries as-is
                let msg = WorkflowError::OverAgentBudget { wanted, hint, size }.to_string();
                assert!(msg.contains("MODU_WORKFLOW_SIZE"), "{msg}");
            }
            other => panic!("expected over-budget, got {other:?}"),
        }
    }

    #[test]
    fn exactly_at_the_size_hint_is_accepted() {
        // The boundary itself must pass, or the hint is an off-by-one
        let w = Workflow::validate(
            "on-the-line".into(),
            vec![phase("A", 10)],
            WorkflowSize::Medium,
        )
        .unwrap();
        assert_eq!(w.total_agents(), 10);
    }

    #[test]
    fn the_hard_cap_applies_even_when_the_size_is_unrestricted() {
        // Unrestricted means "no hint", not "no cap"
        let phases: Vec<Phase> = (0..MAX_PHASES)
            .map(|_| phase("A", MAX_TASKS_PER_PHASE))
            .collect();
        assert!(matches!(
            Workflow::validate("full".into(), phases, WorkflowSize::Unrestricted).unwrap_err(),
            WorkflowError::OverAgentBudget { .. }
        ));
    }

    #[test]
    fn size_names_parse_the_documented_spellings() {
        assert_eq!(WorkflowSize::parse("small"), Some(WorkflowSize::Small));
        assert_eq!(WorkflowSize::parse(" Medium "), Some(WorkflowSize::Medium));
        assert_eq!(WorkflowSize::parse("LARGE"), Some(WorkflowSize::Large));
        assert_eq!(
            WorkflowSize::parse("unrestricted"),
            Some(WorkflowSize::Unrestricted)
        );
        // Unknown stays unknown — silently falling back makes a typo look like
        // "size is mysteriously wrong"
        assert_eq!(WorkflowSize::parse("huge"), None);
    }

    #[test]
    fn the_rendered_outline_shows_every_phase_and_task() {
        let w = build(vec![phase("investigate", 2), phase("review", 1)]).unwrap();
        let text = w.render();
        assert!(text.contains("test-flow"), "{text}");
        assert!(text.contains("Phase 1 — investigate (2 items)"), "{text}");
        assert!(text.contains("Phase 2 — review (1 items)"), "{text}");
        assert!(text.contains("3 sub-agents total"), "{text}");
    }

    #[test]
    fn a_long_task_prompt_is_clipped_in_the_outline() {
        // Outline is for humans; the full description would fill the screen
        let long = "a very long description".repeat(50);
        let w = build(vec![Phase {
            title: "A".into(),
            tasks: vec![task(&long)],
        }])
        .unwrap();
        let text = w.render();
        assert!(
            text.contains('…'),
            "long description must be clipped: {text}"
        );
        assert!(!text.contains(&long), "must not appear verbatim");
    }
}
