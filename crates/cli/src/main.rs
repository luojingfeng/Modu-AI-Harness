//! modu command-line entry (REPL).
//!
//! Drive logic lives in the `modu_cli` lib; this is only terminal I/O —
//! the same [`modu_cli::Agent`] will also be reused by TUI and the server.

use std::io::{self, Write};
use std::sync::Arc;

use modu_cli::approval::{ApprovalDecision, ApprovalRequest, Approver, parse_answer};
use modu_cli::models::{ModelPreset, ModelRow, ModelStore, PRESETS, resolve_pick};
use modu_cli::{Agent, Config};
use modu_provider::{AuthMode, Usage};

mod tui_embed;

/// Ask the user for approval on the terminal.
///
/// Reading stdin inside `request` is **deliberate**: the REPL is blocked
/// in `agent.send()` at this point, the main loop is not reading, so the
/// two sides do not race for the same stdin. Written to stderr so it
/// does not interleave with streamed body text on stdout.
struct StdinApprover;

impl Approver for StdinApprover {
    fn request(&self, req: ApprovalRequest) {
        let p = &req.prompt;
        eprintln!();
        eprintln!("⚠ approval needed: {}", p.preview);
        eprintln!("  {}", p.reason);

        let decision = loop {
            eprint!("  [y] this once   [a] don't ask again this session   [n] deny  › ");
            let _ = io::stderr().flush();

            let mut buf = String::new();
            match io::stdin().read_line(&mut buf) {
                Ok(0) | Err(_) => break ApprovalDecision::Deny, // EOF is deny
                Ok(_) => match parse_answer(&buf) {
                    Some(d) => break d,
                    None => eprintln!("  unrecognised answer, please enter y / a / n"),
                },
            }
        };
        let _ = req.respond.send(decision);
    }
}

struct StdinQuestioner;

fn parse_selection(input: &str, options: usize, multi: bool) -> Option<Vec<usize>> {
    let selected: Vec<usize> = input
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .map(|value| value.parse::<usize>().ok()?.checked_sub(1))
        .collect::<Option<_>>()?;
    if selected.is_empty()
        || (!multi && selected.len() != 1)
        || selected.iter().any(|index| *index >= options)
        || selected
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len()
            != selected.len()
    {
        return None;
    }
    Some(selected)
}

impl modu_cli::question::Questioner for StdinQuestioner {
    fn request(&self, request: modu_cli::question::QuestionRequest) {
        let mut selections = Vec::new();
        let mut texts = Vec::new();
        for question in &request.prompt.questions {
            eprintln!("\n{}", question.question);
            if question.text {
                eprint!("  answer (empty skips) › ");
                let _ = io::stderr().flush();
                let mut input = String::new();
                if !matches!(io::stdin().read_line(&mut input), Ok(n) if n > 0) {
                    let _ = request.respond.send(modu_cli::question::cancelled());
                    return;
                }
                selections.push(Vec::new());
                texts.push(input.trim_end_matches(['\n', '\r']).to_string());
                continue;
            }
            texts.push(String::new());
            for (index, option) in question.options.iter().enumerate() {
                eprintln!("  {}. {}  {}", index + 1, option.label, option.description);
            }
            loop {
                eprint!(
                    "  {} (q cancels) › ",
                    if question.multi_select {
                        "numbers, separated by commas"
                    } else {
                        "number"
                    }
                );
                let _ = io::stderr().flush();
                let mut input = String::new();
                if !matches!(io::stdin().read_line(&mut input), Ok(n) if n > 0)
                    || matches!(input.trim(), "q" | "cancel")
                {
                    let _ = request.respond.send(modu_cli::question::cancelled());
                    return;
                }
                if let Some(selected) =
                    parse_selection(input.trim(), question.options.len(), question.multi_select)
                {
                    selections.push(selected);
                    break;
                }
                eprintln!("  enter valid option numbers");
            }
        }
        let _ = request.respond.send(modu_protocol::QuestionAnswer {
            selections,
            cancelled: false,
            texts,
        });
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() == 1 && matches!(args[0].as_str(), "--version" | "-V") {
        println!("modu {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    // Set worker count explicitly: on a 10-core machine leave 2 cores for
    // tool-spawned subprocesses (compile, test), or the agent itself
    // fights the builds it starts for CPU.
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(2).max(2))
        .unwrap_or(4);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?;

    // ACP is program-driven, not typed. `acp` appears at the **end** of
    // the args, after a long run of private flags — we neither
    // know nor need them.
    if modu_cli::wants_acp(&args) {
        runtime.block_on(modu_cli::acp::serve(args))?;
        return Ok(());
    }
    // The orchestrator starts the server, waits for the socket, then the client.
    if modu_cli::wants_serve(&args) {
        runtime.block_on(modu_cli::acp::serve_rendezvous(args))?;
        return Ok(());
    }

    // Before the TTY split, so it works the same everywhere. It used to be
    // handled only on the TUI path, which meant `modu --help` piped,
    // redirected or run from a script fell through to the REPL — where it
    // printed the model banner, **created a session** and waited for input.
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return Ok(());
    }

    let want_repl = args.iter().any(|a| a == "--repl" || a == "--sessions");
    let tty = std::io::IsTerminal::is_terminal(&std::io::stdin())
        && std::io::IsTerminal::is_terminal(&std::io::stdout());
    if tty && !want_repl && !modu_cli::wants_acp(&args) && !modu_cli::wants_serve(&args) {
        return runtime.block_on(tui_main(&args));
    }

    runtime.block_on(async_main(&args))
}

fn print_usage() {
    println!("modu                start the TUI");
    println!("modu --yolo         approve all permission requests for this run");
    println!("modu --repl         line-oriented REPL");
    println!("modu --sessions     list saved sessions");
    println!("modu resume [id]    choose a saved conversation, or resume its ID");
    println!("modu --continue     resume the latest saved conversation");
    println!();
    println!("For multi-session tabs, run the server and its client separately:");
    println!("modu-server serve   session host (owns the credentials)");
    println!("modu-tui            multi-tab client");
}

async fn tui_main(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let store = modu_cli::ModelStore::open_default();
    let base_config = Config::from_env().expect("config construction does not fail");
    let (config, failover) = store.apply_startup(&base_config);
    let cwd = std::env::current_dir()?;
    let hint = resume_hint(args)?;
    let action = tui_embed::run_embedded(
        config,
        failover,
        cwd,
        args.iter().any(|a| a == "--yolo"),
        hint,
    )
    .await?;
    if let modu_tui::RunAction::Reboot { id } = action {
        exec_latest_agent(&reboot_args(args, &id))?;
    }
    Ok(())
}

fn resume_hint(args: &[String]) -> Result<Option<Option<String>>, Box<dyn std::error::Error>> {
    if args.iter().any(|a| a == "--reboot") {
        // A running pre-fix 0.3.27 process still re-execs with bare `--reboot`.
        // Its PID survives exec, while all of its logs embed that PID. Limit this
        // one-time compatibility path to that process and cwd; never choose a
        // different process's globally newest conversation.
        let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
        let summaries = modu_cli::persist::summaries(&modu_cli::default_dir())?;
        let id = legacy_reboot_id(&summaries, std::process::id(), &cwd).ok_or(
            "legacy reboot could not identify this process's session; use `modu resume <id>` once",
        )?;
        return Ok(Some(Some(id)));
    }
    if let Some(index) = args.iter().position(|a| a == "resume") {
        let id = args.get(index + 1).filter(|a| !a.starts_with('-')).cloned();
        return Ok(Some(id));
    }
    if args.iter().any(|a| a == "--continue" || a == "-c") {
        return Ok(Some(
            modu_cli::persist::summaries(&modu_cli::default_dir())?
                .first()
                .map(|s| s.id.clone()),
        ));
    }
    Ok(None)
}

fn legacy_reboot_id(
    summaries: &[modu_protocol::SessionSummary],
    pid: u32,
    cwd: &str,
) -> Option<String> {
    let pid = pid.to_string();
    summaries
        .iter()
        .filter(|session| session.cwd == cwd && session.id.rsplit('-').nth(1) == Some(pid.as_str()))
        .max_by_key(|session| session.updated_at_ms)
        .map(|session| session.id.clone())
}

/// Keep launch flags but replace every stale resume option with this tab's log ID.
fn reboot_args(args: &[String], id: &str) -> Vec<String> {
    let mut next = Vec::with_capacity(args.len() + 2);
    let mut skip_resume_id = false;
    for arg in args {
        if skip_resume_id {
            skip_resume_id = false;
            continue;
        }
        if matches!(arg.as_str(), "--reboot" | "--continue" | "-c") {
            continue;
        }
        if arg == "resume" {
            skip_resume_id = true;
            continue;
        }
        next.push(arg.clone());
    }
    next.push("resume".into());
    next.push(id.into());
    next
}

/// Replace this process after the TUI has restored the terminal. On Unix this
/// is an `exec`, so there is no parent/child pair fighting over the same TTY;
/// the path is resolved at the moment of reboot and therefore picks up an
/// atomically deployed newer binary.
fn exec_latest_agent(args: &[String]) -> io::Result<()> {
    let executable = std::env::current_exe()?;
    let mut command = std::process::Command::new(executable);
    command.args(args);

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
            Err(io::Error::other(format!(
                "restarted agent exited with {status}"
            )))
        }
    }
}

