//! Modu core: structurally shared session history and compaction decisions.
//!
//! Design constraint: **zero I/O deps**. No tokio / reqwest / serde,
//! so all logic can be unit-tested in microseconds and reused by modu, TUI, SDK, WASM.

pub mod agent;
pub mod cache;
pub mod compact;
pub mod directive;
pub mod effort;
pub mod goal;
pub mod goal_loop;
pub mod history;
pub mod json_repair;
pub mod orchestrate;
pub mod permission;
pub mod plan;
pub mod prompt;
pub mod session;
pub mod skill;
pub mod swarm;
pub mod task_graph;
pub mod todo_review;
pub mod token;
pub mod tool;
pub mod turn;
pub mod workflow;
pub use task_graph::{
    TaskClaim, TaskGraph, TaskGraphError, TaskHandoff, TaskIsolation, TaskNode, TaskState,
};

pub use agent::{AgentLoop, LoopAction, LoopEvent, LoopLimits, LoopState, StopReason};
pub use cache::{
    CacheBill, CacheRates, CacheVerdict, NoPrewarm, PrewarmFacts, min_cacheable_tokens,
    should_prewarm,
};
pub use compact::{
    CompactionLatencyEstimate, CompactionPolicy, GrowthTracker, SoftLimit, find_cut_point,
};
pub use directive::{
    AUTO_CONTINUE_INTERNAL_PREFIX, DEFAULT_MAX_AUTO_CONTINUES, MAX_ANNOUNCEMENT_RECOVERIES,
    PrematureStopKind, StandingDirective, UserDirectiveTracker, build_auto_continue_nudge,
    detect_premature_stop,
};
pub use effort::{Effort, EffortMapping};
pub use goal::{Goal, GoalError, GoalId, GoalSet, GoalStatus};
pub use goal_loop::{
    GOAL_INTERNAL_PREFIX, GOAL_START_PREFIX, GoalLoop, GoalPhase, LoopBudget, ReviewVerdict,
    StopKind, VERDICT_MARKER, WORKER_ROTATE_THRESHOLD, parse_verdict, parse_verdict_with_reason,
    reasons_similar, review_instruction, should_rotate_worker,
};
pub use history::History;
pub use orchestrate::{
    TaskKind, classify_task, has_orchestration_keyword, parse_orchestrate_flag,
    should_inject_turn_hint,
};
pub use permission::{
    NetworkPolicy, Permissions, Touched, TouchedCommand, Verdict, is_read_only_command,
    touched_paths,
};
pub use plan::{MAX_PLAN_ITEMS, Plan, PlanError, PlanItem, PlanStatus};
pub use prompt::{CacheObservation, FrozenPrefix, PrefixFingerprint, Segment, ToolSpec};
pub use session::{CacheHealth, CompactionPlan, CompactionTrigger, NEVER_HITS_ROUNDS, Session};
pub use skill::{Skill, Skills, parse_skill, render_project_instructions};
pub use swarm::{AgentId, ContextMode, MemberState, QuotaMode, Swarm, SwarmError, SwarmLimits};
pub use todo_review::{
    TODO_REVIEW_INTERNAL_PREFIX, TODO_REVIEW_MARKER, TodoReviewVerdict, parse_todo_review,
    todo_missing_actions, todo_repair_instruction, todo_review_instruction,
};
pub use token::{estimate_tokens, estimate_tokens_from_counts};
pub use tool::{
    PairingError, ToolCall, ToolImage, ToolOutcome, ToolRegistry, TruncationPolicy,
    truncate_to_valid_pairing, validate_tool_pairing,
};
pub use turn::{Block, Role, Turn};
pub use workflow::{
    MAX_PHASES, MAX_TASKS_PER_PHASE, MAX_TOTAL_AGENTS, Phase, Workflow, WorkflowError,
    WorkflowSize, WorkflowTask,
};
