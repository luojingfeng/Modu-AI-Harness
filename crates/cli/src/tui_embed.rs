//! In-process TUI: `modu` on a tty starts this instead of the line REPL.
//!
//! The backend is the same session layer `modu-server` serves on its socket
//! (`modu_cli::session`), connected over channels instead of frames. There is
//! no second implementation of the protocol here any more: the in-process
//! copy used to drift from the server (cancelled goals went unannounced,
//! context usage went stale after a resume or a model switch, a second tab was
//! impossible), and every new operation had to be written twice.

use std::sync::Arc;

use modu_cli::Config;
use modu_cli::session::{ApprovalPolicy, State, in_process};
use modu_tui::{ModuHandle, RunAction, StartupResume};

/// Sessions one `modu` process may run at once (tabs).
const MAX_SESSIONS: usize = 32;

pub async fn run_embedded(
    config: Config,
    failover: Option<Arc<modu_cli::FailoverRouter>>,
    cwd: std::path::PathBuf,
    yolo: bool,
    initial_resume: Option<Option<String>>,
) -> std::io::Result<RunAction> {
    let model = config.model.clone();
    let cwd_s = cwd.display().to_string();
    let state = State::try_new(config, MAX_SESSIONS)
        .map_err(|e| std::io::Error::other(format!("failed to start agent: {e}")))?
        .with_failover(failover)
        .with_yolo(yolo)
        // A client is always attached here. An approval nobody can answer
        // means the TUI is gone, and then the answer is no — never a silent yes.
        .with_approvals(ApprovalPolicy::Ask);
    let (ops, events) = in_process(Arc::new(state));
    let handle = ModuHandle::from_channels(ops, events);
    let startup = initial_resume.map(|hint| match hint {
        Some(id) => StartupResume::Session(id),
        None => StartupResume::Pick,
    });
    let (diagnostics_guard, diagnostics) =
        modu_provider::diagnostics::capture().map_err(std::io::Error::other)?;
    let result =
        modu_tui::run_handle_with_diagnostics(handle, cwd_s, model, startup, diagnostics).await;
    drop(diagnostics_guard);
    result
}