/// Open (or create) a session log.
///
/// If it already exists, `SessionLog::open` appends and does not
/// overwrite — so a resume does not clobber the original session header.
fn open_session(
    dir: &std::path::Path,
    id: &str,
    cwd: &std::path::Path,
    config: &Config,
) -> std::io::Result<modu_cli::SessionLog> {
    let header = modu_cli::SessionHeader::new(
        id,
        cwd.display().to_string(),
        &config.model,
        config.protocol.as_str(),
    );
    modu_cli::persist::SessionLog::open(dir, header)
}

/// List existing sessions.
fn print_sessions(dir: &std::path::Path) {
    let sessions = modu_cli::persist::list(dir).unwrap_or_default();
    if sessions.is_empty() {
        println!("no sessions yet ({})", dir.display());
        return;
    }
    println!("sessions ({}):", dir.display());
    for (id, _) in sessions {
        println!("  {id}");
    }
    println!("\nuse `modu --continue` to resume the most recent one.");
}

async fn async_main(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut store = ModelStore::open_default();
    let base_config = Config::from_env().expect("config construction does not fail");
    let (mut config, startup_failover) = store.apply_startup(&base_config);

    let cwd = std::env::current_dir()?;
    let mut agent = Agent::new(config.clone(), cwd.clone())?;
    if let Some(router) = startup_failover {
        let _ = agent.apply_failover_group(router);
        config = agent.config().clone();
    }
    agent.set_approver(Arc::new(StdinApprover));
    agent.set_questioner(Arc::new(StdinQuestioner));
    agent.enable_mcp();
    agent.set_yolo(args.iter().any(|a| a == "--yolo"));

    // ── session persistence ──
    //
    // Append-only JSONL: a crash loses at most the last line, and
    // "long tasks survive interruption" is the whole reason it exists.
    // If the log is unavailable, **continue anyway** (warn only): a
    // directory we cannot write must not stop the task from running.
    let sessions_dir = modu_cli::default_dir();
    if args.iter().any(|a| a == "--sessions") {
        print_sessions(&sessions_dir);
        return Ok(());
    }

    let mut session_id = None;
    if let Some(hint) = resume_hint(args)? {
        let id = match hint {
            Some(id) => Some(id),
            None => {
                let sessions = modu_cli::persist::summaries(&sessions_dir)?;
                for (i, session) in sessions.iter().enumerate() {
                    println!(
                        "{}. {} · {} · {}",
                        i + 1,
                        session.title,
                        session.model,
                        session.id
                    );
                }
                if sessions.is_empty() {
                    eprintln!("[no saved conversations]");
                    None
                } else {
                    eprint!("Choose session number (blank cancels): ");
                    let mut answer = String::new();
                    std::io::stdin().read_line(&mut answer)?;
                    if answer.trim().is_empty() {
                        return Ok(());
                    }
                    let index: usize = answer
                        .trim()
                        .parse()
                        .map_err(|_| "invalid session number")?;
                    Some(
                        sessions
                            .get(index.checked_sub(1).ok_or("invalid session number")?)
                            .ok_or("invalid session number")?
                            .id
                            .clone(),
                    )
                }
            }
        };
        if let Some(id) = id {
            let saved = agent
                .resume_session(&sessions_dir, &id)
                .map_err(std::io::Error::other)?;
            config = agent.config().clone();
            eprintln!("[restored session {id}]");
            if saved.model != config.model || saved.protocol != config.protocol.as_str() {
                eprintln!(
                    "[saved model {} ({}) has no unique local profile; continuing with selected model {} ({})]",
                    saved.model,
                    saved.protocol,
                    config.model,
                    config.protocol.as_str()
                );
            }
            session_id = Some(id);
        }
    }

    if session_id.is_none() {
        let id = modu_cli::persist::new_session_id();
        match open_session(&sessions_dir, &id, &cwd, &config) {
            Ok(log) => {
                agent.enable_log(log);
                session_id = Some(id);
            }
            Err(e) => eprintln!("[session log unavailable, this run will not persist: {e}]"),
        }
    }

    println!("modu");
    println!("  cwd       {}", cwd.display());
    println!("  {}", config.summary());
    println!("  cache     {}", config.cache_summary());
    if let Some(id) = &session_id {
        println!("  session   {id} (`modu --continue` resumes)");
    }
    println!("  /goal <objective>  start a goal loop (run until done; Ctrl-C stops it)");
    println!("  /goal resume       continue the unfinished goal from its checkpoint");
    println!("  /model             list or switch models / subscription pools");
    println!("  /model setup       add endpoint and API key");
    println!("  /pool              manage subscription failover pools (auto-switch on limit)");
    println!("  /ultracode [on|off]  orchestration mode (substantial tasks fan out)");
    println!(
        "  /yolo [on|off]     all permission requests: {}",
        if agent.is_yolo() {
            "approved"
        } else {
            "normal checks"
        }
    );
    println!("  /cache  cache ledger (saved vs lost, and whether it is working)");
    if agent.skills().is_empty() {
        println!("  skills    none (put SKILL.md under .claude/skills/<name>/)");
    } else {
        println!(
            "  skills    {} available; /skills lists them, /<name> invokes",
            agent.skills().len()
        );
    }
    println!("  /exit to quit, Ctrl-C to interrupt");
    if !agent.config().is_ready() {
        println!();
        println!("  no model configured — /model to pick a preset, /model setup to add a key");
    }
    println!();

    // A broken cache is **silent**: no error, no fallback, every round
    // just bills at full price. So warn once, and only once — repeating
    // the same line every round becomes noise, and noise equals unsaid.
    let mut cache_warned = false;

    // Deliberately **do not** hold the stdin lock long-term: the approval
    // prompt needs to read the same input while the agent is running, and
    // holding a `Lines` iterator forever would starve it of the lock.
    let mut input = String::new();
    loop {
        print!("› ");
        io::stdout().flush()?;

        input.clear();
        if io::stdin().read_line(&mut input)? == 0 {
            break; // EOF
        }
        let text = input.trim();
        if text.is_empty() {
            continue;
        }
        if matches!(text, "/exit" | "/quit") {
            break;
        }
        if text == "/skills" {
            print_skills(&agent);
            continue;
        }
        if text == "/pool"
            || text.starts_with("/pool ")
            || text == "/model pool"
            || text.starts_with("/model pool ")
        {
            let sub = text
                .strip_prefix("/model pool")
                .or_else(|| text.strip_prefix("/pool"))
                .unwrap_or("")
                .trim();
            handle_repl_pool(&mut store, &mut agent, sub);
            continue;
        }
        if text == "/model" {
            let remote = refresh_codex_models(agent.config()).await;
            print_models(&store, agent.config(), agent.failover_router(), &remote);
            continue;
        }
        if text == "/model setup" {
            match run_model_setup(&mut store, agent.config()) {
                Ok(Some(profile)) => match agent.apply_endpoint(profile.apply_to(agent.config())) {
                    Ok(()) => {
                        println!(
                            "  using {} ({}) at {}",
                            agent.config().model,
                            agent.config().protocol.as_str(),
                            agent.config().base_url
                        );
                    }
                    Err(e) => eprintln!("  failed to apply endpoint: {e}"),
                },
                Ok(None) => println!("  setup cancelled"),
                Err(e) => eprintln!("  could not save {e}"),
            }
            continue;
        }
        if let Some(rest) = text.strip_prefix("/model ") {
            let rest = rest.trim();
            if rest.is_empty() || rest == "help" {
                let remote = refresh_codex_models(agent.config()).await;
                print_models(&store, agent.config(), agent.failover_router(), &remote);
                continue;
            }
            if store.get_group(rest).is_some() {
                match modu_cli::models::use_group(&mut store, &mut agent, rest) {
                    Ok(row) => println!(
                        "  using pool {} ({}) at {}",
                        row.name, row.model, row.base_url
                    ),
                    Err(error) => eprintln!("  {error}"),
                }
                continue;
            }
            let remote = refresh_codex_models(agent.config()).await;
            if is_codex_remote_selection(&store, agent.config(), rest, &remote) {
                match modu_cli::models::use_model_with_codex(&mut store, &mut agent, rest, &remote)
                {
                    Ok(row) if row.ready => println!(
                        "  using {} ({}) at {}",
                        row.model, row.protocol, row.base_url
                    ),
                    Ok(row) => println!("  selected {} — still needs a Codex login", row.model),
                    Err(error) => eprintln!("  {error}"),
                }
                continue;
            }
            match select_model(&mut store, rest, agent.config()) {
                Ok(profile) => match agent.apply_endpoint(profile.apply_to(agent.config())) {
                    Ok(()) => {
                        if agent.config().is_ready() {
                            println!(
                                "  using {} ({}) at {}",
                                agent.config().model,
                                agent.config().protocol.as_str(),
                                agent.config().base_url
                            );
                        } else {
                            println!(
                                "  selected {} — still needs an API key. /model setup",
                                profile.name
                            );
                        }
                    }
                    Err(e) => eprintln!("  failed to apply endpoint: {e}"),
                },
                Err(e) => eprintln!("  {e}"),
            }
            continue;
        }
        if text == "/yolo" || text.starts_with("/yolo ") {
            match text.strip_prefix("/yolo").unwrap().trim() {
                "" => agent.set_yolo(!agent.is_yolo()),
                "on" => agent.set_yolo(true),
                "off" => agent.set_yolo(false),
                _ => {
                    eprintln!("usage: /yolo [on|off]");
                    continue;
                }
            }
            println!(
                "YOLO {}",
                if agent.is_yolo() {
                    "on — all permission requests approved"
                } else {
                    "off — normal checks restored"
                }
            );
            continue;
        }
        if text == "/cache" {
            print_cache_report(&agent);
            continue;
        }
        if text == "/ultracode" || text == "/ultracode on" {
            agent.set_orchestrate(true);
            println!(
                "orchestration mode on: substantial tasks use RunWorkflow (chat stays single-agent)"
            );
            continue;
        }
        if text == "/ultracode off" {
            agent.set_orchestrate(false);
            println!("orchestration mode off");
            continue;
        }
        // `/undo` lists; `/undo <path>` restores one.
        //
        // **Default is list, not change**: undo is irreversible (it
        // overwrites current content), and "on entry, roll every file
        // back" as a default would be a disaster when the user only
        // wanted to see what can be undone.
        if text == "/undo" {
            print_undo_list(&agent);
            continue;
        }
        if let Some(rest) = text.strip_prefix("/undo ") {
            undo_one(&agent, rest.trim());
            continue;
        }

        if !agent.config().is_ready() {
            eprintln!("no model configured. /model to pick one, /model setup to add credentials.");
            continue;
        }

        if text == "/todo" {
            match agent.plan() {
                Some(plan) => {
                    let (done, total) = plan.progress();
                    println!(
                        "[todo: {done}/{total} done — `/todo prune` removes completed items, `/todo clear` clears all]"
                    );
                    print!("{}", plan.render());
                }
                None => println!("[todo: no active todo list]"),
            }
            continue;
        }
        if text == "/todo clear" || text == "/todo reset" {
            let cleared = agent.clear_plan();
            if cleared > 0 {
                println!("[todo: cleared {cleared} item(s)]");
            } else {
                println!("[todo: already empty]");
            }
            continue;
        }
        if text == "/todo prune" || text == "/todo clean" {
            let (removed, remaining) = agent.prune_completed_plan();
            if removed > 0 {
                println!("[todo: pruned {removed} completed item(s), {remaining} remaining]");
            } else if remaining > 0 {
                println!("[todo: no completed items to prune ({remaining} active)]");
            } else {
                println!("[todo: already empty]");
            }
            continue;
        }

        // `/name` expands to the skill body if it is a skill; otherwise
        // treat as ordinary input so the model sees what the user typed
        // (rather than "unknown command").
        let expanded = agent.skills().expand_command(text);

        let started = std::time::Instant::now();

        // Goal loop: run until done, each step advancing itself.
        // `/research <question>` **intentionally shadows** the skill
        // expansion path below: `expand_command` would send the same-named
        // skill body as a user message, and what we want here is a
        // research loop that runs to completion. Without this branch,
        // `/research` would send the skill body once and stop — looking
        // like research happened, while no search ran at all.
        let goal_command = match text {
            "/research" => {
                eprintln!("usage: /research <question to research>");
                continue;
            }
            "/goal" | "/goal restart" => {
                eprintln!(
                    "usage: /goal <objective> | /goal resume | /goal restart <objective> | /goal discard"
                );
                continue;
            }
            "/goal discard" => {
                match agent.discard_goal() {
                    Some((_, rounds)) => {
                        println!("[Goal discarded: {rounds} round(s) of saved progress dropped]")
                    }
                    None => println!("[Goal discarded: there was no unfinished goal]"),
                }
                continue;
            }
            // `/goal resume` also starts with `/goal `; check it first or it would
            // start a goal literally named "resume".
            "/goal resume" => Some(GoalCommand::Resume),
            _ if text.starts_with("/goal restart ") => {
                Some(GoalCommand::Restart(text["/goal restart ".len()..].trim()))
            }
            _ => match (text.strip_prefix("/research "), text.strip_prefix("/goal ")) {
                (Some(question), _) if !question.trim().is_empty() => {
                    Some(GoalCommand::Research(question.trim()))
                }
                (_, Some(objective)) if !objective.trim().is_empty() => {
                    Some(GoalCommand::Run(objective.trim()))
                }
                (Some(_), _) => {
                    eprintln!("usage: /research <question to research>");
                    continue;
                }
                (_, Some(_)) => {
                    eprintln!("usage: /goal <objective> | /goal resume");
                    continue;
                }
                _ => None,
            },
        };
        if let Some(command) = goal_command {
            let mut render = |chunk: &str| {
                print!("{chunk}");
                let _ = io::stdout().flush();
            };
            // Ctrl-C stops the loop (not the process): the running round is cancelled
            // the same way the TUI's Esc does it, and the checkpoint stays for `/goal resume`.
            let result = {
                let run = async {
                    match command {
                        GoalCommand::Run(objective) => {
                            agent.run_goal(objective, &mut render).await.map(Some)
                        }
                        GoalCommand::Research(question) => {
                            agent.run_research(question, &mut render).await.map(Some)
                        }
                        GoalCommand::Resume => agent.resume_goal(&mut render).await,
                        GoalCommand::Restart(objective) => {
                            agent.discard_goal();
                            agent.run_goal(objective, &mut render).await.map(Some)
                        }
                    }
                };
                goal_cancel::cancellable(run).await
            };
            let label = command.label();
            match result {
                Some(Ok(Some(outcome))) => eprintln!(
                    "  ── {label} done: {} | {} round(s) | {:.1}s",
                    outcome.stop.as_str(),
                    outcome.iterations,
                    started.elapsed().as_secs_f64()
                ),
                Some(Ok(None)) => {
                    eprintln!("[no goal to resume — nothing was left unfinished]")
                }
                Some(Err(e)) => eprintln!("✗ {e}"),
                None => {
                    if let Err(error) = agent.interrupt_and_settle().await {
                        eprintln!("✗ cleanup after cancel: {error}");
                    }
                    println!(
                        "\n[Goal stopped: {} — interrupted with Ctrl-C; checkpoint kept, `/goal resume` continues]",
                        modu_core::StopKind::Cancelled.as_str()
                    );
                }
            }
            continue;
        }

        let mut render = |chunk: &str| {
            print!("{chunk}");
            let _ = io::stdout().flush();
        };
        let payload = expanded.as_deref().unwrap_or(text);
        let result = agent.send(payload, &mut render).await;

        println!();
        match result {
            Ok(stats) => {
                print_stats(
                    &stats.usage,
                    stats.tool_calls,
                    agent.session().used_tokens(),
                    agent.session().cache_rates(),
                    started,
                );
                let health = agent.session().cache_health();
                if health.needs_attention() && !cache_warned {
                    cache_warned = true;
                    eprintln!("  ⚠ cache note: {health}");
                    eprintln!(
                        "    prefix cache hits only when the prefix is byte-identical. check:"
                    );
                    eprintln!(
                        "    · anything in the system prompt that changes every round (timestamps, counters)"
                    );
                    eprintln!("    · tools added or removed mid-session");
                    eprintln!("    · breakpoints placed on something that changes every round");
                }
            }
            Err(e) => eprintln!("✗ {e}"),
        }
    }

    Ok(())
}

