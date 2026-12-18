//! Parent-owned, reusable child sessions. Model requests and job identities have
//! separate lifetimes. No provider-specific wire fields are required here.
use super::*;
use crate::background::{DeliveryMode, TaskSnapshot, TaskStatus};
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

const TASK_RESULT_FIELD_GUIDANCE: &str = "TaskResult conclusion must be a string. The fields files, evidence, artifacts, and unfinished must be arrays of strings, never arrays of objects; put structured findings in a file and cite it in evidence. Do not drop real unfinished work just to satisfy the contract. TaskResult artifacts accepts only host-issued artifact IDs supplied for this task, never file paths, hashes, or descriptions. Put involved file paths in files and file hashes in evidence; relative paths resolve from this task's working directory and absolute paths follow this job's file scope. Listing a file does not prove it was written, fully read, or verified. If no host-issued artifact IDs were supplied, use artifacts:[]. Do not invent IDs or treat a file path as a registered artifact.";

const READONLY_SOURCE_FILE_GUIDANCE: &str = "For this non-isolated read-only job, files may cite existing ordinary source files outside the working directory when actual Read permission allows the resolved target. No owned_paths or write permission is needed for these source references. This external source exception does not accept directories, missing files, or unreadable symlink targets. It does not authorize writes or certify the inspection's completeness.";

/// Freeze the physical ownership target before the worker runs. Resolve existing
/// components (including symlinks); retain missing output components so workers
/// may create their delivery directory without widening it to an existing parent.
fn freeze_owned_output_path(path: &std::path::Path) -> Result<PathBuf, String> {
    use std::path::Component;
    if !path.is_absolute() {
        return Err(format!(
            "owned output path must be absolute: {}",
            path.display()
        ));
    }
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => continue,
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            Component::RootDir => resolved.push(component.as_os_str()),
            Component::Normal(name) => resolved.push(name),
        }
        match resolved.canonicalize() {
            Ok(real) => resolved = real,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // A dangling symlink is not a missing output component.
                match std::fs::symlink_metadata(&resolved) {
                    Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => {}
                    _ => {
                        return Err(format!(
                            "cannot resolve owned output path {}: {error}",
                            path.display()
                        ));
                    }
                }
            }
            Err(error) => {
                return Err(format!(
                    "cannot resolve owned output path {}: {error}",
                    path.display()
                ));
            }
        }
    }
    Ok(resolved)
}

#[derive(Default)]
pub(super) struct ChildCleanup {
    resources: Mutex<
        Vec<(
            Arc<crate::background::BackgroundTasks>,
            Arc<modu_tools::process::Processes>,
        )>,
    >,
}
impl ChildCleanup {
    pub(super) fn capture(
        &self,
        background: crate::background::BackgroundTasks,
        processes: Arc<modu_tools::process::Processes>,
    ) {
        self.resources
            .lock()
            .unwrap()
            .push((Arc::new(background), processes));
    }
    async fn settle(&self) -> crate::background::CleanupOutcome {
        use crate::background::CleanupOutcome;
        let resources = self.resources.lock().unwrap().clone();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut result = CleanupOutcome::confirmed();
        for (background, processes) in resources {
            background.cancel_all();
            let mut owner = CleanupOutcome::confirmed();
            match tokio::time::timeout_at(deadline, processes.cancel_all()).await {
                Ok(report) => {
                    if let Err(error) = report.result() {
                        owner.merge(CleanupOutcome::unverified(error));
                    }
                }
                Err(_) => owner.merge(CleanupOutcome::unverified(
                    "child process cleanup deadline; ownership retained",
                )),
            }
            for id in background.all_ids() {
                loop {
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        owner.merge(CleanupOutcome::unverified(format!(
                            "child {id} cleanup deadline"
                        )));
                        break;
                    }
                    match background.wait(id, deadline - now).await {
                        Ok(snapshot) if snapshot.settled => {
                            owner.merge(snapshot.cleanup);
                            break;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            owner.merge(CleanupOutcome::unverified(error));
                            break;
                        }
                    }
                }
            }
            if owner.result().is_ok() {
                self.resources
                    .lock()
                    .unwrap()
                    .retain(|(b, p)| !Arc::ptr_eq(b, &background) || !Arc::ptr_eq(p, &processes));
            }
            result.merge(owner);
        }
        result
    }
}

/// One shared (non-worktree) child job in the parent's workspace.
///
/// `read_only` children hold `ToolProfile::JobReadOnly` — no `Bash`/`Write`/`Edit`/`Verify` —
/// and their own descendants inherit that profile, so a reader can never change the workspace.
/// That is why only **writers** block parent mutations and newly dispatched siblings: waiting
/// on readers cost hours of wall-clock time (3.5h of one 6.7h takeoff session) while adding
/// no protection.
///
/// `declared_paths` records the paths the child claimed (`owned_paths`). For a reader they act
/// as its read set: an overlapping parent write is reported in the tool result instead of
/// silently racing the reader's view of the file.
#[derive(Clone, Debug, Default)]
pub(super) struct SharedJob {
    pub(super) read_only: bool,
    pub(super) declared_paths: Vec<PathBuf>,
}

