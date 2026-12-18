//! Terminal UI: a multi-tab client of the server.
#![allow(clippy::collapsible_if)]
//!
//! The state layer ([`pane::Pane`] / [`app::App`]) is separate from rendering
//! and the event loop, so memory and interaction logic can be tested without
//! a terminal.

pub mod app;
pub mod client;
mod clipboard;
pub mod composer;
mod links;
mod logo;
pub mod markdown;
pub mod pane;
pub mod pool_setup;
pub mod run;
pub mod settings;
pub mod setup;
pub mod status_report;
pub mod subagent;
pub mod theme;
pub mod transcript;
pub mod ui;

pub use app::{App, MAX_BUFFERED_TABS, Tab, TabState};
pub use client::ModuHandle;
pub use pane::{MAX_PANE_LINES, Pane, Status, format_duration, format_tokens};
pub use run::{
    RunAction, StartupResume, run, run_handle, run_handle_with_diagnostics, run_handle_with_resume,
    run_with_resume,
};

pub mod question;

pub mod agent_strip;
pub mod attach;
pub mod queue;
pub mod todo;