/// A goal-loop command typed at the REPL prompt.
#[derive(Clone, Copy)]
enum GoalCommand<'a> {
    Run(&'a str),
    Research(&'a str),
    Resume,
    Restart(&'a str),
}

impl GoalCommand<'_> {
    fn label(self) -> &'static str {
        match self {
            GoalCommand::Research(_) => "research",
            GoalCommand::Run(_) | GoalCommand::Resume | GoalCommand::Restart(_) => "goal",
        }
    }
}

/// Ctrl-C handling for REPL goal loops.
///
/// Tokio's SIGINT handler stays installed once registered, so a plain
/// `select!` on `ctrl_c()` would leave Ctrl-C dead at the prompt afterwards.
/// One watcher owns the signal instead: while a goal runs it cancels the goal;
/// otherwise it exits like the default handler would (status 130).
mod goal_cancel {
    use std::future::Future;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::sync::Notify;

    struct Watch {
        running: AtomicBool,
        cancel: Notify,
    }

    fn watch() -> &'static Watch {
        static WATCH: OnceLock<&'static Watch> = OnceLock::new();
        WATCH.get_or_init(|| {
            let watch: &'static Watch = Box::leak(Box::new(Watch {
                running: AtomicBool::new(false),
                cancel: Notify::new(),
            }));
            tokio::spawn(async move {
                while tokio::signal::ctrl_c().await.is_ok() {
                    if watch.running.load(Ordering::SeqCst) {
                        watch.cancel.notify_one();
                    } else {
                        eprintln!();
                        std::process::exit(130);
                    }
                }
            });
            watch
        })
    }

    /// Run `fut` to completion, or return `None` if Ctrl-C arrives first.
    pub async fn cancellable<F: Future>(fut: F) -> Option<F::Output> {
        let watch = watch();
        watch.running.store(true, Ordering::SeqCst);
        let result = tokio::select! {
            out = fut => Some(out),
            () = watch.cancel.notified() => None,
        };
        watch.running.store(false, Ordering::SeqCst);
        result
    }
}