#[derive(Default)]
pub(super) struct TaskPool {
    pub(super) idle: Mutex<HashMap<u64, ParkedChild>>,
    pub(super) artifacts: Mutex<HashMap<String, modu_tools::WorktreeArtifact>>,
    job_artifacts: Mutex<HashMap<(u64, u64), Vec<String>>>,
    results: Mutex<HashMap<String, Arc<crate::task_output::TaskOutput>>>,
    shared_jobs: Mutex<HashMap<u64, SharedJob>>,
    /// Last activity per child, for `TaskControl status`: a child whose tool calls stopped
    /// reporting minutes ago is distinguishable from one that is merely quiet in the log.
    activity: Mutex<HashMap<u64, std::time::Instant>>,
    workspaces: Mutex<HashMap<(u64, u64), PathBuf>>,
    contracts: Mutex<HashMap<(u64, u64), crate::task_output::TaskResult>>,
    verification_receipts: Mutex<HashMap<(u64, u64), serde_json::Value>>,
    /// Per job revision: model rounds, tool calls and tokens the child spent.
    pub(super) job_stats: Mutex<HashMap<(u64, u64), JobStats>>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct JobStats {
    pub rounds: u32,
    pub tool_calls: u32,
    pub tokens: u64,
}

impl JobStats {
    fn add(&mut self, stats: &crate::agent::TurnStats) {
        self.rounds = self.rounds.saturating_add(stats.iterations);
        self.tool_calls = self.tool_calls.saturating_add(stats.tool_calls);
        self.tokens = self.tokens.saturating_add(
            stats
                .usage
                .prompt_tokens()
                .saturating_add(stats.usage.output_tokens),
        );
    }
}

/// Optional bound on how long a mutation waits for shared writers.
///
/// Absent or `0` keeps the historical unbounded wait: the alternative to waiting is a blocked
/// outcome the caller must retry, and a wrong bound would turn real serialization into a retry
/// loop. Set `MODU_SHARED_WAIT_LIMIT_MS` when a stuck writer should surface instead.
fn shared_wait_limit() -> Option<Duration> {
    let raw = std::env::var("MODU_SHARED_WAIT_LIMIT_MS").ok()?;
    let ms = raw.trim().parse::<u64>().ok()?;
    (ms > 0).then(|| Duration::from_millis(ms))
}

/// Restores the historical behaviour where read-only children blocked mutations as well.
fn strict_reader_wait() -> bool {
    std::env::var("MODU_SHARED_READER_WAIT").is_ok_and(|value| value.trim() == "1")
}

/// Conservative overlap test for declared paths.
///
/// Two paths may overlap when one is a prefix of the other, and when their roots are not
/// comparable (absolute against relative): the harness cannot prove they differ, and a false
/// "no overlap" would drop the notice that tells the caller to re-fingerprint reader evidence.
/// Unrelated siblings do not overlap.
fn paths_may_overlap(a: &std::path::Path, b: &std::path::Path) -> bool {
    use std::path::Component;
    let a: Vec<_> = a.components().collect();
    let b: Vec<_> = b.components().collect();
    if a.is_empty() || b.is_empty() {
        return true;
    }
    let rooted =
        |component: &Component<'_>| matches!(component, Component::RootDir | Component::Prefix(_));
    if rooted(&a[0]) != rooted(&b[0]) {
        return true;
    }
    let shared = a.len().min(b.len());
    a[..shared] == b[..shared]
}

enum VerifyCall {
    Direct(String),
    Batch(Vec<ToolCall>),
}

fn verification_receipt(args: &str, output: &str) -> Option<(String, String, String)> {
    let id = if let Some(rest) = output.strip_prefix("[verification ") {
        rest.split_once(';')?.0
    } else {
        output
            .strip_prefix("[reused verification ")?
            .split_once(']')?
            .0
    };
    (id.len() == 64 && id.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| (id.to_string(), args.to_string(), output.to_string()))
}

/// Pair observed tool receipts with their exact requests, including batch leaves.
/// A later failed action does not erase an earlier successful Verify; freshness
/// still comes from verification_is_current, never from the batch's status alone.
fn successful_verify_receipts(agent: &Agent) -> Vec<(String, String, String)> {
    let mut calls = HashMap::new();
    let mut receipts = Vec::new();
    for turn in agent.session.turns() {
        for block in turn.blocks() {
            match block {
                Block::ToolCall { id, name, args } if name.as_ref() == "Verify" => {
                    calls.insert(id.to_string(), VerifyCall::Direct(args.to_string()));
                }
                Block::ToolCall { id, name, args }
                    if matches!(name.as_ref(), "RunActions" | "UpdatePlan") =>
                {
                    let call = ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: args.clone(),
                    };
                    let recovered = if name.as_ref() == "UpdatePlan" {
                        parse_plan_args(args)
                            .ok()
                            .and_then(|plan| recover_final_nested_plan_action(&call, &plan))
                    } else {
                        None
                    };
                    if let Ok(actions) = parse_plan_actions(recovered.as_ref().unwrap_or(&call)) {
                        calls.insert(
                            id.to_string(),
                            VerifyCall::Batch(
                                actions
                                    .into_iter()
                                    .filter(|action| action.name.as_ref() == "Verify")
                                    .collect(),
                            ),
                        );
                    }
                }
                Block::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => {
                    match calls.remove(call_id.as_ref()) {
                        Some(VerifyCall::Direct(args)) if !is_error => {
                            receipts.extend(verification_receipt(&args, content));
                        }
                        Some(VerifyCall::Batch(actions)) => {
                            // A host plan reminder may follow the JSON object.
                            let Some(Ok(result)) = serde_json::Deserializer::from_str(content)
                                .into_iter::<serde_json::Value>()
                                .next()
                            else {
                                continue;
                            };
                            let Some(results) = result.get("actions").and_then(|v| v.as_array())
                            else {
                                continue;
                            };
                            for action in actions {
                                let mut matching = results.iter().filter(|result| {
                                    result.get("id").and_then(|v| v.as_str())
                                        == Some(action.id.as_ref())
                                });
                                let Some(result) = matching.next() else {
                                    continue;
                                };
                                if matching.next().is_some()
                                    || result.get("tool").and_then(|v| v.as_str()) != Some("Verify")
                                    || result.get("status").and_then(|v| v.as_str())
                                        != Some("success")
                                {
                                    continue;
                                }
                                if let Some(output) = result.get("content").and_then(|v| v.as_str())
                                {
                                    receipts
                                        .extend(verification_receipt(&action.arguments, output));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
    receipts
}

async fn latest_verify_receipt(agent: &Agent) -> Option<serde_json::Value> {
    let receipts = successful_verify_receipts(agent);
    let mut historical = None;
    for (id, args, output) in receipts.into_iter().rev().take(4) {
        let Ok(args) = serde_json::from_str(&args) else {
            continue;
        };
        let current = modu_tools::verification_is_current(&args, &agent.ctx, &id)
            .await
            .unwrap_or(false);
        const LIMIT: usize = 2048;
        let truncated = output.chars().count() > LIMIT;
        let receipt = serde_json::json!({
            "id": id,
            "current": current,
            "output": output.chars().take(LIMIT).collect::<String>(),
            "truncated": truncated,
        });
        if current {
            return Some(receipt);
        }
        if historical.is_none() {
            historical = Some(receipt);
        }
    }
    historical
}
#[derive(Default)]
struct ChildJobContract {
    structured_result: bool,
    owned_paths: Vec<PathBuf>,
    external_owned_paths: Vec<PathBuf>,
}

pub(super) struct ParkedChild {
    agent: Box<Agent>,
    worktree: Option<modu_tools::Worktree>,
    snapshot: Option<IdleSnapshot>,
    job_contract: ChildJobContract,
    /// The `model` token this child runs on (`None` = the parent's), so a
    /// restored child can be put back on the same endpoint.
    model_token: Option<String>,
    /// For a persistent snapshot: `(session compactions, turns, model)` it
    /// holds. While the live session has not been compacted since and the
    /// model (part of the snapshot header) is unchanged, the next suspend only
    /// appends the new turns instead of rewriting the whole history.
    persisted: Option<(u64, usize, String)>,
}

/// On-disk record of one child, beside its idle snapshot in
/// `<session dir>/children/<id>/`. Written each time the child goes idle.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct ChildMeta {
    pub id: u64,
    pub parent: Option<u64>,
    pub depth: u32,
    pub topic: String,
    pub agent_type: String,
    pub model: String,
    #[serde(default)]
    pub model_token: Option<String>,
    pub read_only: bool,
    /// Worktree children are shown after a restart but not reused: their
    /// checkout handle does not survive the process.
    pub isolated: bool,
    pub ok: bool,
    pub tokens: u64,
    /// `(directory name, log id)` of the latest idle snapshot.
    pub snapshot: Option<(String, String)>,
}

const CHILD_META: &str = "meta.json";
const CHILD_TRANSCRIPT: &str = "transcript.txt";
/// Same cap the TUI holds per child.
const CHILD_TRANSCRIPT_BYTES: usize = 256 * 1024;

/// Keep the tail of a transcript within the cap, on a char boundary.
fn push_bounded(transcript: &mut String, chunk: &str) {
    transcript.push_str(chunk);
    if transcript.len() > CHILD_TRANSCRIPT_BYTES {
        let mut cut = transcript.len() - CHILD_TRANSCRIPT_BYTES;
        while !transcript.is_char_boundary(cut) {
            cut += 1;
        }
        transcript.drain(..cut);
    }
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)
}
/// A failed preparation must not discard a previously reusable identity.
struct ParkedLease {
    pool: Arc<TaskPool>,
    child: Option<ParkedChild>,
}
impl std::ops::Deref for ParkedLease {
    type Target = ParkedChild;
    fn deref(&self) -> &ParkedChild {
        self.child.as_ref().expect("live child lease")
    }
}
impl std::ops::DerefMut for ParkedLease {
    fn deref_mut(&mut self) -> &mut ParkedChild {
        self.child.as_mut().expect("live child lease")
    }
}
impl Drop for ParkedLease {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            let id = child.agent.swarm_id.expect("child identity");
            {
                let mut swarm = child.agent.swarm.lock().unwrap();
                if child
                    .agent
                    .swarm_generation
                    .load(std::sync::atomic::Ordering::SeqCst)
                    != child.agent.swarm_epoch
                {
                    return;
                }
                let _ = swarm.finish(id, MemberState::Failed);
            }
            self.pool.idle.lock().unwrap().insert(id.0, child);
        }
    }
}
struct IdleSnapshot {
    log: crate::persist::SessionLog,
    directory: PathBuf,
    /// Persistent snapshot (interactive sessions): survives the process and
    /// is replaced, not deleted, by the next suspend.
    keep: bool,
}
impl std::ops::Deref for IdleSnapshot {
    type Target = crate::persist::SessionLog;
    fn deref(&self) -> &Self::Target {
        &self.log
    }
}
impl Drop for IdleSnapshot {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        let _ = std::fs::remove_file(self.log.path());
        let _ = std::fs::remove_dir(&self.directory);
    }
}
impl ParkedChild {
    async fn suspend(&mut self) -> Result<(), String> {
        // The transport session is kept: a child reused within the provider's
        // idle window continues its WebSocket chain instead of resending its
        // whole history. The provider's pool expires idle sessions itself.
        //
        // Persistent snapshot still current (no compaction since it was
        // written): append only the turns added since.
        if let (Some(snapshot), Some((compactions, written, model))) =
            (&self.snapshot, self.persisted.clone())
            && snapshot.keep
            && self.agent.session.compactions() == compactions
            && self.agent.session.turns().count() >= written
            && self.agent.config.model == model
        {
            let empty = Session::new(self.agent.config.context_window)
                .with_policy(self.agent.config.compaction)
                .with_cache_rates(self.agent.config.cache_rates());
            let session = std::mem::replace(&mut self.agent.session, empty);
            let log = snapshot.log.clone();
            let (session, result) = tokio::task::spawn_blocking(move || {
                let result = session
                    .turns()
                    .skip(written)
                    .try_for_each(|turn| log.append(turn));
                (session, result)
            })
            .await
            .map_err(|e| e.to_string())?;
            return match result {
                Ok(()) => {
                    self.persisted = None;
                    Ok(())
                }
                Err(error) => {
                    self.agent.session = session;
                    Err(error.to_string())
                }
            };
        }
        self.snapshot = None;
        let empty = Session::new(self.agent.config.context_window)
            .with_policy(self.agent.config.compaction)
            .with_cache_rates(self.agent.config.cache_rates());
        let session = std::mem::replace(&mut self.agent.session, empty);
        let header = crate::persist::SessionHeader::new(
            crate::persist::new_session_id(),
            self.agent.ctx.cwd.to_string_lossy(),
            &self.agent.config.model,
            self.agent.config.protocol.as_str(),
        );
        let persist = self
            .agent
            .children_root()
            .zip(self.agent.swarm_id)
            .map(|(root, id)| root.join(id.0.to_string()));
        let (session, result) = tokio::task::spawn_blocking(move || {
            let result = (|| {
                let dir = match &persist {
                    Some(child_dir) => {
                        std::fs::create_dir_all(child_dir)?;
                        child_dir.join(format!("snap-{}", header.id))
                    }
                    None => std::env::temp_dir().join(format!("modu-child-{}", header.id)),
                };
                // A fresh private directory prevents pre-existing PID paths or
                // symlinks from exposing an idle conversation snapshot.
                let mut builder = std::fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(&dir)?;
                let log = match crate::persist::SessionLog::open(&dir, header) {
                    Ok(log) => log,
                    Err(error) => {
                        let _ = std::fs::remove_dir(&dir);
                        return Err(error);
                    }
                };
                let snapshot = IdleSnapshot {
                    log,
                    directory: dir.clone(),
                    keep: persist.is_some(),
                };
                for turn in session.turns() {
                    snapshot.append(turn)?;
                }
                // The new snapshot is complete; older ones are history.
                if let Some(child_dir) = &persist
                    && let Ok(entries) = std::fs::read_dir(child_dir)
                {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path != dir && entry.file_name().to_string_lossy().starts_with("snap-") {
                            let _ = std::fs::remove_dir_all(&path);
                        }
                    }
                }
                Ok::<_, std::io::Error>(snapshot)
            })();
            (session, result)
        })
        .await
        .map_err(|e| e.to_string())?;
        match result {
            Ok(log) => {
                self.snapshot = Some(log);
                Ok(())
            }
            Err(error) => {
                self.agent.session = session;
                Err(error.to_string())
            }
        }
    }
    async fn restore(&mut self) -> Result<(), String> {
        if let Some(log) = &self.snapshot {
            let source = log.log.clone();
            let restored = tokio::task::spawn_blocking(move || source.load_all())
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            if restored.skipped != 0 || restored.dangling != 0 {
                return Err("child snapshot is incomplete; refusing partial restore".into());
            }
            let header = restored.header.ok_or("child snapshot header missing")?;
            if header.model != self.agent.config.model
                || header.protocol != self.agent.config.protocol.as_str()
                || std::path::Path::new(&header.cwd) != self.agent.ctx.cwd
            {
                return Err("child snapshot execution contract changed".into());
            }
            for turn in restored.turns {
                self.agent.session.push(turn);
            }
            if log.keep {
                // Stays: the next suspend extends it.
                self.persisted = Some((
                    self.agent.session.compactions(),
                    self.agent.session.turns().count(),
                    self.agent.config.model.clone(),
                ));
                return Ok(());
            }
            let _ = std::fs::remove_file(log.path());
            self.snapshot = None;
        }
        Ok(())
    }
}

/// What a `model` token means for one child.
enum ChildModel {
    /// Keep the parent's model; the note says why a token was not applied.
    Inherit(Option<String>),
    /// A saved `/model` profile (its own endpoint and credentials).
    Profile(Box<crate::models::ModelProfile>),
    /// A saved `/pool` subscription failover group.
    Group(Arc<crate::failover::FailoverRouter>),
    /// A model id on the parent's endpoint.
    RawId(String),
}

fn resolve_child_model(token: &str, current: &crate::Config) -> ChildModel {
    resolve_child_model_in(token, current, &crate::ModelStore::open_default())
}

fn resolve_child_model_in(
    token: &str,
    current: &crate::Config,
    store: &crate::ModelStore,
) -> ChildModel {
    let token = token.trim();
    if token.is_empty() || token.eq_ignore_ascii_case("inherit") {
        return ChildModel::Inherit(None);
    }
    // Saved profiles only: a preset has no credentials of its own.
    if let Some(profile) = store
        .profiles()
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(token))
    {
        return ChildModel::Profile(Box::new(profile.clone()));
    }
    if let Some(group) = store.get_group(token)
        && let Ok(router) = store.build_router(group)
    {
        return ChildModel::Group(router);
    }
    // Legacy definitions may say `sonnet` / `opus` / `haiku`. Map them onto a
    // saved profile or the current endpoint's family; never send the bare
    // alias to an endpoint that would reject it.
    let alias = token.to_ascii_lowercase();
    if matches!(alias.as_str(), "sonnet" | "opus" | "haiku" | "fable") {
        if current.model.to_ascii_lowercase().contains(&alias) {
            return ChildModel::Inherit(None);
        }
        if let Some(profile) = store
            .profiles()
            .iter()
            .find(|p| p.model.to_ascii_lowercase().contains(&alias))
        {
            return ChildModel::Profile(Box::new(profile.clone()));
        }
        return ChildModel::Inherit(Some(format!(
            "model alias `{token}` matches no saved /model profile; the child uses {}",
            current.model
        )));
    }
    ChildModel::RawId(token.to_string())
}

impl Agent {
    /// Bring back the children a resumed session left on disk.
    ///
    /// Their records move from the old session directory to this one (resume
    /// starts a new log), every child is re-registered with the swarm under its
    /// old id, and each one with an idle snapshot becomes reusable again
    /// (`reuse_agent_id`, `TaskControl followup`). Grandchildren are restored
    /// into their parent child. Records that cannot be read are skipped.
    pub(super) fn restore_children(&mut self, old_session_dir: &std::path::Path) {
        let Some(root) = self.children_root() else {
            return;
        };
        let old = old_session_dir.join("children");
        if old.is_dir() && !root.exists() {
            if let Some(parent) = root.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::rename(&old, &root);
        }
        let Ok(entries) = std::fs::read_dir(&root) else {
            return;
        };
        let mut metas: Vec<(ChildMeta, String)> = entries
            .flatten()
            .filter_map(|entry| {
                let dir = entry.path();
                let meta: ChildMeta =
                    serde_json::from_slice(&std::fs::read(dir.join(CHILD_META)).ok()?).ok()?;
                (meta.id.to_string() == entry.file_name().to_string_lossy()).then_some(())?;
                let transcript =
                    std::fs::read_to_string(dir.join(CHILD_TRANSCRIPT)).unwrap_or_default();
                Some((meta, transcript))
            })
            .collect();
        metas.sort_by_key(|(m, _)| m.id);
        self.restored_subagents = metas
            .iter()
            .map(|(m, transcript)| modu_protocol::SubagentUpdate::Restored {
                id: m.id,
                parent: m.parent,
                depth: m.depth,
                topic: m.topic.clone(),
                agent_type: m.agent_type.clone(),
                ok: m.ok,
                tokens: m.tokens,
                transcript: transcript.clone(),
            })
            .collect();
        let metas: Vec<ChildMeta> = metas.into_iter().map(|(m, _)| m).collect();
        self.restore_parked(&root, &metas, None);
    }

    fn restore_parked(&mut self, root: &std::path::Path, metas: &[ChildMeta], parent: Option<u64>) {
        for meta in metas.iter().filter(|m| m.parent == parent) {
            let id = AgentId(meta.id);
            if let Ok(mut swarm) = self.swarm.lock() {
                swarm.restore_member(id, parent.map(AgentId), meta.depth, &meta.topic);
            }
            let Some((snap_dir, log_id)) = &meta.snapshot else {
                continue;
            };
            if meta.isolated {
                continue;
            }
            let directory = root.join(meta.id.to_string()).join(snap_dir);
            let Ok(log) = crate::persist::SessionLog::open_existing(&directory, log_id) else {
                continue;
            };
            let Ok(mut child) = self.make_restored_child(id) else {
                continue;
            };
            if meta.read_only {
                let allowed = ToolProfile::JobReadOnly.allowed();
                let remove: Vec<_> = child
                    .tools
                    .specs()
                    .iter()
                    .filter(|spec| !allowed.iter().any(|t| t.name() == spec.name.as_ref()))
                    .map(|spec| spec.name.to_string())
                    .collect();
                for name in remove {
                    child.tools.remove(&name);
                }
                child.profile = ToolProfile::JobReadOnly;
                child.tool_catalog = crate::tool_catalog::ToolCatalog::from_env();
            }
            if let Some(def) = self.agent_defs.get(&meta.agent_type) {
                child.tool_filter = crate::agent_defs::ToolFilter::from_def(def).map(Arc::new);
                if let Some(turns) = def.max_turns {
                    child.config.max_rounds = Some(turns);
                }
            }
            if let Some(token) = &meta.model_token {
                match resolve_child_model(token, &child.config) {
                    ChildModel::Inherit(_) => {}
                    ChildModel::Group(router) => {
                        if child.apply_failover_group(router).is_ok() {
                            child.cache_key = None;
                        }
                    }
                    ChildModel::Profile(profile) => {
                        if child.retarget(profile.apply_to(&child.config)).is_ok() {
                            child.cache_key = None;
                        }
                    }
                    ChildModel::RawId(model) => {
                        let mut config = child.config.clone();
                        config.model = model;
                        if child.retarget(config).is_ok() {
                            child.cache_key = None;
                        }
                    }
                }
            }
            child.agent_tag = Some(modu_protocol::AgentTag {
                id: meta.id,
                topic: meta.topic.clone(),
                agent_type: meta.agent_type.clone(),
            });
            child.restore_parked(root, metas, Some(meta.id));
            self.task_pool.idle.lock().unwrap().insert(
                meta.id,
                ParkedChild {
                    agent: Box::new(child),
                    worktree: None,
                    snapshot: Some(IdleSnapshot {
                        log,
                        directory,
                        keep: true,
                    }),
                    job_contract: ChildJobContract::default(),
                    model_token: meta.model_token.clone(),
                    persisted: None,
                },
            );
        }
    }

