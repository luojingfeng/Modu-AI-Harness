//! TUI entry point.
//!
//! The TUI is a client of the server: model credentials and tool execution
//! live on the server side. This process only handles terminal interaction.

use std::error::Error;
use std::path::PathBuf;

fn main() {
    // Print errors as sentences: returning them from `main` prints Rust's
    // debug form (`Custom { kind: InvalidData, error: "…" }`).
    if let Err(e) = run() {
        eprintln!("modu-tui: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("modu-tui [socket] [--yolo]  connect to modu-server");
        return Ok(());
    }
    let reboot_id = args
        .iter()
        .position(|arg| arg == "--reboot-session")
        .and_then(|index| args.get(index + 1))
        .cloned();
    if args.iter().any(|arg| arg == "--reboot") {
        return Err("legacy reboot has no session identity; resume by exact ID".into());
    }
    let socket = args
        .iter()
        .enumerate()
        .find(|(index, arg)| {
            !matches!(arg.as_str(), "--yolo" | "--reboot-session")
                && !(*index > 0 && args[*index - 1] == "--reboot-session")
        })
        .map(|(_, arg)| arg)
        .cloned()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);

    let cwd = std::env::current_dir()?.display().to_string();
    // Empty string means "use the server's default model"
    let model = std::env::var("ANTHROPIC_MODEL").unwrap_or_default();

    let workers = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(2).max(2))
        .unwrap_or(4);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?;

    let action = runtime.block_on(modu_tui::run_with_resume(socket, cwd, model, reboot_id))?;
    if let modu_tui::RunAction::Reboot { id } = action {
        exec_latest_agent(&args, &id)?;
    }
    Ok(())
}

fn exec_latest_agent(args: &[String], id: &str) -> std::io::Result<()> {
    let executable = std::env::current_exe()?;
    let mut next = Vec::new();
    let mut skip_id = false;
    for arg in args {
        if skip_id {
            skip_id = false;
            continue;
        }
        if arg == "--reboot-session" {
            skip_id = true;
        } else {
            next.push(arg.clone());
        }
    }
    next.push("--reboot-session".into());
    next.push(id.into());
    let mut command = std::process::Command::new(executable);
    command.args(next);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec())
    }
    #[cfg(not(unix))]
    {
        let status = command.status()?;
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "restarted agent exited with {status}"
            )))
        }
    }
}

/// Keep in sync with `modu-server`'s default path.
///
/// Written twice rather than sharing a constant: if the TUI depended on the
/// modu crate it would drag the whole server into the client binary. The
/// path is one line; the duplication risk is acceptable.
fn default_socket_path() -> PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("modu.sock")
}