async fn refresh_codex_models(current: &Config) -> Vec<modu_provider::CodexModel> {
    if current.auth_mode() != AuthMode::CodexSubscription
        || !AuthMode::CodexSubscription.credentials_available()
    {
        return Vec::new();
    }
    match modu_cli::models::discover_codex_models(Some(current)).await {
        Ok(models) => models,
        Err(error) => {
            eprintln!("  Codex model refresh failed: {error}");
            Vec::new()
        }
    }
}

fn print_models(
    store: &ModelStore,
    current: &Config,
    active_router: Option<&modu_cli::FailoverRouter>,
    remote: &[modu_provider::CodexModel],
) {
    let rows = modu_cli::models::rows_for_with_codex_models(store, Some(current), remote);
    println!("models  (saved in {})", store.path().display());
    if rows.is_empty() {
        println!("  (none)");
    }
    for (i, row) in rows.iter().enumerate() {
        let mark = if row.active && active_router.is_none() {
            "*"
        } else {
            " "
        };
        let state = if row.ready { "ready" } else { "needs key" };
        println!(
            " {mark} {:>2}  {:<16}  {:<22}  {}  [{state}]",
            i + 1,
            row.name,
            row.model,
            row.base_url
        );
    }
    let groups = modu_cli::models::groups_for(store, active_router);
    if !groups.is_empty() {
        println!();
        println!("subscription pools  (auto-failover on quota/rate limit)");
        for g in &groups {
            let mark = if g.active { "*" } else { " " };
            let route_list: Vec<String> = g
                .routes
                .iter()
                .map(|r| match &r.model {
                    Some(m) => format!("{}@{m}", r.profile),
                    None => r.profile.clone(),
                })
                .collect();
            println!(
                " {mark}  {:<18}  [{}/{} ready · {} · {}s]  {}",
                g.name,
                g.ready_count,
                g.total_count,
                g.strategy,
                g.cooldown_secs,
                route_list.join(" → ")
            );
        }
    }
    println!();
    println!("  /model <name|#>    switch profile or subscription pool");
    println!("  /model setup       add or edit endpoint, model, and API key");
    println!("  /pool              create, edit, inspect, or rotate subscription pools");
}