    /// Tests: point every parked child (restored ones included) at `provider`.
    #[cfg(test)]
    pub(super) fn set_idle_providers(&self, provider: Arc<dyn Provider>) {
        for child in self.task_pool.idle.lock().unwrap().values_mut() {
            child.agent.provider = Arc::clone(&provider);
        }
    }

    pub(super) fn bounded_tool_content(&self, content: &Arc<str>) -> Arc<str> {
        if self.config.compaction_latency.is_none()
            || content.len() <= 32 * 1024
            || self.tools.get("TaskControl").is_none()
        {
            return content.clone();
        }
        use sha2::{Digest, Sha256};
        let id = format!("tool-result:{:x}", Sha256::digest(content.as_bytes()));
        let mut stored = self.task_pool.results.lock().unwrap();
        if !stored.contains_key(&id) {
            // Bound the extra artifact set; preserve raw history when admission or IO fails.
            if stored.len() >= 128 {
                return content.clone();
            }
            let Ok(artifact) = crate::task_output::TaskOutput::save(content) else {
                return content.clone();
            };
            stored.insert(id.clone(), Arc::new(artifact));
        }
        let artifact = stored.get(&id).expect("inserted result artifact");
        format!("[Bounded tool result; full original retained in session history. Use TaskControl action=result artifact_id={id} offset=0 limit=8192; total_chars={}]\n{}", artifact.chars, artifact.preview).into()
    }

    #[cfg(test)]
    async fn validate_task_result(
        &self,
        text: &str,
    ) -> Result<crate::task_output::TaskResult, String> {
        self.validate_task_result_for_outputs(text, &[], false)
            .await
    }

    async fn validate_task_result_for_outputs(
        &self,
        text: &str,
        external_owned_paths: &[PathBuf],
        nonisolated_task: bool,
    ) -> Result<crate::task_output::TaskResult, String> {
        let result = crate::task_output::TaskResult::parse(text)?;
        if self.has_pending_work() {
            return Err("TaskResult has uncollected background work".into());
        }
        if !result.unfinished.is_empty() {
            return Err("TaskResult contains unfinished work".into());
        }
        let root = self.ctx.cwd.canonicalize().map_err(|e| e.to_string())?;
        for file in &result.files {
            let path = self
                .ctx
                .cwd
                .join(file)
                .canonicalize()
                .map_err(|e| format!("TaskResult file {file}: {e}"))?;
            let authorized_external_output = self.ctx.permissions.check_write(&path).is_allowed()
                && external_owned_paths
                    .iter()
                    .any(|owned| path.starts_with(owned));
            // Read-only files are source evidence, not output deliveries. Use
            // the actual tool profile and host isolation, never model claims.
            // canonicalize above ensures symlinks are checked at their target.
            let authorized_external_source = nonisolated_task
                && self.profile == ToolProfile::JobReadOnly
                && path.is_file()
                && self.ctx.permissions.check_read(&path).is_allowed();
            if (!path.starts_with(&root)
                && !authorized_external_output
                && !authorized_external_source)
                || self
                    .ctx
                    .permissions
                    .check_read(&path)
                    .block_reason()
                    .is_some()
            {
                return Err(format!(
                    "TaskResult file is outside the readable task output scope or lacks required permission: {file}"
                ));
            }
        }
        let verified: HashMap<_, _> = successful_verify_receipts(self)
            .into_iter()
            .map(|(id, args, _)| (id, args))
            .collect();
        for evidence in &result.verification {
            let args = verified
                .get(&evidence.id)
                .ok_or("TaskResult cites an unknown or unsuccessful verification")?;
            let args =
                serde_json::from_str(args).map_err(|e| format!("verification recipe: {e}"))?;
            if !modu_tools::verification_is_current(&args, &self.ctx, &evidence.id).await? {
                return Err(
                    "TaskResult verification is stale or cannot certify current inputs/outputs"
                        .into(),
                );
            }
        }
        Ok(result)
    }

    pub(super) fn task_artifacts(&self, id: u64, revision: u64) -> Vec<String> {
        self.task_pool
            .job_artifacts
            .lock()
            .unwrap()
            .get(&(id, revision))
            .cloned()
            .unwrap_or_default()
    }
    pub(super) fn idle_child_ids(&self) -> Vec<u64> {
        let mut ids: Vec<_> = self
            .task_pool
            .idle
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }

    pub fn root_subagent_limit(&self) -> usize {
        self.swarm.lock().map(|s| s.root_limit()).unwrap_or(3)
    }
    pub fn set_root_subagent_limit(&self, limit: usize) -> usize {
        self.swarm
            .lock()
            .map(|mut s| s.set_root_limit(limit))
            .unwrap_or(3)
    }

    pub(super) fn consume_task_messages(&mut self) -> bool {
        let messages: Vec<_> = self.task_messages.lock().unwrap().drain(..).collect();
        if messages.is_empty() {
            return false;
        }
        self.push_turn(Turn::user(format!(
            "[Parent updates at a safe execution boundary]\n{}",
            messages.join("\n\n")
        )));
        true
    }

    pub(super) fn consume_task_completions(&mut self) -> bool {
        let ready = self.background.take_completed();
        let mut notices = Vec::new();
        for snapshot in ready {
            if self.pending_background.lock().unwrap().remove(&snapshot.id) {
                notices.push(self.task_receipt(&snapshot, true, 0, 4096));
            }
        }
        if notices.is_empty() {
            return false;
        }
        self.push_turn(Turn::user(format!("[Background task results; inspect referenced artifacts when more detail is needed]\n{}", notices.join("\n"))));
        true
    }

    pub(super) fn deliver_task_completion(&mut self, snapshot: &TaskSnapshot) {
        if self.pending_background.lock().unwrap().remove(&snapshot.id) {
            self.push_turn(Turn::user(format!(
                "[Background task result]\n{}",
                self.task_receipt(snapshot, true, 0, 4096)
            )));
        }
    }

    /// Workflow may retain an older revision after this identity is reused.
    /// Only advertise a full-result handle that is actually registered.
    pub(super) fn stored_task_result_id(&self, snapshot: &TaskSnapshot) -> Option<String> {
        let id = format!("result:{}:{}", snapshot.id, snapshot.revision);
        self.task_pool
            .results
            .lock()
            .unwrap()
            .contains_key(&id)
            .then_some(id)
    }

    pub(super) fn task_receipt(
        &self,
        snapshot: &TaskSnapshot,
        include_output: bool,
        offset: usize,
        limit: usize,
    ) -> String {
        // A settled job may have been canceled and dropped its child session.
        // Only a parked session can satisfy followup/reuse_agent_id.
        let reusable_session = snapshot.settled
            && snapshot.cleanup.result().is_ok()
            && self
                .task_pool
                .idle
                .lock()
                .unwrap()
                .contains_key(&snapshot.id);
        let result_id = format!("result:{}:{}", snapshot.id, snapshot.revision);
        let stored = self.task_pool.results.lock().unwrap();
        let artifact = stored.get(&result_id);
        let readable_result_id = artifact.map(|_| result_id.as_str());
        let next = if !snapshot.settled {
            "Continue independent work; wait_any receives the next completion."
        } else if artifact.is_none() && reusable_session {
            "No saved full-result handle is available. Inspect this outcome or followup to reuse this agent."
        } else if artifact.is_none() {
            "This task has no saved full result or reusable session; omit reuse_agent_id when a new child slot is available, or reuse a different completed child."
        } else if reusable_session {
            "Use result for details or followup to reuse this agent."
        } else {
            "Use result for details. This task has no reusable session; omit reuse_agent_id when starting a new Task."
        };
        let full = artifact
            .map(|a| a.preview.as_str())
            .or(snapshot.output.as_deref())
            .unwrap_or_default();
        let total = artifact.map_or_else(|| full.chars().count(), |a| a.chars);
        let output = include_output.then(|| {
            if offset == 0 && total > limit {
                crate::task_output::handoff_preview(full)
            } else {
                full.chars().skip(offset).take(limit).collect::<String>()
            }
        });
        let workspace = self
            .task_pool
            .workspaces
            .lock()
            .unwrap()
            .get(&(snapshot.id, snapshot.revision))
            .cloned();
        let contract = self
            .task_pool
            .contracts
            .lock()
            .unwrap()
            .get(&(snapshot.id, snapshot.revision))
            .cloned();
        let mut receipt = serde_json::json!({"task_id":snapshot.id,"agent_id":snapshot.id,"revision":snapshot.revision,
            "status":snapshot.status.as_str(),"settled":snapshot.settled,
            "cleanup_status":snapshot.cleanup.status.as_str(),"cleanup_confirmed":snapshot.cleanup.result().is_ok(),
            "cleanup_errors":snapshot.cleanup.errors,"reusable_session":reusable_session,"result_id":readable_result_id,
            "workspace":workspace,"result_contract":contract,"evidence_authority":"host status and current Verify fingerprints; narrative evidence is model-reported",
            "output":output,"offset":offset,"total_chars":total,
            "truncated": include_output && total > offset.saturating_add(limit),
            "artifact_ids":self.task_artifacts(snapshot.id,snapshot.revision),
            "next":next});
        receipt["started_at_ms"] = serde_json::json!(
            snapshot
                .started_at
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis())
                .unwrap_or_default()
        );
        receipt["elapsed_ms"] = serde_json::json!(
            std::time::SystemTime::now()
                .duration_since(snapshot.started_at)
                .map(|elapsed| elapsed.as_millis())
                .unwrap_or_default()
        );
        if let Some(idle) = self.idle_ms(snapshot.id) {
            receipt["idle_ms"] = serde_json::json!(idle);
        }
        if let Some(stats) = self
            .task_pool
            .job_stats
            .lock()
            .unwrap()
            .get(&(snapshot.id, snapshot.revision))
        {
            receipt["rounds"] = serde_json::json!(stats.rounds);
            receipt["tool_calls"] = serde_json::json!(stats.tool_calls);
            receipt["tokens"] = serde_json::json!(stats.tokens);
        }
        if !snapshot.settled {
            // A quiet log is not a dead child: keep the existing "keep working / wait_any"
            // guidance and add elapsed + idle so the model stops restarting a task that is
            // merely waiting on a command or a provider stream.
            let previous = receipt["next"].as_str().unwrap_or_default().to_string();
            receipt["next"] = serde_json::json!(format!(
                "{previous} Still running: elapsed {}s{}. Check idle_ms before assuming it is stuck, and do not start a duplicate task.",
                std::time::SystemTime::now()
                    .duration_since(snapshot.started_at)
                    .map(|elapsed| elapsed.as_secs())
                    .unwrap_or_default(),
                self.idle_ms(snapshot.id)
                    .map(|idle| format!(", last activity {}s ago", idle / 1000))
                    .unwrap_or_default()
            ));
        }
        if snapshot.settled
            && let Some(verified) = self
                .task_pool
                .verification_receipts
                .lock()
                .unwrap()
                .get(&(snapshot.id, snapshot.revision))
                .cloned()
        {
            receipt["verification_receipt"] = verified;
            receipt["evidence_authority"] = "verification_receipt is observed tool output; current=true certifies present inputs/outputs, current=false is historical only; narrative is model-reported".into();
        }
        receipt.to_string()
    }

