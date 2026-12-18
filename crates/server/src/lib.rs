//! Session modu: multi-session scheduling and IPC.
//!
//! Session state lives in this process; clients only subscribe to the events
//! they care about — that is both where "many sessions share one set of
//! infrastructure" comes from, and why a TUI crash does not drop the session.

pub mod job;
pub mod server;

pub use modu_cli::session::registry::{Registry, RegistryError, SessionEntry, SessionPhase};
pub use server::{ApprovalPolicy, State, serve};