fn print_pools(store: &ModelStore, active_router: Option<&modu_cli::FailoverRouter>) {
    let groups = modu_cli::models::groups_for(store, active_router);
    println!("subscription pools  (saved in {})", store.path().display());
    if groups.is_empty() {
        println!("  (none configured yet)");
    }
    for g in &groups {
        let mark = if g.active { "*" } else { " " };
        println!(
            " {mark} {}  [{}/{} ready · strategy={} · cooldown={}s · switches={}]",
            g.name, g.ready_count, g.total_count, g.strategy, g.cooldown_secs, g.switches
        );
        for (i, r) in g.runtime_routes.iter().enumerate() {
            let rmark = if r.active { "▸" } else { " " };
            let health = if !r.ready {
                "not ready".to_string()
            } else if r.cooldown_remaining_secs > 0 {
                format!(
                    "cooldown {}s ({})",
                    r.cooldown_remaining_secs,
                    r.last_reason.as_deref().unwrap_or("limited")
                )
            } else if r.active {
                "active".to_string()
            } else {
                "standby".to_string()
            };
            println!(
                "     {rmark} {}. {:<28}  {:<22}  [{health}]",
                i + 1,
                r.label,
                r.model
            );
        }
    }
    println!();
    println!("  /pool setup                                         interactive wizard");
    println!("  /pool set <name> <profile[@model]>...               save & activate route list");
    println!("  /pool set <name> --apis a,b --models m1,m2          API × model combination");
    println!("  /pool use <name>                                    activate pool");
    println!(
        "  /pool next | /pool reset | /pool delete <name>      rotate, clear cooldowns, delete"
    );
}

