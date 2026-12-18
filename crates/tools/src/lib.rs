//! Tool implementations: builtins and subprocess execution.

mod blocking;
pub mod builtin;
pub mod checkpoint;
pub mod diff;
pub mod display;
pub mod exec;
mod local_search;
pub mod net;
pub mod output;
pub mod process;
pub mod proctree;
pub mod sandbox;
pub mod search;
pub mod seen;
mod snapshot;
pub use snapshot::WorktreeArtifact;
mod codeintel;
pub use verify::verification_is_current;
mod verify;
pub mod worktree;

pub use builtin::{Builtin, ToolContext, ToolProfile, check_call};
pub use checkpoint::{Checkpoints, Recorded, Restored};
pub use display::{describe_call, preview_output, preview_output_lines};
pub use exec::{DEFAULT_TIMEOUT, ExecOutput, MAX_TIMEOUT, run_shell};
pub use sandbox::{Sandbox, SandboxError};
pub use search::{SearchBackend, SearchError, SearchHit};
pub use worktree::{WORKTREE_DIR, Worktree, WorktreeError};
