//! Agent driver and runtime config.
//!
//! Extracted as a lib rather than living only in the bin: REPL and TUI are
//! two front-ends of the same driver, and the server will be a third caller.
//! Putting the driver in the bin would make every front-end copy the main loop.

pub mod acp;
pub mod agent;
pub mod agent_defs;
pub mod approval;
mod background;
pub mod config;
pub mod failover;
pub mod hooks;
mod job_audit;
pub mod mcp;
pub mod memory;
pub mod session;
pub mod skills;
pub mod telemetry;

pub mod models;
pub mod persist;

pub use acp::{AcpServer, wants_acp, wants_serve};
pub use agent::{Agent, AgentError, DriveResult, ToolEvent, ToolReporter, TurnStats};
pub use approval::{
    APPROVAL_TIMEOUT, AllowAll, ApprovalDecision, ApprovalPrompt, ApprovalRequest, Approver,
    DenyAll, Scripted,
};
pub use config::{Config, ConfigError, GoalLimits, NetworkRetry};
pub use failover::{FailoverRouter, ResolvedRoute};
pub use models::{
    FailoverStrategy, GroupRoute, ModelGroup, ModelPreset, ModelProfile, ModelStore, PRESETS,
};
pub use modu_core::StopKind;
pub use persist::{Entry, SessionHeader, SessionLog, default_dir};
pub use skills::{discover as discover_skills, load_project_instructions, load_skill_body};
// Used by the server to build a shared client and pick a protocol.
pub use modu_provider::{AuthMode, CachePolicy, Client, Protocol};

pub mod question;

pub mod tool_catalog;

mod task_output;

#[cfg(test)]
mod failover_tests;
#[cfg(test)]
mod opencode_history_tests;