fn handle_repl_pool(store: &mut ModelStore, agent: &mut Agent, sub: &str) {
    if sub.is_empty() || sub == "status" || sub == "list" || sub == "help" {
        print_pools(store, agent.failover_router());
        return;
    }
    if sub == "setup" || sub.starts_with("setup ") {
        let preset = sub.strip_prefix("setup").unwrap_or("").trim();
        match run_pool_setup(store, preset) {
            Ok(Some(group)) => match modu_cli::models::save_group(store, agent, group, true) {
                Ok((saved, Some(row))) => println!(
                    "  saved & activated pool `{}` → {} ({})",
                    saved.name, row.name, row.model
                ),
                Ok((saved, None)) => println!("  saved pool `{}`", saved.name),
                Err(e) => eprintln!("  {e}"),
            },
            Ok(None) => println!("  pool setup cancelled"),
            Err(e) => eprintln!("  could not save pool: {e}"),
        }
        return;
    }
    if let Some(rest) = sub.strip_prefix("set ") {
        match modu_cli::failover::parse_pool_set_command(rest) {
            Ok(group) => match modu_cli::models::save_group(store, agent, group, true) {
                Ok((saved, Some(row))) => println!(
                    "  saved & activated pool `{}` ({}/{} ready) → {} ({})",
                    saved.name, saved.ready_count, saved.total_count, row.name, row.model
                ),
                Ok((saved, None)) => println!("  saved pool `{}`", saved.name),
                Err(e) => eprintln!("  {e}"),
            },
            Err(e) => eprintln!("  {e}"),
        }
        return;
    }
    if let Some(name) = sub.strip_prefix("use ") {
        match modu_cli::models::use_group(store, agent, name.trim()) {
            Ok(row) => println!(
                "  using pool {} ({}) at {}",
                row.name, row.model, row.base_url
            ),
            Err(e) => eprintln!("  {e}"),
        }
        return;
    }
    if sub == "next" || sub == "rotate" {
        match agent.rotate_failover_group(false) {
            Ok((group, route)) => println!(
                "  rotated pool `{group}` → `{}` ({})",
                route.label, route.profile.model
            ),
            Err(e) => eprintln!("  {e}"),
        }
        return;
    }
    if sub == "reset" {
        match agent.rotate_failover_group(true) {
            Ok((group, route)) => println!(
                "  cleared cooldowns for `{group}`; active route: `{}` ({})",
                route.label, route.profile.model
            ),
            Err(e) => eprintln!("  {e}"),
        }
        return;
    }
    if let Some(name) = sub
        .strip_prefix("delete ")
        .or_else(|| sub.strip_prefix("rm "))
    {
        let active = agent.failover_router().map(|r| r.group_name().to_string());
        match modu_cli::models::delete_saved_group(store, &[active.as_deref()], name.trim()) {
            Ok(deleted) => println!("  deleted pool `{deleted}`"),
            Err(e) => eprintln!("  {e}"),
        }
        return;
    }
    // Convenience: `/pool <name>` activates an existing pool by name.
    if store.get_group(sub).is_some() {
        match modu_cli::models::use_group(store, agent, sub) {
            Ok(row) => println!(
                "  using pool {} ({}) at {}",
                row.name, row.model, row.base_url
            ),
            Err(e) => eprintln!("  {e}"),
        }
        return;
    }
    eprintln!(
        "  unknown `/pool` subcommand `{sub}` — try `/pool`, `/pool setup`, `/pool set`, `/pool use`, `/pool next`, `/pool reset`, `/pool delete`"
    );
}