    /// Ids of shared (non-worktree) children that are currently read-only.
    fn shared_reader_ids(&self) -> Vec<u64> {
        self.task_pool
            .shared_jobs
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, job)| job.read_only)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Ids of shared (non-worktree) children that can still mutate the workspace.
    fn shared_writer_ids(&self) -> Vec<u64> {
        self.task_pool
            .shared_jobs
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, job)| !job.read_only)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Read-only children whose declared read set may overlap the paths about to be written.
    fn readers_overlapping(&self, targets: Option<&[std::path::PathBuf]>) -> Vec<u64> {
        let Some(targets) = targets.filter(|targets| !targets.is_empty()) else {
            return Vec::new();
        };
        self.task_pool
            .shared_jobs
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, job)| job.read_only)
            .filter(|(_, job)| {
                job.declared_paths
                    .iter()
                    .any(|read| targets.iter().any(|write| paths_may_overlap(read, write)))
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// Wait until every listed shared job has settled.
    async fn wait_shared_settled(&self, ids: Vec<u64>) -> Result<(), String> {
        for id in ids {
            loop {
                let snapshot = self
                    .background
                    .wait(id, Duration::from_secs(5))
                    .await
                    .map_err(|e| e.to_string())?;
                if snapshot.settled {
                    snapshot.cleanup.result()?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// Shared jobs a newly dispatched child must wait for before it starts.
    ///
    /// A reader must not start while a writer is mid-flight; a writer does **not** wait for
    /// readers (they cannot write), and writer/writer conflicts are already expressed by the
    /// workflow scheduler through `owned_paths`. `MODU_SHARED_READER_WAIT=1` restores the
    /// strict order where writers also queue behind readers.
    fn shared_jobs_before_dispatch(&self, read_only: bool) -> Vec<u64> {
        if read_only {
            self.shared_writer_ids()
        } else if strict_reader_wait() {
            self.shared_reader_ids()
        } else {
            Vec::new()
        }
    }

    /// Record that `id` (the root session or a child) just did something.
    pub(super) fn note_activity(&self, id: u64) {
        self.task_pool
            .activity
            .lock()
            .unwrap()
            .insert(id, std::time::Instant::now());
    }

    /// Milliseconds since the last observed activity for `id`, when one was observed.
    fn idle_ms(&self, id: u64) -> Option<u128> {
        self.task_pool
            .activity
            .lock()
            .unwrap()
            .get(&id)
            .map(|at| at.elapsed().as_millis())
    }

    /// Heartbeat for `TaskControl status`, keyed by the caller's own child identity.
    pub(super) fn report_agent_activity(&self) {
        if let Some(id) = self.swarm_id {
            self.note_activity(id.0);
        }
    }

    /// True while a shared (non-worktree) child that can still change the workspace is
    /// unfinished. Used to keep plan nudges quiet during legitimate waves.
    pub(super) fn shared_work_outstanding(&self) -> bool {
        let ids: Vec<u64> = self
            .task_pool
            .shared_jobs
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect();
        ids.into_iter().any(|id| {
            self.background
                .status(id)
                .is_ok_and(|snapshot| !snapshot.settled || snapshot.cleanup.result().is_err())
        })
    }

    /// Wait before a parent mutation in the shared workspace.
    ///
    /// Only **write-capable** shared children block it. A read-only child cannot change the
    /// workspace (see `SharedJob`), so waiting on readers was pure wall clock. An overlapping
    /// reader is reported through `progress` instead of waited on, so its evidence can be
    /// re-fingerprinted; `MODU_SHARED_READER_WAIT=1` restores the strict wait.
    ///
    /// Returns `Some(report)` when the optional `MODU_SHARED_WAIT_LIMIT_MS` bound expired. The
    /// caller must then **not execute** the mutation: the report is a blocked outcome, never a
    /// silent success.
    pub(super) async fn wait_shared_writers(
        &self,
        targets: Option<&[std::path::PathBuf]>,
        progress: &mut (dyn FnMut(&str) + Send),
    ) -> Option<String> {
        let overlapping = self.readers_overlapping(targets);
        if !overlapping.is_empty() {
            progress(&format!(
                "[shared workspace] {} read-only child(ren) ({}) declare a read set overlapping this write; readers cannot write, so the write proceeds. Re-fingerprint any evidence they produced from the affected paths.",
                overlapping.len(),
                overlapping
                    .iter()
                    .map(|id| format!("agent {id}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let mut pending = self.shared_writer_ids();
        if strict_reader_wait() {
            pending.extend(self.shared_reader_ids());
        }
        if pending.is_empty() {
            return None;
        }
        let limit = shared_wait_limit();
        let started = std::time::Instant::now();
        let mut next_notice = Duration::from_secs(30);
        for id in pending {
            loop {
                if let Ok(snapshot) = self.background.status(id)
                    && snapshot.settled
                {
                    if let Err(error) = snapshot.cleanup.result() {
                        return Some(error);
                    }
                    break;
                }
                let _ = self.background.wait(id, Duration::from_secs(5)).await;
                let elapsed = started.elapsed();
                if elapsed >= next_notice {
                    progress(&format!(
                        "[shared workspace] waiting for shared job {id} to settle ({:.0}s elapsed{})",
                        elapsed.as_secs_f64(),
                        limit
                            .map(|limit| format!(", limit {:.0}s", limit.as_secs_f64()))
                            .unwrap_or_default()
                    ));
                    next_notice += Duration::from_secs(30);
                }
                if let Some(limit) = limit
                    && elapsed >= limit
                {
                    return Some(format!(
                        "[blocked by shared workspace] shared job {id} is still running after {:.0}s, so this call was NOT executed. Collect it with TaskControl (status/wait) or continue with read-only work, then retry.",
                        elapsed.as_secs_f64()
                    ));
                }
            }
        }
        None
    }

    pub(super) async fn task_control(&self, call: &ToolCall) -> ToolOutcome {
        let result: Result<String,String> = async {
            let args: serde_json::Value = serde_json::from_str(&call.arguments).map_err(|e|e.to_string())?;
            let action = args["action"].as_str().ok_or("missing action")?;
            if action == "result" && let Some(key)=args["artifact_id"].as_str() {
                let offset=args["offset"].as_u64().unwrap_or(0) as usize;
                let limit=args["limit"].as_u64().unwrap_or(8192).clamp(1,65536) as usize;
                let artifact=self.task_pool.results.lock().unwrap().get(key).cloned();
                if let Some(artifact)=artifact {
                    let total=artifact.chars;
                    let output=tokio::task::spawn_blocking(move ||artifact.read(offset,limit)).await.map_err(|e|e.to_string())?.map_err(|e|e.to_string())?;
                    return Ok(serde_json::json!({"artifact_id":key,"output":output,"offset":offset,"total_chars":total,"truncated":total>offset.saturating_add(limit)}).to_string());
                }
                let artifact=self.task_pool.artifacts.lock().unwrap().get(key).cloned().ok_or("unknown artifact in this parent session")?;
                let total=artifact.patch.chars().count();
                return Ok(serde_json::json!({"artifact_id":key,"scope":artifact.scope,"base_tree":artifact.base_tree,"result_tree":artifact.result_tree,
                    "patch":artifact.patch.chars().skip(offset).take(limit).collect::<String>(),"offset":offset,"total_chars":total,"truncated":total>offset.saturating_add(limit)}).to_string());
            }
            let duration = Duration::from_millis(args.get("wait_ms").map(|v|v.as_u64().filter(|n|*n<=60_000).ok_or("wait_ms must be 0..60000")).transpose()?.unwrap_or(30_000));
            if action == "wait_any" {
                let ids = match args.get("task_ids") {
                    Some(v) => v.as_array().ok_or("task_ids must be an array")?.iter().map(|v|v.as_u64().ok_or("task_ids must contain integers")).collect::<Result<Vec<_>,_>>()?,
                    None => self.pending_background.lock().unwrap().iter().copied().collect(),
                };
                for id in &ids { self.background.status(*id).map_err(|e|e.to_string())?; }
                return match self.background.wait_any(&ids,duration).await {
                    Some(snapshot) => { self.pending_background.lock().unwrap().remove(&snapshot.id); Ok(self.task_receipt(&snapshot,true,0,4096)) },
                    None => Ok(serde_json::json!({"status":"waiting","task_ids":ids}).to_string()),
                };
            }
            let parse_id = |value: &serde_json::Value| {
                value.as_u64().or_else(|| value.as_str().and_then(|s| s.parse::<u64>().ok()))
            };
            if action == "status" && args.get("task_id").is_none() {
                let ids = match args.get("task_ids") {
                    Some(value) => value.as_array().ok_or("task_ids must be an array")?
                        .iter().map(|value| parse_id(value).ok_or("task_ids must contain unsigned task IDs"))
                        .collect::<Result<Vec<_>, _>>()?,
                    None => self.background.all_ids(),
                };
                let receipts: Vec<_> = ids.iter().map(|id| match self.background.status(*id) {
                    Ok(snapshot) => serde_json::from_str::<serde_json::Value>(&self.task_receipt(&snapshot, false, 0, 4096)).unwrap_or_default(),
                    Err(error) => serde_json::json!({"task_id":id,"error":error.to_string()}),
                }).collect();
                return Ok(serde_json::json!({"tasks":receipts}).to_string());
            }
            let id = parse_id(&args["task_id"]).ok_or("task_id must be an unsigned integer or decimal string")?;
            if action == "followup" {
                let message = args["message"].as_str().filter(|s|!s.trim().is_empty()).ok_or("followup requires a nonempty message")?;
                let mut task = serde_json::json!({"prompt":message,"reuse_agent_id":id,"background":true});
                if let Some(artifacts)=args.get("artifacts") {task["artifacts"]=artifacts.clone();}
                return self.launch_child(task,&mut String::new()).await;
            }
            let snapshot = match action {
                "status" | "result" => self.background.status(id),
                "wait" => self.background.wait(id,duration).await,
                "cancel" => {self.background.cancel(id).map_err(|e|e.to_string())?;self.background.wait(id,Duration::from_secs(60)).await},
                "send" => {
                    let message = args["message"].as_str().filter(|s|!s.trim().is_empty()).ok_or("send requires a nonempty message")?;
                    let mode = match args["mode"].as_str().unwrap_or("queue") {
                        "queue"=>DeliveryMode::Queue,"steer"=>DeliveryMode::Steer,"interrupt"=>DeliveryMode::Interrupt,
                        _=>return Err("mode must be queue, steer or interrupt".into()),
                    };
                    self.background.deliver(id,message.to_owned(),mode).await.map_err(|e|e.to_string())?;
                    self.background.status(id)
                }
                _=>return Err("action must be status, result, wait, wait_any, followup, send or cancel".into()),
            }.map_err(|e|e.to_string())?;
            let include = args["include_output"].as_bool().unwrap_or(matches!(action,"wait"|"result"|"cancel"));
            if snapshot.settled && include { self.pending_background.lock().unwrap().remove(&id); }
            let offset = args["offset"].as_u64().unwrap_or(0) as usize;
            let limit = args["limit"].as_u64().unwrap_or(8192).clamp(1,65536) as usize;
            let mut receipt = self.task_receipt(&snapshot,include,offset,limit);
            if action == "result" && include {
                let result_id = format!("result:{}:{}",id,snapshot.revision);
                let artifact = self.task_pool.results.lock().unwrap().get(&result_id).cloned();
                if let Some(artifact) = artifact {
                    let output = tokio::task::spawn_blocking(move ||artifact.read(offset,limit)).await.map_err(|e|e.to_string())?.map_err(|e|e.to_string())?;
                    let mut value: serde_json::Value=serde_json::from_str(&receipt).map_err(|e|e.to_string())?;
                    value["output"]=output.into();receipt=value.to_string();
                }
            }
            Ok(receipt)
        }.await;
        match result {
            Ok(body) => ToolOutcome::ok(call.id.clone(), body),
            Err(e) => ToolOutcome::error(call.id.clone(), e),
        }
    }

    pub(super) async fn launch_child(
        &self,
        args: serde_json::Value,
        sink: &mut String,
    ) -> Result<String, String> {
        self.cleanup_fence()?;
        {
            let _swarm = self.swarm.lock().unwrap();
            if self
                .swarm_generation
                .load(std::sync::atomic::Ordering::SeqCst)
                != self.swarm_epoch
            {
                return Err("agent belongs to a previous session".into());
            }
        }
        let mut prompt = args["prompt"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or("prompt must be nonempty")?
            .to_owned();
        // From the caller's words, before any preamble is wrapped around them.
        let topic = task_topic(&prompt);
        let requested_type = args
            .get("subagent_type")
            .filter(|v| !v.is_null())
            .map(|v| v.as_str().ok_or("subagent_type must be a string"))
            .transpose()?
            .map(str::trim)
            .filter(|t| !t.is_empty());
        let def = match requested_type {
            Some(name) => self.agent_defs.get(name).cloned().ok_or_else(|| {
                format!(
                    "unknown subagent_type `{name}`; available: {}",
                    self.agent_defs.names().join(", ")
                )
            })?,
            None => self
                .agent_defs
                .get(crate::agent_defs::DEFAULT_TYPE)
                .cloned()
                .expect("the default type is built in"),
        };
        let requested_model = args
            .get("model")
            .filter(|v| !v.is_null())
            .map(|v| v.as_str().ok_or("model must be a string"))
            .transpose()?
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_owned);
        let requested_effort = args
            .get("effort")
            .filter(|v| !v.is_null())
            .map(|v| {
                v.as_str()
                    .and_then(modu_core::Effort::parse)
                    .ok_or("effort must be one of the listed levels")
            })
            .transpose()?;
        let reuse_hint = args
            .get("reuse_agent_id")
            .and_then(|v| v.as_u64())
            .filter(|id| *id > 0);
        if !self.hooks.subagent_start.is_empty() {
            let payload = serde_json::json!({
                "agent_id": reuse_hint,
                "agent_type": def.name,
                "topic": topic,
                "prompt": prompt,
                "cwd": self.ctx.cwd,
                "background": args["background"].as_bool().unwrap_or(def.background),
            });
            match self.hooks.subagent_start(&payload, &self.ctx.cwd).await {
                crate::hooks::StartDecision::Block { reason } => {
                    return Err(format!("A SubagentStart hook refused this child: {reason}"));
                }
                crate::hooks::StartDecision::Proceed {
                    context: Some(context),
                } => {
                    prompt = format!("{prompt}\n\n[Context from a SubagentStart hook]\n{context}");
                }
                crate::hooks::StartDecision::Proceed { context: None } => {}
            }
        }
        let mut owned_paths = Vec::new();
        if let Some(paths) = args.get("owned_paths") {
            let paths = paths
                .as_array()
                .ok_or("owned_paths must be an array")?
                .iter()
                .map(|path| {
                    path.as_str()
                        .map(str::to_owned)
                        .ok_or("owned_paths must contain strings")
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mut node = modu_core::TaskNode::new("child", prompt.clone());
            node.owned_paths = paths.clone();
            modu_core::TaskGraph::new(vec![node]).map_err(|e| e.to_string())?;
            owned_paths = paths.iter().map(PathBuf::from).collect::<Vec<_>>();
        }
        let mut structured_result = match args
            .get("result_format")
            .filter(|v| !v.is_null())
            .map(|v| v.as_str().ok_or("result_format must be a string"))
            .transpose()?
            .unwrap_or("text")
        {
            "text" => false,
            "task_result" => true,
            _ => return Err("result_format must be text or task_result".into()),
        };
        let background = args["background"].as_bool().unwrap_or(def.background);
        // Child identities start at 1; zero is a compatibility sentinel for
        // providers that fill every optional numeric field instead of omitting it.
        let reused = args
            .get("reuse_agent_id")
            .filter(|value| !value.is_null())
            .map(|value| value.as_u64().ok_or("reuse_agent_id must be null or a non-negative integer; omit it or use 0 to create a new child"))
            .transpose()?
            .filter(|id| *id > 0);
        let mode = parse_context_mode(args.get("context").and_then(|v| v.as_str()))?;
        let context_budget = args
            .get("context_budget_tokens")
            .map(|v| {
                v.as_u64()
                    .filter(|n| *n <= 64000)
                    .ok_or("context_budget_tokens must be 0..64000")
            })
            .transpose()?
            .unwrap_or(16000);
        let isolated = parse_isolation(args.get("isolation").and_then(|v| v.as_str()))?
            || (args.get("isolation").is_none_or(|v| v.is_null())
                && reused.is_none()
                && def.worktree);
        let requested_read_only = args
            .get("read_only")
            .map(|v| v.as_bool().ok_or("read_only must be a boolean"))
            .transpose()?;
        let mut artifact_chain = Vec::new();
        let mut artifacts = Vec::new();
        if let Some(list) = args.get("artifacts") {
            for value in list.as_array().ok_or("artifacts must be an array")? {
                let key = value.as_str().ok_or("artifact ID must be a string")?;
                if artifact_chain.iter().any(|existing| existing == key) {
                    continue;
                }
                artifacts.push(
                    self.task_pool
                        .artifacts
                        .lock()
                        .unwrap()
                        .get(key)
                        .cloned()
                        .ok_or("unknown artifact in this parent session")?,
                );
                artifact_chain.push(key.to_owned());
            }
        }
        let mut dependency_results = Vec::new();
        if let Some(ids) = args.get("result_ids") {
            let stored = self.task_pool.results.lock().unwrap();
            for value in ids
                .as_array()
                .filter(|ids| ids.len() <= 128)
                .ok_or("result_ids must be an array of at most 128 handles")?
            {
                let id = value.as_str().ok_or("result_ids must contain strings")?;
                dependency_results.push((
                    id.to_owned(),
                    stored
                        .get(id)
                        .cloned()
                        .ok_or("unknown result handle in this parent session")?,
                ));
            }
        }
        let new_workspace = reused.is_none() || args["new_workspace"].as_bool().unwrap_or(false);
        if (isolated || !artifacts.is_empty()) && !self.profile.allowed().contains(&Builtin::Bash) {
            return Err("worktree changes are not available in read-only sessions".into());
        }
        if new_workspace && !isolated && !artifacts.is_empty() {
            return Err("artifact application requires an isolated worktree".into());
        }
        let mut replacement = if new_workspace && isolated {
            Some(
                modu_tools::Worktree::create(
                    &self.ctx.cwd,
                    &format!("task-{}-{}", self.transport_session, next_worktree_seq()),
                )
                .await
                .map_err(|e| e.to_string())?,
            )
        } else {
            None
        };
        if let Some(worktree) = replacement.as_mut() {
            for artifact in &artifacts {
                worktree
                    .apply_artifact(artifact)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        let parked = if let Some(id) = reused {
            if self
                .background
                .status(id)
                .is_ok_and(|s| !s.settled || s.cleanup.result().is_err())
            {
                return Err("agent is still running or cleaning up".into());
            }
            self.task_pool
                .idle
                .lock()
                .unwrap()
                .remove(&id)
                .ok_or_else(|| format!("agent {id} has no reusable session in this parent (it may have been canceled). To create a new child, omit reuse_agent_id or use null/0; to reuse, supply a completed child ID returned by Task in this parent"))?
        } else {
            let child = self
                .make_child(
                    &prompt,
                    replacement.as_ref().map(|w| w.path().to_path_buf()),
                )
                .map_err(|e| e.to_string())?;
            ParkedChild {
                agent: Box::new(child),
                worktree: replacement.take(),
                snapshot: None,
                job_contract: ChildJobContract::default(),
                model_token: None,
                persisted: None,
            }
        };
        let mut lease = ParkedLease {
            pool: self.task_pool.clone(),
            child: Some(parked),
        };
        if reused.is_some()
            && !new_workspace
            && args.get("isolation").is_some()
            && isolated != lease.worktree.is_some()
        {
            return Err("reused agent isolation differs from the requested mode; set new_workspace:true to change isolation".into());
        }
        if reused.is_some()
            && !new_workspace
            && requested_type.is_some()
            && lease
                .agent
                .agent_tag
                .as_ref()
                .is_some_and(|tag| !tag.agent_type.eq_ignore_ascii_case(&def.name))
        {
            return Err("changing subagent_type requires new_workspace:true and a new job".into());
        }
        let was_read_only = !lease.agent.profile.allowed().contains(&Builtin::Bash);
        if reused.is_some()
            && !new_workspace
            && requested_read_only.is_some_and(|r| r != was_read_only)
        {
            return Err("changing capabilities requires new_workspace:true and a new job".into());
        }
        // A read-only type (Explore, Plan, `readOnly: true`) stays read-only:
        // the argument can add the restriction but not remove the type's.
        let read_only = requested_read_only.unwrap_or(was_read_only)
            || (new_workspace && def.read_only)
            || !self.profile.allowed().contains(&Builtin::Bash);
        if new_workspace {
            lease.agent.tools = self.tools.clone();
            lease.agent.profile = self.profile;
            if read_only {
                let allowed = ToolProfile::JobReadOnly.allowed();
                let remove: Vec<_> = lease
                    .agent
                    .tools
                    .specs()
                    .iter()
                    .filter(|spec| !allowed.iter().any(|t| t.name() == spec.name.as_ref()))
                    .map(|spec| spec.name.to_string())
                    .collect();
                for name in remove {
                    lease.agent.tools.remove(&name);
                }
                lease.agent.profile = ToolProfile::JobReadOnly;
                lease.agent.tool_catalog = crate::tool_catalog::ToolCatalog::from_env();
            }
            lease.agent.tool_filter = crate::agent_defs::ToolFilter::from_def(&def).map(Arc::new);
            if let Some(turns) = def.max_turns {
                lease.agent.config.max_rounds = Some(turns);
            }
        }
        if !isolated {
            self.wait_shared_settled(self.shared_jobs_before_dispatch(read_only))
                .await?;
        }
        // Background children queue behind foreground work at the provider;
        // a foreground child is on this turn's critical path like its parent.
        lease.agent.lane = if background {
            modu_provider::RequestLane::Background
        } else {
            self.lane
        };
        let trace_id = lease.agent.swarm_id.expect("child identity");
        let revision = self
            .background
            .status(trace_id.0)
            .map_or(1, |s| s.revision + 1);
        let (job_id, job_revision) = if let Some(job) = args.get("job_id").and_then(|v| v.as_str())
        {
            (job.to_owned(), 1)
        } else if !new_workspace && let Some((job, prior_revision)) = &lease.agent.trace_job {
            (job.clone(), prior_revision.saturating_add(1))
        } else {
            (format!("worker-{}:job-{revision}", trace_id.0), 1)
        };
        lease.agent.trace_job = Some((job_id.clone(), job_revision));
        let restore_span = lease.agent.trace_stage("worker_restore");
        // 新工作目录表示独立 job；身份额度和连接池可复用，旧任务历史不可隐式继承。
        if reused.is_some() && new_workspace {
            lease.snapshot.take();
            lease.agent.begin_child_job()?;
        } else {
            lease.restore().await?;
        }
        if let Some(span) = restore_span {
            span.finish(crate::telemetry::Outcome::Success);
        }
        if reused.is_some() && new_workspace {
            let cwd = replacement
                .as_ref()
                .map(|w| w.path().to_path_buf())
                .unwrap_or_else(|| self.ctx.cwd.clone());
            lease.agent.ctx = build_tool_context(cwd).inherit_session_state_from(&lease.agent.ctx);
            lease.worktree = replacement;
        }
        // Model and effort: the argument, else (for a new job) the type's.
        let model_token = requested_model
            .clone()
            .or_else(|| new_workspace.then(|| def.model.clone()).flatten());
        let mut model_note = None;
        if let Some(token) = &model_token {
            let base = &lease.agent.config;
            match resolve_child_model(token, base) {
                ChildModel::Inherit(note) => {
                    model_note = note;
                }
                ChildModel::Group(router) => {
                    lease
                        .agent
                        .apply_failover_group(router)
                        .map_err(|e| format!("could not switch this child to `{token}`: {e}"))?;
                    lease.agent.cache_key = None;
                    lease.model_token = Some(token.clone());
                }
                ChildModel::Profile(profile) => {
                    let config = profile.apply_to(base);
                    let switched = config.model != lease.agent.config.model
                        || config.base_url != lease.agent.config.base_url;
                    if switched {
                        lease.agent.retarget(config).map_err(|e| {
                            format!("could not switch this child to `{token}`: {e}")
                        })?;
                        lease.agent.cache_key = None;
                        lease.model_token = Some(token.clone());
                    }
                }
                ChildModel::RawId(model) => {
                    let mut config = base.clone();
                    config.model = model;
                    let switched = config.model != lease.agent.config.model
                        || config.base_url != lease.agent.config.base_url;
                    if switched {
                        lease.agent.retarget(config).map_err(|e| {
                            format!("could not switch this child to `{token}`: {e}")
                        })?;
                        lease.agent.cache_key = None;
                        lease.model_token = Some(token.clone());
                    }
                }
            }
        }
        if let Some(effort) =
            requested_effort.or_else(|| new_workspace.then_some(def.effort).flatten())
        {
            lease.agent.set_effort(effort);
        }
        // A child whose tool table or model differs from the parent's sends a
        // different prefix. It must not share the parent's "prefix last used"
        // clock, or the parent judges its own prefix warm from the child's
        // requests and skips a prewarm it needed.
        let parent_read_only = !self.profile.allowed().contains(&Builtin::Bash);
        if read_only != parent_read_only
            || lease.agent.tool_filter.is_some()
            || lease.model_token.is_some()
        {
            lease.agent.prefix_touched = Arc::new(Mutex::new(None));
        }
        let parked = &mut *lease;
        // 缺省参数延续同一个 job；显式参数替换，new_workspace 建立独立契约。
        // 不从成功结果反推：失败任务同样必须保留宿主约束。
        let inherit_owned_paths =
            reused.is_some() && !new_workspace && args.get("owned_paths").is_none();
        if inherit_owned_paths {
            owned_paths = parked.job_contract.owned_paths.clone();
        }
        if reused.is_some()
            && !new_workspace
            && args
                .get("result_format")
                .is_none_or(|value| value.is_null())
        {
            structured_result = parked.job_contract.structured_result;
        }
        if !owned_paths.is_empty() {
            prompt = format!(
                "Owned paths: {}\nOnly change owned paths; report ownership conflicts before writing. This declaration coordinates work and does not grant additional tool permissions.\n\nYour task:\n{}",
                owned_paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                prompt
            );
        }
        if structured_result {
            prompt.push_str("\n\nReturn your final answer as one bare TaskResult JSON object only, with exactly these keys: {\"version\":1,\"conclusion\":\"...\",\"files\":[\"task file path\"],\"evidence\":[\"path:line and concrete evidence\"],\"verification\":[{\"id\":\"exact 64-character Verify fingerprint\",\"input_version\":\"same fingerprint\"}],\"artifacts\":[],\"unfinished\":[]}. No preamble, Markdown fence, or extra keys, even if earlier instructions requested another JSON shape; put findings in conclusion/evidence. Lists may be empty. A completed read-only audit needs no Verify: use verification:[] and unfinished:[]; put non-blocking limitations in evidence. Cite only successful Verify receipts still current after all writes to their declared inputs/outputs; rerun Verify after such writes or leave verification empty and describe the earlier run in evidence. Complete all background work first. Do not claim host status or invent artifact IDs.");
            prompt.push_str("\nFor a write-capable non-isolated task, external delivery files may be listed only within this job's owned_paths and with actual read/write permission. Ownership does not grant permission. Isolated task files must stay inside their checkout. Do not omit a real authorized delivery merely because it is outside the launch directory.");
            prompt.push('\n');
            prompt.push_str(TASK_RESULT_FIELD_GUIDANCE);
        }
        let id = parked.agent.swarm_id.expect("child identity");
        if !new_workspace && !artifacts.is_empty() {
            let worktree = parked
                .worktree
                .as_mut()
                .ok_or("artifact application requires an isolated worktree")?;
            for artifact in &artifacts {
                worktree
                    .apply_artifact(artifact)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        if reused.is_some() {
            let mut swarm = self.swarm.lock().unwrap();
            // Preparation may await disk or worktree operations while the root resets.
            if self
                .swarm_generation
                .load(std::sync::atomic::Ordering::SeqCst)
                != self.swarm_epoch
            {
                return Err("agent belongs to a previous session".into());
            }
            swarm
                .resume(self.swarm_id, id, &prompt)
                .map_err(|e| e.to_string())?;
        }
        if reused.is_none() || new_workspace {
            match mode {
                ContextMode::Fresh => {}
                ContextMode::Fork => parked.agent.session.inherit_recent_bounded(
                    &self.session,
                    0,
                    context_budget,
                    256 * 1024,
                ),
                ContextMode::ForkLast(n) => parked.agent.session.inherit_recent_bounded(
                    &self.session,
                    n,
                    context_budget,
                    256 * 1024,
                ),
            }
        }
        // Standing instructions of the type and its preloaded skills open a
        // new job's brief (not its system prompt: that is the shared cache
        // prefix). Missing skills are reported, not fatal.
        if new_workspace {
            let mut brief = String::new();
            if !def.prompt.trim().is_empty() {
                brief.push_str(&format!(
                    "[Agent type: {}]\nStanding instructions for this agent:\n{}\n\n",
                    def.name,
                    def.prompt.trim()
                ));
            }
            for name in &def.skills {
                match self.skills.get(name).map(|s| s.load_instructions()) {
                    Some(Ok(text)) => {
                        brief.push_str(&format!("[Preloaded skill: {name}]\n{text}\n\n"))
                    }
                    _ => brief.push_str(&format!(
                        "[Preloaded skill `{name}` is not installed; continue without it]\n\n"
                    )),
                }
            }
            if let Some(note) = &model_note {
                brief.push_str(&format!("[Note: {note}]\n\n"));
            }
            if !brief.is_empty() {
                prompt = format!("{brief}Your task:\n{prompt}");
            }
            parked.agent.agent_tag = Some(modu_protocol::AgentTag {
                id: id.0,
                topic: topic.clone(),
                agent_type: def.name.clone(),
            });
        }
        if reused.is_none() {
            parked
                .agent
                .background_billing
                .push(self.subagent_usage.clone());
            if let Some(reporter) = parked.agent.progress_reporter.take() {
                let generation = self.swarm_generation.clone();
                let expected = self.swarm_epoch;
                parked.agent.progress_reporter = Some(Arc::new(move |text| {
                    if generation.load(std::sync::atomic::Ordering::SeqCst) == expected {
                        reporter(text);
                    }
                }));
            }
            // Structured frontends: the child's lifecycle, text and tool calls
            // become `SubagentEvent`s (its own children inherit the sink).
            if let Some(reporter) = parked.agent.subagent_reporter.take() {
                let generation = self.swarm_generation.clone();
                let expected = self.swarm_epoch;
                let guarded: crate::agent::SubagentReporter = Arc::new(move |event| {
                    if generation.load(std::sync::atomic::Ordering::SeqCst) == expected {
                        reporter(event);
                    }
                });
                let tools = guarded.clone();
                let child = id.0;
                parked.agent.tool_reporter = Some(Arc::new(move |event| {
                    tools(SubagentEvent::Tool { id: child, event })
                }));
                parked.agent.subagent_reporter = Some(guarded);
            }
        }
        let path = parked
            .worktree
            .as_ref()
            .map(|w| w.path().display().to_string());
        let prompt = if let Some(w) = &parked.worktree {
            format!(
                "Working directory for this task: {}\nAll project paths refer to this isolated checkout. Write generated files only inside this checkout, including from Bash and Verify. Never copy or mirror outputs to the parent/original checkout; return the artifact ID for integration instead.\nBaseline: {}\n\n{}",
                w.path().display(),
                w.baseline_id(),
                prompt
            )
        } else if !owned_paths.is_empty() {
            format!(
                "{}\n\nWorking directory for this task: {}\nIsolation: none (existing workspace). For drawing quantity takeoff and document/data generation, a Git repository or worktree is not a prerequisite. Do not delegate again solely to obtain a worktree. Follow owned paths and tool permissions; repository development instructions still apply to code changes.",
                prompt,
                parked.agent.ctx.cwd.display()
            )
        } else {
            prompt
        };
        let prompt = if read_only {
            format!(
                "This job has enforced read-only tools. Bash, Verify, Write, Edit and Process are unavailable; do not call or search for them. Use the available read tools and line-numbered receipts for evidence. If the inspection is complete, report its limits without treating unavailable runtime checks as unfinished work.\n\n{prompt}"
            )
        } else {
            prompt
        };
        for (id, result) in dependency_results {
            parked
                .agent
                .task_pool
                .results
                .lock()
                .unwrap()
                .insert(id, result);
        }
        let task_workspace = parked.agent.ctx.cwd.clone();
        let nonisolated_task = parked.worktree.is_none();
        let readonly_source_guidance = if structured_result
            && nonisolated_task
            && parked.agent.profile == ToolProfile::JobReadOnly
        {
            READONLY_SOURCE_FILE_GUIDANCE
        } else {
            ""
        };
        let prompt = if readonly_source_guidance.is_empty() {
            prompt
        } else {
            format!("{prompt}\n{readonly_source_guidance}")
        };
        // 同 job 的缺省续跑保留原物理根，不能因链接改指而扩展范围。
        // 新 job 或显式 ownership 替换才重新冻结；隔离任务仍只接受 checkout 内文件。
        let external_owned_paths = if parked.worktree.is_none() {
            if inherit_owned_paths {
                parked.job_contract.external_owned_paths.clone()
            } else {
                owned_paths
                    .iter()
                    // Unresolvable roots grant no external extension. They must not
                    // block ordinary tasks or existing checkout-only deliveries.
                    .filter_map(|path| freeze_owned_output_path(&task_workspace.join(path)).ok())
                    .collect::<Vec<_>>()
            }
        } else {
            Vec::new()
        };
        // The shared-job registry keeps the declared set (readers use it as their read set) and
        // the job contract below takes ownership of the original.
        let declared_paths = owned_paths.clone();
        parked.job_contract = ChildJobContract {
            structured_result,
            owned_paths,
            external_owned_paths: external_owned_paths.clone(),
        };
        let (depth, parent) = self.child_position(id);
        let agent_type = parked
            .agent
            .agent_tag
            .as_ref()
            .map_or_else(|| def.name.clone(), |tag| tag.agent_type.clone());
        match &parked.agent.subagent_reporter {
            Some(structured) => {
                self.report_agent_activity();
                structured(SubagentEvent::Started {
                    id: id.0,
                    parent: parent.map(|p| p.0),
                    depth,
                    topic: topic.clone(),
                    agent_type,
                    model: parked.agent.config.model.clone(),
                    background,
                });
            }
            None => self.report_progress(&started_marker(id, depth, parent, &topic), sink),
        }
        let record = ChildMeta {
            id: id.0,
            parent: parent.map(|p| p.0),
            depth,
            topic: topic.clone(),
            agent_type: parked
                .agent
                .agent_tag
                .as_ref()
                .map_or_else(|| def.name.clone(), |tag| tag.agent_type.clone()),
            model: parked.agent.config.model.clone(),
            model_token: parked.model_token.clone(),
            read_only,
            isolated: parked.worktree.is_some(),
            ok: false,
            tokens: 0,
            snapshot: None,
        };
        let slot = OwnedSlot {
            swarm: self.swarm.clone(),
            id,
            state: MemberState::Failed,
            generation: self.swarm_generation.clone(),
            expected_generation: self.swarm_epoch,
            progress: self.child_progress.clone(),
            reporter: self.progress_reporter.clone(),
            structured: parked.agent.subagent_reporter.clone(),
            started: std::time::Instant::now(),
            stats: Some((self.task_pool.clone(), revision)),
        };
        let timeout = self.config.task_timeout;
        let pool = self.task_pool.clone();
        let resume_registry = self.background.status(id.0).is_ok();
        let mut trace = self
            .trace
            .as_ref()
            .map(|trace| trace.child(self.swarm_id.map_or(0, |p| p.0), id.0));
        if let Some(span) = &mut trace {
            span.job(&job_id, job_revision);
        }
        let mut parked = lease.child.take().expect("prepared child");
        let cleanup = Arc::new(ChildCleanup::default());
        parked.agent.child_cleanup = Some(cleanup.clone());
        let work = move |mut inbox: crate::background::TaskInbox| async move {
            let mut slot = slot;
            let mut prompt = prompt;
            let mut record = record;
            let transcript = Arc::new(Mutex::new(String::new()));
            let hooks = parked.agent.hooks.clone();
            let mut stop_blocks = 0u8;
            let steering = parked.agent.steering_handle();
            let soft = parked.agent.task_messages.clone();
            let mut queued = VecDeque::new();
            let mut contract_repairs = 0u8;
            let mut deliveries: futures::stream::FuturesUnordered<
                futures::future::BoxFuture<
                    'static,
                    (
                        String,
                        Result<modu_provider::SteerResult, modu_provider::ClientError>,
                    ),
                >,
            > = futures::stream::FuturesUnordered::new();
            // One continuation per dropped stream: bounded, and never a replay of completed work.
            let mut transport_continues = 0u32;
            let run = async {
                loop {
                    let reporter = parked.agent.progress_reporter.clone();
                    let structured = parked.agent.subagent_reporter.clone();
                    let kept = transcript.clone();
                    let mut report = |text: &str| {
                        if let Ok(mut kept) = kept.lock() {
                            push_bounded(&mut kept, text);
                        }
                        if let Some(structured) = &structured {
                            structured(SubagentEvent::Text {
                                id: id.0,
                                text: text.to_string(),
                            });
                        } else if let Some(reporter) = &reporter {
                            reporter(&format!("\u{1e}SA{}\u{1f}{text}", id.0));
                        }
                    };
                    let outcome = {
                        let drive = parked.agent.send_and_collect(&prompt, &mut report);
                        tokio::pin!(drive);
                        loop {
                            tokio::select! {
                                result=&mut drive=>break Ok(result),
                                message=inbox.recv(), if !inbox.is_closed()=>if let Some(message)=message { match message.mode {
                                        DeliveryMode::Queue=>queued.push_back(message.text),
                                        DeliveryMode::Interrupt=>break Err(message.text),
                                        DeliveryMode::Steer=>{
                                            let handle=steering.clone();
                                            let mut delivery: futures::future::BoxFuture<'static,_>=Box::pin(async move {let result=handle.steer(&message.text).await;(message.text,result)});
                                            match futures::poll!(&mut delivery) {
                                                std::task::Poll::Ready((message,result))=>{
                                                    if matches!(result,Ok(modu_provider::SteerResult::Unavailable|modu_provider::SteerResult::Rejected{..})) {soft.lock().unwrap().push_back(message);}
                                                },
                                                std::task::Poll::Pending=>deliveries.push(delivery),
                                            }
                                        }
                                    }
                                },
                                Some((message,result))=deliveries.next(), if !deliveries.is_empty()=>{
                                    if matches!(result,Ok(modu_provider::SteerResult::Unavailable|modu_provider::SteerResult::Rejected{..})) {soft.lock().unwrap().push_back(message);}
                                },
                            }
                        }
                    };
                    match outcome {
                        Err(message) => {
                            deliveries.clear();
                            parked.agent.interrupt_and_settle().await?;
                            prompt = interjection(&message);
                        }
                        Ok(result) => {
                            let result = match result {
                                Ok(result) => {
                                    // A turn finished: the network is back, restart the backoff.
                                    transport_continues = 0;
                                    pool.job_stats
                                        .lock()
                                        .unwrap()
                                        .entry((id.0, revision))
                                        .or_default()
                                        .add(&result.stats);
                                    result
                                }
                                Err(error) => match replayable_child_failure(&error) {
                                    Some(reason)
                                        if parked
                                            .agent
                                            .config
                                            .network_retry
                                            .allows(transport_continues + 1) =>
                                    {
                                        transport_continues += 1;
                                        let policy = parked.agent.config.network_retry;
                                        let wait = policy.delay(transport_continues);
                                        // Continue in the same session: completed tool calls stay
                                        // visible and are never re-executed, and one dropped stream
                                        // no longer costs the parent an entire wave.
                                        parked.agent.interrupt_and_settle().await?;
                                        report(&format!(
                                            "[provider recovery] {reason}; continuing this child session in {:.0}s (attempt {})",
                                            wait.as_secs_f64(),
                                            policy.label(transport_continues)
                                        ));
                                        tokio::time::sleep(wait).await;
                                        prompt = "The provider request failed before this turn finished. Continue the same task in this session from the last completed step: do not repeat finished tool calls, then report the result.".to_string();
                                        continue;
                                    }
                                    _ => return Err(error.to_string()),
                                },
                            };
                            while let Ok(message) = inbox.try_recv() {
                                queued.push_back(message.text);
                            }
                            // Steer must be polled beside the stream, never while suspending it.
                            // After stream completion, retain uncertain submissions in history.
                            // Consume ACKs already ready before dropping their futures.
                            while let Some(Some((message, result))) =
                                futures::FutureExt::now_or_never(deliveries.next())
                            {
                                if matches!(
                                    result,
                                    Ok(modu_provider::SteerResult::Unavailable
                                        | modu_provider::SteerResult::Rejected { .. })
                                ) {
                                    soft.lock().unwrap().push_back(message);
                                }
                            }
                            deliveries.clear();
                            let unconfirmed =
                                !parked.agent.steering_journal.lock().unwrap().is_empty();
                            parked.agent.preserve_pending_steering();
                            queued.extend(soft.lock().unwrap().drain(..));
                            if unconfirmed {
                                // Unknown or accepted-but-unapplied input must neither
                                // be resubmitted silently nor reported as completed.
                                if !queued.is_empty() {
                                    parked.agent.push_turn(Turn::user(
                                        queued.drain(..).collect::<Vec<_>>().join("\n\n"),
                                    ));
                                }
                                break Err(format!(
                                    "Native steering completion is unconfirmed; the update is retained in session history. Inspect the result and use an explicit followup before claiming completion. Last answer: {}",
                                    result.final_text
                                ));
                            }
                            if queued.is_empty() {
                                if structured_result && contract_repairs == 0 {
                                    let contract = parked
                                        .agent
                                        .validate_task_result_for_outputs(
                                            &result.final_text,
                                            &external_owned_paths,
                                            nonisolated_task,
                                        )
                                        .await
                                        .and_then(|contract| {
                                            if contract
                                                .artifacts
                                                .iter()
                                                .any(|id| !artifact_chain.contains(id))
                                            {
                                                Err("TaskResult cites an unknown artifact".into())
                                            } else {
                                                Ok(contract)
                                            }
                                        });
                                    if let Err(error) = contract {
                                        contract_repairs = 1;
                                        prompt = format!(
                                            "Your previous final answer failed the TaskResult contract: {error}. The previous answer remains in the conversation. Complete any required work, then return only one bare JSON object with exactly version, conclusion, files, evidence, verification, artifacts, unfinished. Put detailed findings inside conclusion/evidence; omit Markdown and extra keys. verification must be an array of objects with exactly id and input_version, both the same real 64-character successful Verify fingerprint. Put Bash checks and narrative validation in evidence, never strings in verification; use verification:[] when no current Verify receipt exists. If a cited Verify receipt became stale after an input/output write, rerun Verify on the final state or remove that receipt from verification; never invent a receipt. If the requested inspection is complete, verification and unfinished may both be empty arrays. {TASK_RESULT_FIELD_GUIDANCE} {readonly_source_guidance}"
                                        );
                                        continue;
                                    }
                                }
                                if stop_blocks < crate::hooks::MAX_STOP_BLOCKS
                                    && !hooks.subagent_stop.is_empty()
                                {
                                    let payload = serde_json::json!({
                                        "agent_id": id.0,
                                        "agent_type": record.agent_type,
                                        "topic": record.topic,
                                        "cwd": parked.agent.ctx.cwd,
                                        "ok": true,
                                        "result": result.final_text,
                                    });
                                    if let crate::hooks::StopDecision::Continue { reason } =
                                        hooks.subagent_stop(&payload, &parked.agent.ctx.cwd).await
                                    {
                                        stop_blocks += 1;
                                        prompt = format!(
                                            "[A SubagentStop hook asked you to continue before finishing]\n{reason}"
                                        );
                                        continue;
                                    }
                                }
                                match inbox.finish_if_empty() {
                                    Ok(()) => break Ok::<_, String>(result.final_text),
                                    Err(message) => queued.push_back(message.text),
                                }
                            }
                            prompt = queued.drain(..).collect::<Vec<_>>().join("\n\n");
                        }
                    }
                }
            };
            let result = match timeout {
                Some(limit) => tokio::time::timeout(limit, run)
                    .await
                    .map_err(|_| "subagent timed out".to_string())
                    .and_then(|r| r),
                None => run.await,
            };
            let result = if structured_result {
                match result {
                    Ok(text) => match parked
                        .agent
                        .validate_task_result_for_outputs(
                            &text,
                            &external_owned_paths,
                            nonisolated_task,
                        )
                        .await
                    {
                        Ok(contract) => {
                            if contract
                                .artifacts
                                .iter()
                                .any(|id| !artifact_chain.contains(id))
                            {
                                Err(format!(
                                    "TaskResult cites an unknown artifact. {TASK_RESULT_FIELD_GUIDANCE} Original result: {text}"
                                ))
                            } else {
                                pool.contracts
                                    .lock()
                                    .unwrap()
                                    .insert((id.0, revision), contract);
                                Ok(text)
                            }
                        }
                        Err(error) => Err(format!(
                            "{error}. {TASK_RESULT_FIELD_GUIDANCE} Original result: {text}"
                        )),
                    },
                    Err(error) => Err(error),
                }
            } else {
                result
            };
            if let Some(trace) = trace {
                trace.finish(if result.is_ok() {
                    crate::telemetry::Outcome::Success
                } else {
                    crate::telemetry::Outcome::Error
                });
            }
            let succeeded = result.is_ok();
            let mut output = result.unwrap_or_else(|error| format!("Subagent failed: {error}"));
            if !succeeded && let Err(error) = parked.agent.interrupt_and_settle().await {
                output.push_str(&format!("\n{error}"));
            }
            if let Some(worktree) = &parked.worktree {
                let artifact = worktree
                    .export_artifact()
                    .await
                    .map_err(|e| e.to_string())?;
                let artifact_id = artifact.id().to_owned();
                pool.artifacts
                    .lock()
                    .unwrap()
                    .insert(artifact_id.clone(), artifact);
                if !artifact_chain.contains(&artifact_id) {
                    artifact_chain.push(artifact_id.clone());
                }
                let _ = write!(
                    output,
                    "\nWorktree: {}\nArtifact: {}\nChanges were not merged into the parent workspace.",
                    worktree.path().display(),
                    artifact_id
                );
            }
            pool.job_artifacts
                .lock()
                .unwrap()
                .insert((id.0, revision), artifact_chain);
            let result_id = format!("result:{}:{}", id.0, revision);
            let full_output = output.clone();
            match tokio::task::spawn_blocking(move || {
                crate::task_output::TaskOutput::save(&full_output)
            })
            .await
            {
                Ok(Ok(artifact)) => {
                    pool.results
                        .lock()
                        .unwrap()
                        .insert(result_id, Arc::new(artifact));
                }
                result => {
                    let _ = write!(
                        output,
                        "\n[Full result artifact could not be saved: {:?}]",
                        result.err()
                    );
                }
            }
            if succeeded && let Some(receipt) = latest_verify_receipt(&parked.agent).await {
                pool.verification_receipts
                    .lock()
                    .unwrap()
                    .insert((id.0, revision), receipt);
            }
            // Disk failure preserves the live session rather than dropping valid history.
            if let Err(e) = parked.suspend().await {
                let _ = write!(
                    output,
                    "\n[Idle snapshot unavailable; history retained in memory: {e}]"
                );
            }
            if let Some(root) = parked.agent.children_root() {
                record.ok = succeeded;
                record.tokens = pool
                    .job_stats
                    .lock()
                    .unwrap()
                    .get(&(id.0, revision))
                    .map_or(0, |s| s.tokens);
                record.model = parked.agent.config.model.clone();
                record.model_token = parked.model_token.clone();
                record.snapshot = parked.snapshot.as_ref().and_then(|snap| {
                    Some((
                        snap.directory.file_name()?.to_string_lossy().into_owned(),
                        snap.log.id().to_string(),
                    ))
                });
                let dir = root.join(id.0.to_string());
                let text = transcript.lock().map(|t| t.clone()).unwrap_or_default();
                let record = record.clone();
                // Best effort: a child that cannot be recorded still works
                // for the rest of this process.
                let _ = tokio::task::spawn_blocking(move || {
                    std::fs::create_dir_all(&dir)?;
                    write_private(&dir.join(CHILD_TRANSCRIPT), text.as_bytes())?;
                    write_private(
                        &dir.join(CHILD_META),
                        &serde_json::to_vec_pretty(&record).unwrap_or_default(),
                    )
                })
                .await;
            }
            slot.state = if succeeded {
                MemberState::Completed
            } else {
                MemberState::Failed
            };
            pool.idle.lock().unwrap().insert(id.0, parked);
            if succeeded { Ok(output) } else { Err(output) }
        };
        self.task_pool
            .workspaces
            .lock()
            .unwrap()
            .insert((id.0, revision), task_workspace);
        if path.is_none() {
            self.task_pool.shared_jobs.lock().unwrap().insert(
                id.0,
                SharedJob {
                    read_only,
                    declared_paths,
                },
            );
        } else {
            self.task_pool.shared_jobs.lock().unwrap().remove(&id.0);
        }
        let spawned = self.background.start_with_cleanup_owner(
            id.0,
            work,
            resume_registry,
            {
                let cleanup = cleanup.clone();
                async move { cleanup.settle().await }
            },
            Some(cleanup),
        );
        spawned.map_err(|e| e.to_string())?;
        if let Some(canceller) = self.background.canceller(id.0) {
            let mut cancels = self.subagent_cancels.lock().unwrap();
            // Bounded: drop handles of runs that already settled.
            cancels.retain(|_, c| c.is_running());
            cancels.insert(id.0, canceller);
        }
        self.pending_background.lock().unwrap().insert(id.0);
        if background {
            Ok(serde_json::json!({"task_id":id.0,"agent_id":id.0,"revision":revision,"status":"running","worktree":path}).to_string())
        } else {
            let snapshot = loop {
                let snapshot = self
                    .background
                    .wait(id.0, Duration::from_secs(60))
                    .await
                    .map_err(|e| e.to_string())?;
                if snapshot.settled {
                    break snapshot;
                }
            };
            self.pending_background.lock().unwrap().remove(&id.0);
            if snapshot.status == TaskStatus::Completed && snapshot.cleanup.result().is_ok() {
                Ok(self.task_receipt(&snapshot, true, 0, 65536))
            } else {
                Err(self.task_receipt(&snapshot, true, 0, 65536))
            }
        }
    }
}

#[cfg(test)]
mod epoch_tests {
    use super::*;
    struct NeverProvider;
    impl Provider for NeverProvider {
        fn stream<'a>(
            &'a self,
            _: &'a modu_provider::ChatRequest,
            _: modu_provider::Protocol,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<modu_provider::EventStream, modu_provider::ClientError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(std::future::pending())
        }
    }
    fn root() -> Agent {
        let config = Config::from_lookup(|key| match key {
            "MODU_API_KEY" => Some("test".into()),
            "MODU_BASE_URL" => Some("https://example.test".into()),
            "MODU_MODEL" => Some("test".into()),
            _ => None,
        })
        .unwrap();
        Agent::with_provider(config, std::env::temp_dir(), Arc::new(NeverProvider)).unwrap()
    }

    #[tokio::test]
    async fn v048_nested_cleanup_retains_unknown_and_blocks_shared_writers() {
        let agent = root();
        let nested = crate::background::BackgroundTasks::default();
        nested
            .start_with_cleanup(
                1,
                |_| async { Ok("nested work finished".into()) },
                false,
                std::future::ready(crate::background::CleanupOutcome::unverified(
                    "nested owner query failed",
                )),
            )
            .unwrap();
        nested.wait(1, Duration::from_secs(1)).await.unwrap();
        let owner = Arc::new(ChildCleanup::default());
        owner.capture(nested, Arc::new(modu_tools::process::Processes::default()));
        let weak = Arc::downgrade(&owner);
        agent
            .background
            .start_with_cleanup_owner(
                42,
                |_| async { Ok("outer work finished".into()) },
                false,
                {
                    let owner = owner.clone();
                    async move { owner.settle().await }
                },
                Some(owner.clone()),
            )
            .unwrap();
        agent
            .task_pool
            .shared_jobs
            .lock()
            .unwrap()
            .insert(42, SharedJob::default());
        drop(owner);
        let snapshot = agent
            .background
            .wait(42, Duration::from_secs(1))
            .await
            .unwrap();
        assert!(snapshot.settled && snapshot.cleanup.result().is_err());
        assert!(weak.upgrade().is_some());
        assert_eq!(weak.upgrade().unwrap().resources.lock().unwrap().len(), 1);
        assert!(agent.shared_work_outstanding());
        assert!(
            agent
                .wait_shared_writers(None, &mut |_| {})
                .await
                .unwrap()
                .contains("cleanup_unverified")
        );
        assert!(agent.wait_shared_settled(vec![42]).await.is_err());
        assert!(
            agent
                .launch_child(
                    serde_json::json!({"prompt":"must not start","background":true}),
                    &mut String::new()
                )
                .await
                .is_err()
        );
    }
    struct VerifyDir(PathBuf);
    impl VerifyDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "modu-task-verify-{}",
                crate::persist::new_session_id()
            ));
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("input.txt"), "input\n").unwrap();
            Self(path)
        }
    }
    impl Drop for VerifyDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn record_call(agent: &mut Agent, call: &ToolCall, outcome: &ToolOutcome) {
        agent.session.push(Turn::new(
            Role::Assistant,
            vec![Block::ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                args: call.arguments.clone(),
            }],
            0,
        ));
        agent.session.push(Turn::new(
            Role::Tool,
            vec![Block::ToolResult {
                call_id: call.id.clone(),
                content: outcome.content.clone(),
                is_error: outcome.is_error,
            }],
            0,
        ));
    }
    fn verified_task(id: &str) -> String {
        serde_json::json!({"version":1,"conclusion":"checked","files":[],"evidence":[],
            "verification":[{"id":id,"input_version":id}],"artifacts":[],"unfinished":[]})
        .to_string()
    }
    fn verify_action() -> serde_json::Value {
        serde_json::json!({"tool":"Verify","args":{"command":"cat input.txt > result.txt",
            "inputs":["input.txt"],"outputs":["result.txt"],"toolchain":["/bin/sh"],"reuse":false}})
    }
    #[tokio::test]
    async fn batched_verify_is_valid_task_evidence_and_parent_receipt() {
        for (name, recovered) in [
            ("RunActions", false),
            ("UpdatePlan", false),
            ("UpdatePlan", true),
        ] {
            let dir = VerifyDir::new();
            let mut agent = root();
            agent.ctx = build_tool_context(dir.0.clone());
            agent.set_yolo(true);
            let mut args = serde_json::json!({"plan":[{"step":"check","status":"in_progress"}],
                "actions":[verify_action()]});
            if recovered {
                args["actions"]
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({"tool":"UpdatePlan",
                    "args":{"plan":[{"step":"check","status":"completed"}]}}));
            }
            let call = ToolCall {
                id: "batch".into(),
                name: name.into(),
                arguments: args.to_string().into(),
            };
            let mut outcome = agent.execute_tool(&call, &mut String::new()).await;
            assert!(!outcome.is_error, "{}", outcome.content);
            let receipt: serde_json::Value = serde_json::from_str(&outcome.content).unwrap();
            let output = receipt["actions"][0]["content"].as_str().unwrap();
            let id = output
                .strip_prefix("[verification ")
                .unwrap()
                .split(';')
                .next()
                .unwrap();
            let result = verified_task(id);
            // Actual sessions may append a plan reminder after the JSON receipt.
            outcome.content = format!("{}\n[plan: still in progress]", outcome.content).into();
            record_call(&mut agent, &call, &outcome);
            assert!(
                agent.validate_task_result(&result).await.is_ok(),
                "{name}: {:?}",
                agent.validate_task_result(&result).await
            );
            assert_eq!(
                latest_verify_receipt(&agent).await.unwrap()["current"],
                true
            );
            std::fs::write(dir.0.join("result.txt"), "changed\n").unwrap();
            assert!(
                agent
                    .validate_task_result(&result)
                    .await
                    .unwrap_err()
                    .contains("stale")
            );
            assert_eq!(
                latest_verify_receipt(&agent).await.unwrap()["current"],
                false
            );
        }
    }
    #[tokio::test]
    async fn batched_verify_success_survives_later_action_failure() {
        let dir = VerifyDir::new();
        let mut agent = root();
        agent.ctx = build_tool_context(dir.0.clone());
        agent.set_yolo(true);
        let call = ToolCall {
            id: "partial-batch".into(),
            name: "RunActions".into(),
            arguments: serde_json::json!({"actions":[verify_action(),
                {"tool":"Bash","args":{"command":"exit 1"}}]})
            .to_string()
            .into(),
        };
        let outcome = agent.execute_tool(&call, &mut String::new()).await;
        assert!(outcome.is_error);
        let receipt: serde_json::Value = serde_json::from_str(&outcome.content).unwrap();
        let output = receipt["actions"][0]["content"].as_str().unwrap();
        let id = output
            .strip_prefix("[verification ")
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        record_call(&mut agent, &call, &outcome);
        assert!(agent.validate_task_result(&verified_task(id)).await.is_ok());
        assert_eq!(
            latest_verify_receipt(&agent).await.unwrap()["current"],
            true
        );
    }
    #[tokio::test]
    async fn batched_verify_rejects_unmatched_failed_and_skipped_receipts() {
        for case in [
            "wrong_id",
            "wrong_tool",
            "error",
            "skipped",
            "duplicate",
            "bash_request",
        ] {
            let dir = VerifyDir::new();
            let mut agent = root();
            agent.ctx = build_tool_context(dir.0.clone());
            agent.set_yolo(true);
            let mut call = ToolCall {
                id: "guard-batch".into(),
                name: "RunActions".into(),
                arguments: serde_json::json!({"actions":[verify_action()]})
                    .to_string()
                    .into(),
            };
            let mut outcome = agent.execute_tool(&call, &mut String::new()).await;
            assert!(!outcome.is_error, "{}", outcome.content);
            let mut receipt: serde_json::Value = serde_json::from_str(&outcome.content).unwrap();
            let output = receipt["actions"][0]["content"].as_str().unwrap();
            let id = output
                .strip_prefix("[verification ")
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_string();
            match case {
                "wrong_id" => receipt["actions"][0]["id"] = "other-batch/action-1".into(),
                "wrong_tool" => receipt["actions"][0]["tool"] = "Bash".into(),
                "error" | "skipped" => receipt["actions"][0]["status"] = case.into(),
                "duplicate" => {
                    let duplicate = receipt["actions"][0].clone();
                    receipt["actions"].as_array_mut().unwrap().push(duplicate);
                }
                "bash_request" => {
                    let mut args: serde_json::Value =
                        serde_json::from_str(&call.arguments).unwrap();
                    args["actions"][0]["tool"] = "Bash".into();
                    call.arguments = args.to_string().into();
                }
                _ => unreachable!(),
            }
            outcome.content = receipt.to_string().into();
            record_call(&mut agent, &call, &outcome);
            assert!(
                agent
                    .validate_task_result(&verified_task(&id))
                    .await
                    .is_err(),
                "{case}"
            );
            assert!(latest_verify_receipt(&agent).await.is_none(), "{case}");
        }
    }
    #[tokio::test]
    async fn batched_verify_and_direct_cached_receipts_remain_valid() {
        for name in ["Verify", "RunActions", "UpdatePlan"] {
            let dir = VerifyDir::new();
            let mut agent = root();
            agent.ctx = build_tool_context(dir.0.clone());
            agent.set_yolo(true);
            let mut action = verify_action();
            action["args"]["reuse"] = true.into();
            let args = if name == "Verify" {
                action["args"].clone()
            } else {
                serde_json::json!({"plan":[{"step":"check","status":"in_progress"}],"actions":[action]})
            };
            let call = ToolCall {
                id: "cached-check".into(),
                name: name.into(),
                arguments: args.to_string().into(),
            };
            let first = agent.execute_tool(&call, &mut String::new()).await;
            assert!(!first.is_error, "{}", first.content);
            let cached = agent.execute_tool(&call, &mut String::new()).await;
            assert!(!cached.is_error, "{}", cached.content);
            let output = if name == "Verify" {
                cached.content.to_string()
            } else {
                let receipt: serde_json::Value = serde_json::from_str(&cached.content).unwrap();
                receipt["actions"][0]["content"]
                    .as_str()
                    .unwrap()
                    .to_string()
            };
            let id = output
                .strip_prefix("[reused verification ")
                .unwrap()
                .chars()
                .take(64)
                .collect::<String>();
            // The original execution may belong to another session or be compacted away.
            record_call(&mut agent, &call, &cached);
            assert!(
                agent
                    .validate_task_result(&verified_task(&id))
                    .await
                    .is_ok(),
                "{name}"
            );
            assert_eq!(
                latest_verify_receipt(&agent).await.unwrap()["current"],
                true
            );
        }
    }
    #[tokio::test]
    async fn batched_verify_failed_execution_is_not_task_evidence() {
        let dir = VerifyDir::new();
        let mut agent = root();
        agent.ctx = build_tool_context(dir.0.clone());
        agent.set_yolo(true);
        let mut failed = verify_action();
        failed["args"]["command"] = "exit 1".into();
        let call = ToolCall {
            id: "failed-batch".into(),
            name: "RunActions".into(),
            arguments: serde_json::json!({"actions":[failed,verify_action()]})
                .to_string()
                .into(),
        };
        let outcome = agent.execute_tool(&call, &mut String::new()).await;
        assert!(outcome.is_error);
        let receipt: serde_json::Value = serde_json::from_str(&outcome.content).unwrap();
        assert_eq!(receipt["actions"][1]["status"], "skipped");
        let output = receipt["actions"][0]["content"].as_str().unwrap();
        let id = output
            .strip_prefix("[verification ")
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        record_call(&mut agent, &call, &outcome);
        assert!(
            agent
                .validate_task_result(&verified_task(id))
                .await
                .is_err()
        );
        assert!(latest_verify_receipt(&agent).await.is_none());
    }
    #[test]
    fn stale_preparation_drop_cannot_finish_reused_identity() {
        let mut root = root();
        let old = root.make_child("old", None).unwrap();
        let lease = ParkedLease {
            pool: root.task_pool.clone(),
            child: Some(ParkedChild {
                agent: Box::new(old),
                worktree: None,
                snapshot: None,
                job_contract: ChildJobContract::default(),
                model_token: None,
                persisted: None,
            }),
        };
        root.reset_session().unwrap();
        let current = root.make_child("current", None).unwrap();
        let id = current.swarm_id.unwrap();
        drop(lease);
        assert_eq!(
            root.swarm.lock().unwrap().get(id).unwrap().state,
            MemberState::Running
        );
    }
    #[tokio::test]
    async fn old_parent_cannot_resume_new_generation_identity() {
        let mut root = root();
        let old = root.make_child("old parent", None).unwrap();
        let grandchild = old.make_child("old child", None).unwrap();
        let id = grandchild.swarm_id.unwrap();
        old.swarm
            .lock()
            .unwrap()
            .finish(id, MemberState::Completed)
            .unwrap();
        old.task_pool.idle.lock().unwrap().insert(
            id.0,
            ParkedChild {
                agent: Box::new(grandchild),
                worktree: None,
                snapshot: None,
                job_contract: ChildJobContract::default(),
                model_token: None,
                persisted: None,
            },
        );
        root.reset_session().unwrap();
        let current = root.make_child("current parent", None).unwrap();
        let grandchild = current.make_child("current child", None).unwrap();
        assert_eq!(grandchild.swarm_id, Some(id));
        root.swarm
            .lock()
            .unwrap()
            .finish(id, MemberState::Completed)
            .unwrap();
        let result=old.launch_child(serde_json::json!({"prompt":"stale followup","reuse_agent_id":id.0,"background":true}),&mut String::new()).await;
        assert!(
            result.is_err(),
            "old parent resumed new generation: {result:?}"
        );
        assert_eq!(
            root.swarm.lock().unwrap().get(id).unwrap().state,
            MemberState::Completed
        );
    }
}

#[cfg(test)]
#[path = "agent_task_output_scope_tests.rs"]
mod output_scope_tests;

#[cfg(test)]
#[path = "agent_task_contract_tests.rs"]
mod followup_contract_tests;

#[cfg(test)]
mod shared_job_tests {
    use super::paths_may_overlap;
    use std::path::Path;

    #[test]
    fn prefix_paths_overlap_and_unrelated_siblings_do_not() {
        assert!(paths_may_overlap(
            Path::new("/w/groupA"),
            Path::new("/w/groupA/rows.json")
        ));
        assert!(paths_may_overlap(
            Path::new("/w/groupA/rows.json"),
            Path::new("/w/groupA")
        ));
        assert!(!paths_may_overlap(
            Path::new("/w/groupA"),
            Path::new("/w/groupB")
        ));
        assert!(!paths_may_overlap(
            Path::new("/w/groupA/rows"),
            Path::new("/w/groupB/rows")
        ));
    }

    #[test]
    fn incomparable_roots_are_treated_as_possibly_overlapping() {
        // The harness cannot prove these differ, and a false "no overlap" would drop the
        // notice that tells the caller to re-fingerprint the reader's evidence.
        assert!(paths_may_overlap(
            Path::new("relative/out"),
            Path::new("/abs/out")
        ));
        assert!(paths_may_overlap(Path::new(""), Path::new("/abs/out")));
    }
}

#[cfg(test)]
mod child_model_tests {
    use super::*;

    fn store_with(profiles: &[(&str, &str)]) -> crate::ModelStore {
        let path = std::env::temp_dir().join(format!(
            "modu-child-model-{}.json",
            crate::persist::new_session_id()
        ));
        let mut store = crate::ModelStore::open(&path);
        for (name, model) in profiles {
            store.upsert(crate::ModelProfile {
                name: (*name).into(),
                base_url: "https://other.example".into(),
                api_key: "k".into(),
                model: (*model).into(),
                protocol: "anthropic".into(),
                context_window: 200_000,
                auth_mode: "api_key".into(),
                responses_capabilities: None,
                ..Default::default()
            });
        }
        store
    }

    fn config(model: &str) -> crate::Config {
        let mut c = crate::Config::from_lookup(|key| match key {
            "MODU_API_KEY" => Some("k".into()),
            "MODU_MODEL" => Some(model.into()),
            _ => None,
        })
        .unwrap();
        c.model = model.into();
        c
    }

    #[test]
    fn tokens_resolve_to_profiles_raw_ids_or_inherit() {
        let store = store_with(&[("fast", "claude-haiku-5-5"), ("deep", "claude-opus-5-5")]);
        let current = config("claude-sonnet-5-5");
        assert!(matches!(
            resolve_child_model_in("inherit", &current, &store),
            ChildModel::Inherit(None)
        ));
        assert!(
            matches!(resolve_child_model_in("FAST", &current, &store), ChildModel::Profile(p) if p.name == "fast")
        );
        assert!(
            matches!(resolve_child_model_in("haiku", &current, &store), ChildModel::Profile(p) if p.name == "fast")
        );
        // Already on the family: nothing to switch.
        assert!(matches!(
            resolve_child_model_in("sonnet", &current, &store),
            ChildModel::Inherit(None)
        ));
        assert!(
            matches!(resolve_child_model_in("my-model-2", &current, &store), ChildModel::RawId(m) if m == "my-model-2")
        );
        // An alias with no profile is never sent to the endpoint as a model id.
        let bare = store_with(&[]);
        assert!(matches!(
            resolve_child_model_in("opus", &config("gpt-x"), &bare),
            ChildModel::Inherit(Some(_))
        ));
    }
}