fn run_pool_setup(
    store: &ModelStore,
    preset_name: &str,
) -> io::Result<Option<modu_cli::ModelGroup>> {
    println!("subscription pool setup  (empty line keeps default)");
    let available: Vec<&str> = store.profiles().iter().map(|p| p.name.as_str()).collect();
    if available.is_empty() {
        println!("  no saved profiles yet — run `/model setup` first");
        return Ok(None);
    }
    println!("  saved API profiles: {}", available.join(", "));
    let default_name = if !preset_name.is_empty() {
        preset_name.to_string()
    } else {
        "opencode-go-pool".to_string()
    };
    let name = prompt_line("pool name", &default_name)?;
    if name.is_empty() {
        return Ok(None);
    }
    let existing = store.get_group(&name);
    let default_apis = existing
        .map(|g| {
            g.routes
                .iter()
                .map(|r| match &r.model {
                    Some(m) => format!("{}@{m}", r.profile),
                    None => r.profile.clone(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_else(|| {
            available
                .iter()
                .take(2)
                .copied()
                .collect::<Vec<_>>()
                .join(", ")
        });
    let apis_raw = prompt_line(
        "API subscriptions (comma-separated, optional profile@model)",
        &default_apis,
    )?;
    let models_raw = prompt_line(
        "model combination (optional comma-separated models, blank = profile default)",
        "",
    )?;
    let strategy_default = existing.map(|g| g.strategy.as_str()).unwrap_or("sticky");
    let strategy_raw = prompt_line("strategy (sticky/priority)", strategy_default)?;
    let strategy = modu_cli::FailoverStrategy::parse(&strategy_raw)
        .unwrap_or(modu_cli::FailoverStrategy::Sticky);
    let cd_default = existing
        .map(|g| g.cooldown_secs.to_string())
        .unwrap_or_else(|| modu_cli::failover::DEFAULT_GROUP_COOLDOWN_SECS.to_string());
    let cooldown_secs = prompt_line("cooldown seconds after limit", &cd_default)?
        .parse::<u64>()
        .ok()
        .filter(|v| *v > 0)
        .unwrap_or(modu_cli::failover::DEFAULT_GROUP_COOLDOWN_SECS);
    let apis: Vec<String> = apis_raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let models: Vec<String> = models_raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let routes = modu_cli::failover::expand_combo_routes(&apis, &models);
    if routes.is_empty() {
        return Ok(None);
    }
    Ok(Some(modu_cli::ModelGroup {
        name,
        routes,
        cooldown_secs,
        strategy,
    }))
}

fn is_codex_remote_selection(
    store: &ModelStore,
    current: &Config,
    token: &str,
    remote: &[modu_provider::CodexModel],
) -> bool {
    if token.starts_with(modu_cli::models::CODEX_REMOTE_PREFIX)
        || remote
            .iter()
            .any(|model| model.slug.eq_ignore_ascii_case(token))
    {
        return true;
    }
    let Ok(index) = token.parse::<usize>() else {
        return false;
    };
    modu_cli::models::rows_for_with_codex_models(store, Some(current), remote)
        .get(index.saturating_sub(1))
        .is_some_and(|row| row.name.starts_with(modu_cli::models::CODEX_REMOTE_PREFIX))
}

fn prompt_line(label: &str, default: &str) -> io::Result<String> {
    if default.is_empty() {
        eprint!("  {label} › ");
    } else {
        eprint!("  {label} [{default}] › ");
    }
    io::stderr().flush()?;
    let mut buf = String::new();
    io::stdin().read_line(&mut buf)?;
    let t = buf.trim();
    if t.is_empty() {
        Ok(default.to_string())
    } else {
        Ok(t.to_string())
    }
}

fn select_model(
    store: &mut ModelStore,
    token: &str,
    current: &Config,
) -> Result<modu_cli::ModelProfile, String> {
    let row = resolve_pick(store, token)
        .ok_or_else(|| format!("unknown model `{token}`. /model lists names and numbers."))?;
    match row {
        ModelRow::Saved(mut profile) => {
            if !profile.is_ready() {
                let key = prompt_line("API key", "").map_err(|e| e.to_string())?;
                if key.is_empty() {
                    return Err("API key is empty. /model setup for full config.".into());
                }
                profile.api_key = key;
            }
            store.upsert((*profile).clone());
            store.save().map_err(|e| e.to_string())?;
            Ok(*profile)
        }
        ModelRow::Preset(preset) => {
            let default_key = if current.base_url == preset.base_url {
                current.api_key.clone()
            } else {
                String::new()
            };
            let key = prompt_line("API key", "").map_err(|e| e.to_string())?;
            let key = if key.is_empty() { default_key } else { key };
            if key.is_empty() {
                let profile = preset.to_profile("");
                store.upsert(profile.clone());
                store.save().map_err(|e| e.to_string())?;
                return Ok(profile);
            }
            let profile = preset.to_profile(key);
            store.upsert(profile.clone());
            store.save().map_err(|e| e.to_string())?;
            Ok(profile)
        }
    }
}

fn run_model_setup(
    store: &mut ModelStore,
    current: &Config,
) -> io::Result<Option<modu_cli::ModelProfile>> {
    println!("model setup  (empty line keeps the default)");
    println!(
        "  presets: {}",
        PRESETS
            .iter()
            .map(|p| p.name)
            .collect::<Vec<_>>()
            .join(", ")
    );
    let seed = store.active().cloned().or_else(|| {
        current.is_ready().then(|| modu_cli::ModelProfile {
            name: "default".into(),
            base_url: current.base_url.clone(),
            api_key: current.api_key.clone(),
            model: current.model.clone(),
            protocol: current.protocol.as_str().to_string(),
            context_window: current.context_window,
            auth_mode: current.auth_mode().as_str().to_string(),
            responses_capabilities: None,
            ..Default::default()
        })
    });
    let preset_hint = seed
        .as_ref()
        .map(|p| p.name.clone())
        .unwrap_or_else(|| PRESETS[0].name.to_string());
    let name = prompt_line("name", &preset_hint)?;
    if name.is_empty() {
        return Ok(None);
    }
    let from_preset: Option<ModelPreset> = PRESETS.iter().copied().find(|p| p.name == name);
    let from_saved = store.get(&name).cloned();
    let auth_default = from_saved
        .as_ref()
        .map(|p| p.auth_mode.as_str())
        .or(from_preset.map(|p| p.auth_mode.as_str()))
        .or(seed.as_ref().map(|p| p.auth_mode.as_str()))
        .unwrap_or("api_key");
    let auth_mode = AuthMode::parse(&prompt_line(
        "auth channel (api_key/codex_subscription)",
        auth_default,
    )?);
    let url_default = from_saved
        .as_ref()
        .map(|p| p.base_url.as_str())
        .or(from_preset.map(|p| p.base_url))
        .or(seed.as_ref().map(|p| p.base_url.as_str()))
        .unwrap_or("https://api.deepseek.com/anthropic");
    let base_url = prompt_line("base URL", url_default)?;
    let proto_default = from_saved
        .as_ref()
        .map(|p| p.protocol.as_str())
        .or(from_preset.map(|p| p.protocol.as_str()))
        .filter(|_| auth_mode != AuthMode::CodexSubscription)
        .unwrap_or(if auth_mode == AuthMode::CodexSubscription {
            "responses"
        } else if base_url.contains("anthropic") {
            "anthropic"
        } else {
            "openai"
        });
    let protocol = prompt_line("protocol (anthropic/openai/responses)", proto_default)?;
    let model_default = from_saved
        .as_ref()
        .map(|p| p.model.as_str())
        .or(from_preset.map(|p| p.model))
        .or(seed.as_ref().map(|p| p.model.as_str()))
        .unwrap_or("deepseek-flash");
    let model = prompt_line("model id", model_default)?;
    let window_default = from_saved
        .as_ref()
        .map(|p| p.context_window.to_string())
        .or(from_preset.map(|p| p.context_window.to_string()))
        .unwrap_or_else(|| "200000".into());
    let window = prompt_line("context window tokens", &window_default)?
        .parse()
        .unwrap_or(200_000);
    let api_key = if auth_mode == AuthMode::CodexSubscription {
        println!(
            "  Codex subscription uses the local Codex login; no bearer token is stored here."
        );
        String::new()
    } else {
        let key_default = from_saved
            .as_ref()
            .map(|p| p.api_key.as_str())
            .filter(|k| !k.is_empty())
            .unwrap_or("");
        eprint!(
            "  API key{} › ",
            if key_default.is_empty() {
                ""
            } else {
                " [saved, enter to keep]"
            }
        );
        io::stderr().flush()?;
        let mut key_buf = String::new();
        io::stdin().read_line(&mut key_buf)?;
        let key_in = key_buf.trim();
        if key_in.is_empty() {
            key_default.to_string()
        } else {
            key_in.to_string()
        }
    };
    if api_key.is_empty() && auth_mode == AuthMode::ApiKey {
        println!("  no API key — profile saved as not ready");
    }
    let protocol = if auth_mode == AuthMode::CodexSubscription {
        "responses".to_string()
    } else {
        protocol.to_ascii_lowercase()
    };
    let profile = modu_cli::ModelProfile {
        name,
        base_url: base_url.trim_end_matches('/').to_string(),
        api_key,
        model,
        protocol,
        context_window: window,
        auth_mode: auth_mode.as_str().into(),
        responses_capabilities: None,
        ..Default::default()
    };
    store.upsert(profile.clone());
    store.save()?;
    println!("  saved `{}` to {}", profile.name, store.path().display());
    Ok(Some(profile))
}

/// Print this session's cache ledger.
///
/// This is the **only** entry that verifies whether cache is working.
/// Both lines fail silently: no error, no fallback, every round bills
/// at full price — and a single-round "0% hit" cannot tell a normal
/// cold start from a config that never took effect.
fn print_cache_report(agent: &Agent) {
    let session = agent.session();
    let rates = session.cache_rates();
    let report = session.cache_report();
    let health = session.cache_health();

    println!("cache ledger ({} round(s))", session.cache_rounds());
    println!(
        "  rates    read {:.2}× | write {:.2}× | output {:.1}×",
        rates.read, rates.write, rates.output
    );
    println!(
        "  input    {} fresh | {} hit | {} write",
        report.fresh, report.read, report.write
    );
    if session.cache_rounds() == 0 {
        println!("  no usage observed yet");
        return;
    }
    println!("  verdict  {}", report.verdict());
    println!("  health   {health}");

    // On providers with a write premium, "wrote and never read" is a
    // **net loss** — hit rate cannot show that, so call it out separately.
    if rates.can_lose_money() && report.write > 0 && report.ratio() > 1.0 {
        println!();
        println!(
            "  this prefix is not worth a breakpoint: writes bill at {:.2}× and were never read back",
            rates.write
        );
        println!("  consider MODU_CACHE_TTL=stable (cache tools+system only, no tail breakpoint)");
    }
}

/// List files that can be undone.
///
/// List-then-change is deliberate: restore overwrites current content,
/// and users typing `/undo` often just want to see what can be rolled
/// back. The default action must be the harmless one.
fn print_undo_list(agent: &Agent) {
    let Some(cp) = agent.checkpoints() else {
        println!("this session has no snapshots (none without a session log)");
        return;
    };
    let recorded = cp.list();
    if recorded.is_empty() {
        println!("no files have been changed yet");
        return;
    }
    println!("undoable files ({}):", recorded.len());
    for r in &recorded {
        println!("  {}  ({} version(s))", r.path.display(), r.versions);
    }
    println!();
    println!("use /undo <path> to restore one");
    println!("snapshot store: {}", cp.dir().display());
}

/// Restore one file to how it looked before the agent touched it.
fn undo_one(agent: &Agent, raw: &str) {
    if raw.is_empty() {
        println!("usage: /undo <path>. /undo lists files that can be restored.");
        return;
    }
    let Some(cp) = agent.checkpoints() else {
        println!("this session has no snapshots (none without a session log)");
        return;
    };
    let path = std::path::PathBuf::from(raw);
    match cp.restore_latest(&path) {
        Ok(modu_tools::Restored::Content(bytes)) => {
            println!("restored {} ({bytes} bytes)", path.display());
        }
        Ok(modu_tools::Restored::Deleted) => {
            println!(
                "deleted {} (it did not exist before the agent touched it)",
                path.display()
            );
        }
        Ok(modu_tools::Restored::NotRecorded) => {
            println!(
                "{} was not recorded — this session's agent did not change it. /undo lists restorables.",
                path.display()
            );
        }
        Err(e) => println!("failed to restore {}: {e}", path.display()),
    }
}

/// List skills available in this session.
fn print_skills(agent: &Agent) {
    let skills = agent.skills();
    if skills.is_empty() {
        println!("no skills found. place them at:");
        println!("  .claude/skills/<name>/SKILL.md   project");
        println!("  ~/.claude/skills/<name>/SKILL.md  user");
        return;
    }
    println!("available skills ({}):", skills.len());
    for s in skills.iter() {
        if s.description.is_empty() {
            println!("  /{}", s.name);
        } else {
            println!("  /{:<28} {}", s.name, s.description);
        }
    }
}

/// Print this round's usage and cache hit rate.
///
/// Cache hit rate is the **only evidence** that cache optimisation is
/// working: it directly reflects whether the prefix is stable. A hit
/// rate stuck at 0 means something is mutating the prefix (tools,
/// system prompt, or message history).
fn print_stats(
    usage: &Usage,
    tool_calls: u32,
    context_tokens: u64,
    rates: modu_core::CacheRates,
    started: std::time::Instant,
) {
    let prompt = usage.prompt_tokens();

    let mut parts = vec![format!("{:.1}s", started.elapsed().as_secs_f64())];
    parts.push(format!("context {context_tokens} token"));
    parts.push(format!("in {prompt} / out {}", usage.output_tokens));

    // Report **how much was saved**, not hit rate.
    //
    // Hit rate cannot answer "is cache even worth it": on providers with
    // a write premium (Anthropic write 1.25×/2×), 0% hit means 25% more
    // expensive than no cache, and that percentage only displays as
    // "0% hit" — looks like "not optimised yet", actually **losing money**.
    if prompt > 0 {
        let bill = modu_core::CacheBill::new(
            usage.input_tokens,
            usage.cache_read_input_tokens,
            usage.cache_creation_input_tokens,
            usage.output_tokens,
            rates,
        );
        parts.push(format!("cache {}", bill.verdict()));
    }
    if tool_calls > 0 {
        parts.push(format!("tools {tool_calls}"));
    }
    eprintln!("  ── {}", parts.join(" | "));
}

#[cfg(test)]
mod input_tests {
    use super::parse_selection;
    #[test]
    fn numbered_answers_validate_single_and_multiple_choices() {
        assert_eq!(parse_selection("2", 3, false), Some(vec![1]));
        assert_eq!(parse_selection("1, 3", 3, true), Some(vec![0, 2]));
        for invalid in ["", "0", "4", "1,1", "a"] {
            assert_eq!(parse_selection(invalid, 3, true), None);
        }
        assert_eq!(parse_selection("1,2", 3, false), None);
    }
}

#[cfg(test)]
mod resume_cli_tests {
    #[test]
    fn resume_cli_accepts_picker_id_and_yolo_without_mistaking_flags_for_ids() {
        let args = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(super::resume_hint(&args(&["resume"])).unwrap(), Some(None));
        assert_eq!(
            super::resume_hint(&args(&["resume", "saved-1"])).unwrap(),
            Some(Some("saved-1".into()))
        );
        assert_eq!(
            super::resume_hint(&args(&["resume", "--yolo"])).unwrap(),
            Some(None)
        );
        assert_eq!(super::resume_hint(&args(&["--yolo"])).unwrap(), None);
    }

    #[test]
    fn reboot_args_keep_runtime_flags_and_restore_the_active_log() {
        let args = ["--yolo", "resume", "old-session", "--continue", "--reboot"]
            .iter()
            .map(|arg| arg.to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            super::reboot_args(&args, "active-log"),
            vec![
                "--yolo".to_string(),
                "resume".to_string(),
                "active-log".to_string()
            ]
        );
        assert_eq!(
            super::resume_hint(&super::reboot_args(&args, "active-log")).unwrap(),
            Some(Some("active-log".into()))
        );
    }

    #[test]
    fn old_reboot_only_considers_its_own_process_and_working_directory() {
        let summary = |id: &str, cwd: &str, updated_at_ms| modu_protocol::SessionSummary {
            id: id.into(),
            title: String::new(),
            cwd: cwd.into(),
            model: String::new(),
            updated_at_ms,
        };
        let logs = vec![
            summary("session-300-99-1", "/work", 300),
            summary("session-200-42-2", "/work", 200),
            summary("session-250-42-3", "/other", 250),
            summary("session-100-42-1", "/work", 100),
        ];
        assert_eq!(
            super::legacy_reboot_id(&logs, 42, "/work"),
            Some("session-200-42-2".into())
        );
        assert_eq!(super::legacy_reboot_id(&logs, 7, "/work"), None);
    }
}
