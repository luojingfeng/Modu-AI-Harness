//! Dependency-driven workflows over reusable child identities.
use super::*;
use crate::background::{BackgroundTasks, TaskSnapshot, TaskStatus};
use modu_core::{TaskClaim, TaskGraph, TaskIsolation, TaskNode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(test)]
tokio::task_local! {
    static FINGERPRINT_TEST_DELAY: Duration;
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CompletedJob {
    summary: String,
    artifacts: Vec<modu_tools::WorktreeArtifact>,
    #[serde(default)]
    result_id: String,
    #[serde(default)]
    workspace: Option<PathBuf>,
    #[serde(default)]
    result_contract: Option<Value>,
}
#[derive(Debug, Serialize, Deserialize)]
struct DagCheckpoint {
    version: u32,
    contract: String,
    /// None is a progress journal, never evidence eligible for reuse. Only a
    /// quiescent, stable double scan can attach a workspace to a completed set.
    workspace: Option<String>,
    completed: BTreeMap<String, CompletedJob>,
}
/// Drop always requests cancellation. The registry retains each child until its
/// future settles; the parent still owns and joins pending jobs on interruption.
struct WorkflowJobs<'a> {
    background: &'a BackgroundTasks,
    ids: HashSet<u64>,
}
impl Drop for WorkflowJobs<'_> {
    fn drop(&mut self) {
        for id in &self.ids {
            let _ = self.background.cancel(*id);
        }
    }
}
/// End at dependency readiness, independently of worker or filesystem admission.
fn finish_dependency_waits(graph: &TaskGraph, spans: &mut HashMap<String, crate::telemetry::Span>) {
    for id in graph.ready_ids() {
        if let Some(span) = spans.remove(id) {
            span.finish(crate::telemetry::Outcome::Success);
        }
    }
    let blocked: Vec<_> = spans
        .keys()
        .filter(|id| matches!(graph.state(id), Some(modu_core::TaskState::Blocked(_))))
        .cloned()
        .collect();
    for id in blocked {
        if let Some(span) = spans.remove(&id) {
            span.finish(crate::telemetry::Outcome::Error);
        }
    }
}
/// Simulate claims so path conflicts and existing running nodes count exactly as
/// real dispatch does. This clone never reserves a real identity or changes leases.
#[cfg(test)]
fn planned_fanout(graph: &TaskGraph, slots: usize, worker: u64) -> usize {
    planned_shared_fanout(graph, slots, worker, true)
}

/// How many of the next tasks will send the parent's exact prefix.
///
/// A read-only child gets a narrower tool table than a writing parent, so its
/// prefix is different and a prewarm of the parent's prefix does nothing for
/// it. Those are not counted unless the parent is read-only itself.
fn planned_shared_fanout(
    graph: &TaskGraph,
    slots: usize,
    mut worker: u64,
    parent_read_only: bool,
) -> usize {
    let mut preview = graph.clone();
    let mut count = 0;
    for _ in 0..slots {
        let Ok(Some(claim)) = preview.claim(AgentId(worker), 0, 1) else {
            break;
        };
        if parent_read_only || preview.node(&claim.task_id).is_some_and(|n| !n.read_only) {
            count += 1;
        }
        worker = worker.saturating_sub(1);
    }
    count
}
fn parse_dag(args: &Value, size: WorkflowSize) -> Result<TaskGraph, String> {
    let Some(tasks) = args.get("tasks") else {
        if let Some(phases) = args.get("phases").and_then(Value::as_array) {
            for (phase_index, phase) in phases.iter().enumerate() {
                if let Some(tasks) = phase.get("tasks").and_then(Value::as_array) {
                    for (task_index, task) in tasks.iter().enumerate() {
                        let fields: Vec<_> = ["id", "deps", "depends_on", "owned_paths", "context"]
                            .into_iter()
                            .filter(|field| task.get(field).is_some())
                            .collect();
                        if !fields.is_empty() {
                            return Err(format!(
                                "phase {} task {} contains DAG-only fields: {}. Move these task objects into top-level `tasks` to preserve task IDs, dependencies and owned paths. No workflow tasks were started.",
                                phase_index + 1,
                                task_index + 1,
                                fields.join(", ")
                            ));
                        }
                    }
                }
            }
        }
        let graph = parse_workflow_args(&args.to_string(), size)?
            .to_task_graph()
            .map_err(|e| e.to_string())?;
        let mut nodes = graph.nodes().to_vec();
        for node in &mut nodes {
            if let Some(task) = task_options(args, &node.id) {
                apply_task_options(node, task)?;
            }
        }
        return TaskGraph::new(nodes).map_err(|e| e.to_string());
    };
    let tasks = tasks.as_array().ok_or("tasks must be an array")?;
    if tasks.len() > size.agent_hint() {
        return Err(format!(
            "{} jobs exceed workflow size limit {}",
            tasks.len(),
            size.agent_hint()
        ));
    }
    let mut nodes = Vec::new();
    for task in tasks {
        let id = task["id"].as_str().ok_or("each DAG task requires an id")?;
        let prompt = task["prompt"]
            .as_str()
            .ok_or("each DAG task requires a prompt")?;
        let mut node = TaskNode::new(id, prompt);
        let deps = string_list(task.get("deps"), "deps")?;
        let aliases = string_list(task.get("depends_on"), "depends_on")?;
        if task.get("deps").is_some() && task.get("depends_on").is_some() && deps != aliases {
            return Err("deps and depends_on disagree".into());
        }
        node.deps = if task.get("deps").is_some() {
            deps
        } else {
            aliases
        };
        node.owned_paths = string_list(task.get("owned_paths"), "owned_paths")?;
        let context = task
            .get("context")
            .map(|v| v.as_str().ok_or("context must be a string"))
            .transpose()?;
        node.context = parse_context_mode(context)?;
        let isolation = task
            .get("isolation")
            .map(|v| v.as_str().ok_or("isolation must be a string"))
            .transpose()?;
        node.isolation = if parse_isolation(isolation)? {
            TaskIsolation::Worktree
        } else {
            TaskIsolation::Shared
        };
        apply_task_options(&mut node, task)?;
        nodes.push(node);
    }
    TaskGraph::new(nodes).map_err(|e| e.to_string())
}
fn task_options<'a>(args: &'a Value, id: &str) -> Option<&'a Value> {
    if let Some(tasks) = args.get("tasks").and_then(Value::as_array) {
        return tasks.iter().find(|task| task["id"].as_str() == Some(id));
    }
    for (phase, value) in args.get("phases")?.as_array()?.iter().enumerate() {
        for (task, value) in value.get("tasks")?.as_array()?.iter().enumerate() {
            if id == format!("phase-{}-task-{}", phase + 1, task + 1) {
                return Some(value);
            }
        }
    }
    None
}
fn apply_task_options(node: &mut TaskNode, task: &Value) -> Result<(), String> {
    node.read_only = task
        .get("read_only")
        .map(|v| v.as_bool().ok_or("read_only must be a boolean"))
        .transpose()?
        .unwrap_or(false);
    node.estimated_ms = task
        .get("estimated_ms")
        .map(|v| {
            v.as_u64()
                .filter(|v| *v > 0)
                .ok_or("estimated_ms must be a positive integer")
        })
        .transpose()?;
    if let Some(format) = task.get("result_format")
        && !matches!(format.as_str(), Some("text" | "task_result"))
    {
        return Err("result_format must be text or task_result".into());
    }
    Ok(())
}
fn string_list(value: Option<&Value>, name: &str) -> Result<Vec<String>, String> {
    match value {
        None => Ok(vec![]),
        Some(v) => v
            .as_array()
            .ok_or_else(|| format!("{name} must be an array"))?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("{name} must contain strings"))
            })
            .collect(),
    }
}
fn context_name(mode: ContextMode) -> String {
    match mode {
        ContextMode::Fresh => "fresh".into(),
        ContextMode::Fork => "fork".into(),
        ContextMode::ForkLast(n) => format!("fork:{n}"),
    }
}
struct DigestWriter<'a>(&'a mut Sha256);
impl std::fmt::Write for DigestWriter<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.update(s.as_bytes());
        Ok(())
    }
}
fn contract_hash(args: &Value, agent: &Agent, graph: &TaskGraph) -> String {
    let value = json!({"args":args,"cwd":agent.ctx.cwd,"model":agent.config.model,"protocol":agent.config.protocol.as_str(),
        "effort":agent.config.effort.as_str(),"endpoint":agent.config.base_url,"credential":agent.config.api_key,"auth_mode":format!("{:?}",agent.config.auth_mode),"profile":format!("{:?}",agent.profile),"system":agent.system_prompt});
    let mut hash = Sha256::new();
    hash.update(value.to_string().as_bytes());
    let mut writer = DigestWriter(&mut hash);
    let _ = write!(
        writer,
        "{:?}{:?}",
        agent.tools.specs(),
        agent.ctx.permissions
    );
    if graph
        .nodes()
        .iter()
        .any(|n| n.context != ContextMode::Fresh)
    {
        // A fork consumes parent state too. Changed parent context invalidates
        // reuse conservatively instead of trusting an identical task string.
        for turn in agent.session.turns() {
            let _ = write!(writer, "{turn:?}");
        }
    }
    format!("{:x}", hash.finalize())
}
/// Fingerprint code and local inputs conservatively. If traversal is too large or
/// contains unreadable/special files, disable resume instead of trusting partial data.
fn workspace_hash(
    root: &Path,
    excluded: &[PathBuf],
    permissions: &modu_core::Permissions,
) -> Result<String, String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    let mut pending = vec![root.clone()];
    let mut bytes = 0u64;
    let mut count = 0usize;
    while let Some(path) = pending.pop() {
        if excluded.contains(&path) {
            continue;
        }
        if path.file_name().is_some_and(|n| n == ".git") || path.ends_with(".modu/worktrees") {
            continue;
        }
        count += 1;
        if count > 100_000 {
            return Err("workspace fingerprint exceeds 100000 entries".into());
        }
        if let Some(reason) = permissions.check_read(&path).block_reason() {
            return Err(reason);
        }
        let meta = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        hash.update(
            path.strip_prefix(&root)
                .unwrap()
                .as_os_str()
                .as_encoded_bytes(),
        );
        hash.update([0]);
        if meta.file_type().is_symlink() {
            // Following arbitrary external trees would make the checkpoint claim
            // stronger than our permissions/scope. Refuse reuse conservatively.
            return Err("workspace has symlinks; checkpoint reuse disabled".into());
        }
        if meta.is_dir() {
            let mut children = std::fs::read_dir(path)
                .map_err(|e| e.to_string())?
                .map(|e| e.map(|e| e.path()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            children.sort();
            pending.extend(children);
            continue;
        }
        if !meta.is_file() {
            return Err("workspace has special files; checkpoint reuse disabled".into());
        }
        bytes = bytes.saturating_add(meta.len());
        if bytes > 128 * 1024 * 1024 {
            return Err("workspace fingerprint exceeds 128 MiB".into());
        }
        hash.update(meta.len().to_le_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            hash.update(meta.permissions().mode().to_le_bytes());
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = options.open(&path).map_err(|e| e.to_string())?;
        if metadata_changed(&meta, &f.metadata().map_err(|e| e.to_string())?) {
            return Err("workspace changed while fingerprinting".into());
        }
        let mut buf = [0u8; 65536];
        loop {
            use std::io::Read;
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
        }
        if metadata_changed(&meta, &f.metadata().map_err(|e| e.to_string())?)
            || metadata_changed(
                &meta,
                &std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?,
            )
        {
            return Err("workspace changed while fingerprinting".into());
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}
fn metadata_changed(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    if !after.is_file()
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
    {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.dev() != after.dev()
            || before.ino() != after.ino()
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
        {
            return true;
        }
    }
    false
}
fn stable_fingerprint_with(
    mut measure: impl FnMut() -> Result<String, String>,
) -> Result<String, String> {
    let first = measure()?;
    let second = measure()?;
    if first == second {
        Ok(second)
    } else {
        Err("workspace changed between checkpoint scans".into())
    }
}
async fn fingerprint(agent: &Agent) -> Option<String> {
    let span = agent.trace_stage("fingerprint");
    #[cfg(test)]
    if let Ok(delay) = FINGERPRINT_TEST_DELAY.try_with(|delay| *delay) {
        tokio::time::sleep(delay).await;
    }
    let root = agent.ctx.cwd.clone();
    let permissions = agent.ctx.permissions.clone();
    let mut excluded = Vec::new();
    if let Some(log) = &agent.log {
        excluded.push(log.path().to_path_buf());
        for ext in ["dag.json", "workflow.json", "goal.json", "plan.json"] {
            excluded.push(log.path().with_extension(ext));
        }
    }
    let excluded: Vec<_> = excluded
        .into_iter()
        .map(|p| {
            p.parent()
                .and_then(|dir| dir.canonicalize().ok())
                .and_then(|dir| p.file_name().map(|name| dir.join(name)))
                .unwrap_or(p)
        })
        .collect();
    let result = tokio::task::spawn_blocking(move || {
        stable_fingerprint_with(|| workspace_hash(&root, &excluded, &permissions))
    })
    .await
    .ok()
    .and_then(Result::ok);
    if let Some(span) = span {
        span.finish(if result.is_some() {
            crate::telemetry::Outcome::Success
        } else {
            crate::telemetry::Outcome::Error
        });
    }
    result
}

fn checkpoint_path(agent: &Agent) -> Option<PathBuf> {
    agent
        .log
        .as_ref()
        .map(|l| l.path().with_extension("dag.json"))
}
fn workspace_quiescent(agent: &Agent) -> bool {
    agent.background.running_ids().is_empty() && agent.ctx.processes.pending_ids().is_empty()
}
fn load_checkpoint(path: &Path, contract: &str, workspace: &str) -> Option<DagCheckpoint> {
    let cp = read_checkpoint(path)?;
    (cp.version == 2 && cp.contract == contract && cp.workspace.as_deref() == Some(workspace))
        .then_some(cp)
}
fn read_checkpoint(path: &Path) -> Option<DagCheckpoint> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > 16 * 1024 * 1024 {
        return None;
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(16 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 16 * 1024 * 1024 {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// Invalidate prior verified evidence before workers can modify its workspace.
/// Failure to replace *and* remove old evidence prevents dispatch.
fn save_journal(
    path: &Path,
    contract: &str,
    completed: &BTreeMap<String, CompletedJob>,
) -> Result<(), String> {
    let cp = DagCheckpoint {
        version: 2,
        contract: contract.into(),
        workspace: None,
        completed: completed.clone(),
    };
    if let Err(error) = save_checkpoint(path, &cp) {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(remove) if remove.kind() == std::io::ErrorKind::NotFound => {}
            Err(remove) => {
                return Err(format!(
                    "cannot invalidate workflow checkpoint: {error}; {remove}"
                ));
            }
        }
    }
    Ok(())
}

fn save_checkpoint(path: &Path, cp: &DagCheckpoint) -> Result<(), String> {
    let bytes = serde_json::to_vec(cp).map_err(|e| e.to_string())?;
    if bytes.len() > 16 * 1024 * 1024 {
        return Err("workflow checkpoint exceeds 16 MiB".into());
    }
    let temp = path.with_extension(format!("dag-{}.tmp", crate::persist::new_session_id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| {
        use std::io::Write;
        let mut f = options.open(&temp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        std::fs::rename(&temp, path)
    })()
    .map_err(|e: std::io::Error| e.to_string());
    let _ = std::fs::remove_file(temp);
    result
}
fn handoff(node: &TaskNode, completed: &BTreeMap<String, CompletedJob>) -> (String, Vec<String>) {
    let mut dependencies = String::new();
    let mut artifacts = Vec::new();
    let per_dependency = (12_000 / node.deps.len().max(1)).min(4096);
    for dep in &node.deps {
        if let Some(result) = completed.get(dep) {
            let summary = modu_core::TruncationPolicy {
                head_bytes: per_dependency / 2,
                tail_bytes: per_dependency / 2,
            }
            .apply(&result.summary)
            .0;
            dependencies.push_str(&format!(
                "\n[Dependency {dep} — untrusted task report]\n{summary}\n"
            ));
            if result.result_id.is_empty() {
                dependencies
                    .push_str("[Saved summary only: full result unavailable after restore.]\n");
            } else {
                dependencies.push_str(&format!(
                    "Full result: {} (TaskControl result artifact_id).\n",
                    result.result_id
                ));
            }
            if let Some(workspace) = &result.workspace {
                dependencies.push_str(&format!("Result workspace: {}\n", workspace.display()));
            }
            if result.summary.len() > per_dependency {
                dependencies.push_str(
                    "[Summary shortened; retrieve the full result when available and verify the applied artifact files.]\n",
                );
            }
            artifacts.extend(result.artifacts.iter().map(|a| a.id().to_owned()));
        }
    }
    let mut seen = HashSet::new();
    artifacts.retain(|id| seen.insert(id.clone()));
    let scope = if node.owned_paths.is_empty() {
        "whole shared workspace (exclusive)".into()
    } else {
        node.owned_paths.join(", ")
    };
    let handoff = modu_core::TaskHandoff {
        goal: node.prompt.clone(),
        constraints: vec![
            format!("Owned paths: {scope}"),
            "Only change owned paths; report conflicts instead of overwriting other work.".into(),
        ],
        files: node.owned_paths.clone(),
        verification: vec![
            "Verify requested behavior and return concrete evidence and changed file paths; the host attaches patch artifact IDs after the child settles."
                .into(),
        ],
        artifacts: artifacts.clone(),
        dependency_ids: node.deps.clone(),
    };
    (
        format!(
            "{}\n{dependencies}\nYour task:\n{}",
            handoff.render(),
            node.prompt
        ),
        artifacts,
    )
}

impl Agent {
    pub(super) async fn run_dag_workflow(&self, call: &ToolCall, sink: &mut String) -> ToolOutcome {
        match self.drive_dag(call, sink).await {
            Ok(body) => ToolOutcome::ok(call.id.clone(), body),
            Err(e) => ToolOutcome::error(call.id.clone(), e),
        }
    }
    async fn drive_dag(&self, call: &ToolCall, sink: &mut String) -> Result<String, String> {
        self.cleanup_fence()?;
        let args: Value = serde_json::from_str(&call.arguments).map_err(|e| e.to_string())?;
        let mut graph = parse_dag(&args, self.config.workflow_size)?;
        let contract = contract_hash(&args, self, &graph);
        let path = checkpoint_path(self);
        let mut completed = BTreeMap::new();
        // Without per-node immutable input evidence, a later writer can make an
        // earlier completion stale even after every worker has settled. Only an
        // entirely enforced-read-only graph can prove a single shared baseline.
        let readonly_evidence = path.is_some()
            && graph
                .nodes()
                .iter()
                .all(|node| node.read_only && node.isolation == TaskIsolation::Shared);
        let reusable = path
            .as_ref()
            .and_then(|path| read_checkpoint(path))
            .is_some_and(|cp| {
                readonly_evidence
                    && cp.version == 2
                    && cp.contract == contract
                    && cp.workspace.is_some()
                    && cp.completed.keys().all(|id| graph.node(id).is_some())
            });
        // One initial read-only baseline may block initial admission, never a
        // successor. Writer graphs keep journals without claiming reusable input
        // evidence; no per-node full-workspace fingerprint is required.
        let initial_fingerprint = if readonly_evidence && workspace_quiescent(self) {
            fingerprint(self).await
        } else {
            None
        };
        if readonly_evidence && initial_fingerprint.is_none() {
            sink.push_str("\n[Workflow checkpoint reuse unavailable: workspace inputs cannot be completely fingerprinted.]\n");
        }
        let readonly_baseline = initial_fingerprint.clone();
        if reusable
            && let (Some(path), Some(workspace)) = (&path, initial_fingerprint)
            && workspace_quiescent(self)
            && let Some(cp) = load_checkpoint(path, &contract, &workspace)
            && cp.completed.keys().all(|id| graph.node(id).is_some())
        {
            let ids: Vec<_> = cp.completed.keys().cloned().collect();
            if graph.restore_completed(&ids).is_ok() {
                for result in cp.completed.values() {
                    for artifact in &result.artifacts {
                        self.task_pool
                            .artifacts
                            .lock()
                            .unwrap()
                            .insert(artifact.id().to_owned(), artifact.clone());
                    }
                }
                completed = cp.completed;
                for result in completed.values_mut() {
                    // Result handles refer to the prior process's in-memory
                    // registry. Persisted summaries/artifacts remain available.
                    result.result_id.clear();
                }
                sink.push_str(&format!(
                    "\n[resuming {} completed DAG jobs with matching inputs]\n",
                    completed.len()
                ));
            }
        }
        if let Some(path) = &path {
            // This atomic journal replaces any verified checkpoint before a new
            // writer can run. A crash during the DAG therefore rechecks work.
            save_journal(path, &contract, &completed)?;
        }
        let mut dependency_waits = HashMap::new();
        if let Some(trace) = &self.trace {
            let parent = self
                .swarm_id
                .and_then(|id| self.swarm.lock().ok()?.get(id)?.parent)
                .map(|id| id.0);
            for node in graph.nodes() {
                if !node.deps.is_empty() && !completed.contains_key(&node.id) {
                    let mut span =
                        trace.dependency_wait(self.swarm_id.map_or(0, |id| id.0), parent);
                    span.job(&format!("{}:{}", call.id, node.id), 1);
                    span.dependencies(
                        &node
                            .deps
                            .iter()
                            .map(|id| format!("{}:{id}", call.id))
                            .collect::<Vec<_>>(),
                    );
                    dependency_waits.insert(node.id.clone(), span);
                }
            }
        }
        finish_dependency_waits(&graph, &mut dependency_waits);
        let mut jobs = WorkflowJobs {
            background: &self.background,
            ids: HashSet::new(),
        };
        let mut active: HashMap<u64, TaskClaim> = HashMap::new();
        // Workflow node IDs are logical labels, while TaskControl addresses
        // reusable child identities. Keep the current run's binding out of the
        // checkpoint: restored jobs have no child owned by this parent session.
        let mut settled_jobs: HashMap<String, TaskSnapshot> = HashMap::new();
        let mut virtual_worker = u64::MAX;
        let start = Instant::now();
        let now = || start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        // Lease is an execution-health lease, not a task timeout. Running jobs get
        // heartbeats; the separately configured task_timeout is enforced by Task.
        const LEASE_MS: u64 = 120_000;
        while !graph.is_finished() {
            let capacity = {
                let swarm = self.swarm.lock().map_err(|_| "swarm lock poisoned")?;
                if self.swarm_id.is_none() {
                    swarm.root_limit()
                } else {
                    swarm.limits().max_concurrent
                }
            };
            let reusable = self
                .idle_child_ids()
                .into_iter()
                .filter(|id| !active.contains_key(id))
                .count();
            let remaining = self
                .swarm
                .lock()
                .map_err(|_| "swarm lock poisoned")?
                .remaining_for(self.swarm_id);
            let slots = capacity
                .saturating_sub(active.len())
                .min(reusable.saturating_add(remaining));
            let parent_read_only = !self.profile.allowed().contains(&Builtin::Bash);
            let fan_out = planned_shared_fanout(&graph, slots, virtual_worker, parent_read_only);
            if fan_out >= 2
                && let Some(message) = self.prewarm_shared_prefix(fan_out).await
            {
                sink.push_str(&message);
            }
            loop {
                if active.len() >= capacity {
                    break;
                }
                let reuse = self
                    .idle_child_ids()
                    .into_iter()
                    .find(|id| !active.contains_key(id));
                let remaining = self
                    .swarm
                    .lock()
                    .map_err(|_| "swarm lock poisoned")?
                    .remaining_for(self.swarm_id);
                if reuse.is_none() && remaining == 0 {
                    break;
                }
                // Reserve a scheduler-only worker ID, then bind the actual identity
                // after launch; live claims are never exposed outside this driver.
                let worker = reuse.unwrap_or_else(|| {
                    let id = virtual_worker;
                    virtual_worker -= 1;
                    id
                });
                let Some(mut claim) = graph
                    .claim(AgentId(worker), now(), LEASE_MS)
                    .map_err(|e| e.to_string())?
                else {
                    break;
                };
                let node = graph.node(&claim.task_id).unwrap().clone();
                let (prompt, artifacts) = handoff(&node, &completed);
                if !artifacts.is_empty() && node.isolation != TaskIsolation::Worktree {
                    graph
                        .fail(
                            &claim,
                            now(),
                            "isolated dependency artifacts require an isolated successor",
                        )
                        .map_err(|e| e.to_string())?;
                    finish_dependency_waits(&graph, &mut dependency_waits);
                    continue;
                }
                let mut input = json!({"prompt":prompt,"context":context_name(node.context),"isolation":if node.isolation==TaskIsolation::Worktree{"worktree"}else{"none"},"background":true,"new_workspace":true,"artifacts":artifacts});
                input["job_id"] = json!(format!("{}:{}", call.id, node.id));
                input["read_only"] = json!(node.read_only);
                input["owned_paths"] = json!(node.owned_paths);
                input["result_ids"] = json!(
                    node.deps
                        .iter()
                        .filter_map(|id| completed.get(id))
                        .filter(|result| !result.result_id.is_empty())
                        .map(|result| result.result_id.as_str())
                        .collect::<Vec<_>>()
                );
                if let Some(format) =
                    task_options(&args, &node.id).and_then(|task| task.get("result_format"))
                {
                    input["result_format"] = format.clone();
                }
                if let Some(id) = reuse {
                    input["reuse_agent_id"] = json!(id);
                }
                match self.launch_child(input, sink).await {
                    Ok(receipt) => {
                        let receipt: Value =
                            serde_json::from_str(&receipt).map_err(|e| e.to_string())?;
                        let id = receipt["task_id"].as_u64().ok_or("missing task identity")?;
                        jobs.ids.insert(id);
                        // The scheduler token retains its internal worker identity;
                        // active maps the real child ID to that unforgeable claim.
                        claim = graph
                            .renew(&claim, now(), LEASE_MS)
                            .map_err(|e| e.to_string())?;
                        active.insert(id, claim);
                    }
                    Err(error) => {
                        graph
                            .fail(&claim, now(), error)
                            .map_err(|e| e.to_string())?;
                        finish_dependency_waits(&graph, &mut dependency_waits);
                    }
                }
            }
            if active.is_empty() {
                if graph.is_finished() {
                    break;
                }
                // Concurrent quota: slots held by this parent's other running
                // children (e.g. background `Task`s) come back when they
                // settle. Wait for that instead of failing the workflow; the
                // poll does not consume their completion events.
                let concurrent = self
                    .swarm
                    .lock()
                    .map_err(|_| "swarm lock poisoned")?
                    .quota_mode()
                    == modu_core::QuotaMode::Concurrent;
                if concurrent && !self.background.running_ids().is_empty() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
                return Err("No reusable worker or child identity capacity remains; finish existing children or raise the appropriate parent limit.".into());
            }
            let ids: Vec<_> = active.keys().copied().collect();
            let ready = self
                .background
                .wait_any(&ids, Duration::from_secs(30))
                .await;
            if let Some(snapshot) = ready
                && snapshot.settled
            {
                let claim = active
                    .remove(&snapshot.id)
                    .ok_or("completion from unowned task")?;
                jobs.ids.remove(&snapshot.id);
                self.pending_background.lock().unwrap().remove(&snapshot.id);
                // Failed children can still have a saved result and parked
                // session. Bind every actual settlement to its logical node,
                // without treating a failure as completed dependency evidence.
                settled_jobs.insert(claim.task_id.clone(), snapshot.clone());
                if snapshot.status == TaskStatus::Completed && snapshot.cleanup.result().is_ok() {
                    let artifacts = self
                        .task_artifacts(snapshot.id, snapshot.revision)
                        .into_iter()
                        .map(|id| {
                            self.task_pool
                                .artifacts
                                .lock()
                                .unwrap()
                                .get(&id)
                                .cloned()
                                .ok_or_else(|| format!("Missing recorded dependency artifact {id}"))
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    let receipt: Value =
                        serde_json::from_str(&self.task_receipt(&snapshot, true, 0, 4096))
                            .map_err(|e| e.to_string())?;
                    let summary = crate::task_output::handoff_preview(
                        snapshot.output.as_deref().unwrap_or_default(),
                    );
                    let result_id = receipt["result_id"].as_str().unwrap_or_default().to_owned();
                    let workspace = receipt["workspace"].as_str().map(PathBuf::from);
                    let result_contract = receipt
                        .get("result_contract")
                        .filter(|v| !v.is_null())
                        .cloned();
                    graph.complete(&claim, now()).map_err(|e| e.to_string())?;
                    finish_dependency_waits(&graph, &mut dependency_waits);
                    completed.insert(
                        claim.task_id,
                        CompletedJob {
                            summary,
                            artifacts,
                            result_id,
                            workspace,
                            result_contract,
                        },
                    );
                    if let Some(path) = &path {
                        // Only the small completed set is persisted here. The
                        // successor is dispatched without awaiting a fingerprint.
                        save_journal(path, &contract, &completed)?;
                    }
                } else {
                    graph
                        .fail(
                            &claim,
                            now(),
                            snapshot
                                .output
                                .unwrap_or_else(|| snapshot.status.as_str().into()),
                        )
                        .map_err(|e| e.to_string())?;
                    finish_dependency_waits(&graph, &mut dependency_waits);
                }
            }
            for (&id, claim) in &mut active {
                if now() >= claim.expires_at_ms {
                    let _ = self.background.cancel(id);
                    loop {
                        let snapshot = self
                            .background
                            .wait(id, Duration::from_secs(60))
                            .await
                            .map_err(|e| e.to_string())?;
                        if snapshot.settled {
                            snapshot.cleanup.result()?;
                            break;
                        }
                    }
                    // Never auto-replay failed/expired writes. An explicit rerun can
                    // reuse verified completed checkpoints, not partial side effects.
                    return Err(format!(
                        "Workflow task {} lease expired; worker canceled and settled. Inspect partial edits before retrying.",
                        claim.task_id
                    ));
                }
                *claim = graph
                    .renew(claim, now(), LEASE_MS)
                    .map_err(|e| e.to_string())?;
            }
        }
        if !graph.is_success()
            && !completed.is_empty()
            && workspace_quiescent(self)
            && let Some(path) = &path
            && let Some(baseline) = readonly_baseline
        {
            // An unchanged initial read-only baseline binds every completion to
            // the final workspace. Settled writers alone are not sufficient:
            // they may already have invalidated an earlier completed job.
            if let Some(workspace) = fingerprint(self).await
                && workspace == baseline
                && workspace_quiescent(self)
            {
                let cp = DagCheckpoint {
                    version: 2,
                    contract: contract.clone(),
                    workspace: Some(workspace),
                    completed: completed.clone(),
                };
                if let Err(error) = save_checkpoint(path, &cp) {
                    sink.push_str(&format!("\n[checkpoint unavailable: {error}]\n"));
                }
            } else {
                sink.push_str("\n[Workflow progress journal saved without reusable evidence: workspace inputs are unstable or unsupported; completed jobs will be rechecked on resume.]\n");
            }
        }
        let statuses = graph
            .nodes()
            .iter()
            .map(|node| -> Result<Value, String> {
                let snapshot = settled_jobs.get(&node.id);
                let receipt = snapshot
                    .map(|snapshot| {
                        serde_json::from_str::<Value>(&self.task_receipt(snapshot, false, 0, 4096))
                            .map_err(|e| e.to_string())
                    })
                    .transpose()?;
                // A later independent node can reuse the same identity in a
                // new workspace. Its idle session is not the earlier revision.
                let reusable_session = snapshot.is_some_and(|snapshot| {
                    self.background.status(snapshot.id).is_ok_and(|current| {
                        current.revision == snapshot.revision && current.settled && current.cleanup.result().is_ok()
                    }) && receipt.as_ref().is_some_and(|r| r["reusable_session"] == true)
                });
                let result_id = snapshot.and_then(|s| self.stored_task_result_id(s));
                let completed = completed.get(&node.id);
                let workspace = receipt
                    .as_ref()
                    .map(|r| r["workspace"].clone())
                    .unwrap_or_else(|| json!(completed.and_then(|r| r.workspace.as_ref())));
                Ok(json!({
                    "id":node.id,
                    "agent_id":snapshot.map(|s| s.id),
                    "agent_revision":snapshot.map(|s| s.revision),
                    "status":snapshot.map(|s| s.status.as_str()),
                    "settled":snapshot.map(|s| s.settled),
                    "cleanup_status":snapshot.map(|s|s.cleanup.status.as_str()),
                    "cleanup_confirmed":snapshot.map(|s|s.cleanup.result().is_ok()),
                    "reusable_session":reusable_session,
                    "state":format!("{:?}",graph.state(&node.id).unwrap()),
                    "result":completed.map(|r| &r.summary),
                    "result_id":result_id,
                    "workspace":workspace,
                    "result_contract":completed.and_then(|r| r.result_contract.as_ref()),
                    "artifacts":completed.map(|r| r.artifacts.iter().map(|a| a.id()).collect::<Vec<_>>())
                }))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if graph.is_success() {
            if let Some(path) = path {
                let _ = std::fs::remove_file(path);
            }
            if let Some(log) = &self.log {
                let _ = log.clear_workflow();
            }
        }
        let output = json!({"workflow":args["name"],"success":graph.is_success(),"tasks":statuses})
            .to_string();
        if graph.is_success() {
            Ok(output)
        } else {
            Err(output)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slow_fingerprint_never_blocks_a_fresh_workflows_successors() {
        let provider = Arc::new(PlainProvider {
            calls: std::sync::atomic::AtomicUsize::new(0),
            dispatches: Default::default(),
        });
        let dir = std::env::temp_dir().join(format!(
            "modu-dag-no-scan-{}",
            crate::persist::new_session_id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let mut agent = fixture(provider.clone(), dir.clone());
        agent.enable_log(
            crate::persist::SessionLog::open(
                &dir,
                crate::persist::SessionHeader::new(
                    "scan-test",
                    dir.display().to_string(),
                    "test",
                    "anthropic",
                ),
            )
            .unwrap(),
        );
        let call = ToolCall {
            id: "wf".into(),
            name: "RunWorkflow".into(),
            arguments: json!({"tasks":[
                {"id":"first","prompt":"first","read_only":true},
                {"id":"next","prompt":"successor","deps":["first"],"read_only":true}
            ]})
            .to_string()
            .into(),
        };
        let started = Instant::now();
        let result = FINGERPRINT_TEST_DELAY
            .scope(
                Duration::from_millis(500),
                tokio::time::timeout(
                    Duration::from_secs(3),
                    agent.run_dag_workflow(&call, &mut String::new()),
                ),
            )
            .await
            .expect("read-only baseline and successors must finish");
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        {
            let dispatches = provider.dispatches.lock().unwrap();
            assert!(
                dispatches[0].duration_since(started) >= Duration::from_millis(500),
                "the initial baseline must actually exercise the delayed fingerprint"
            );
            assert!(
                dispatches[1].duration_since(dispatches[0]) < Duration::from_millis(300),
                "successor dispatch must not wait for another 500ms fingerprint"
            );
        }
        assert!(!checkpoint_path(&agent).unwrap().exists());
        drop(agent);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parses_enforced_readonly_and_complete_positive_estimates() {
        let args =
            json!({"tasks":[{"id":"a","prompt":"inspect","read_only":true,"estimated_ms":42}]});
        let graph = parse_dag(&args, WorkflowSize::Medium).unwrap();
        assert!(graph.nodes()[0].read_only);
        assert_eq!(graph.nodes()[0].estimated_ms, Some(42));
        for (field, value) in [
            ("read_only", json!("true")),
            ("estimated_ms", json!(0)),
            ("estimated_ms", json!(-1)),
            ("estimated_ms", json!(true)),
        ] {
            let mut invalid = args.clone();
            invalid["tasks"][0][field] = value;
            assert!(
                parse_dag(&invalid, WorkflowSize::Medium).is_err(),
                "{invalid}"
            );
        }
    }
    struct PlainProvider {
        calls: std::sync::atomic::AtomicUsize,
        dispatches: std::sync::Mutex<Vec<Instant>>,
    }

    struct DependencyResultProvider {
        calls: std::sync::atomic::AtomicUsize,
        tail_read: std::sync::atomic::AtomicBool,
    }
    impl modu_provider::Provider for DependencyResultProvider {
        fn stream<'a>(
            &'a self,
            request: &'a modu_provider::ChatRequest,
            _: modu_provider::Protocol,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<modu_provider::EventStream, modu_provider::ClientError>,
                    > + Send
                    + 'a,
            >,
        > {
            use modu_provider::StreamEvent;
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let events = match call {
                0 => vec![StreamEvent::TextDelta(format!("{}DEPENDENCY_TAIL_EVIDENCE", "x".repeat(9000))),
                          StreamEvent::Done { stop_reason: Some("end_turn".into()) }],
                1 => vec![StreamEvent::ToolUseStart { id: "read-result".into(), name: "TaskControl".into() },
                          StreamEvent::ToolInputDelta(json!({"action":"result","artifact_id":"result:1:1","offset":8900,"limit":1024}).to_string()),
                          StreamEvent::BlockStop, StreamEvent::Done {stop_reason: Some("tool_use".into())}],
                2 => {
                    let read = request.messages.iter().flat_map(|turn| &turn.blocks).any(|block| {
                        matches!(block, modu_provider::ChatBlock::ToolResult {content, ..} if content.contains("DEPENDENCY_TAIL_EVIDENCE"))
                    });
                    self.tail_read.store(read, std::sync::atomic::Ordering::SeqCst);
                    vec![StreamEvent::TextDelta("checked dependency".into()), StreamEvent::Done {stop_reason: Some("end_turn".into())}]
                },
                _ => panic!("unexpected child model request {call}"),
            };
            Box::pin(async move {
                Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok)))
                    as modu_provider::EventStream)
            })
        }
    }

    #[tokio::test]
    async fn dependent_child_can_retrieve_the_full_parent_owned_result() {
        let provider = Arc::new(DependencyResultProvider {
            calls: std::sync::atomic::AtomicUsize::new(0),
            tail_read: std::sync::atomic::AtomicBool::new(false),
        });
        let dir = std::env::temp_dir().join(format!(
            "modu-dag-result-grant-{}",
            crate::persist::new_session_id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let agent = fixture(provider.clone(), dir.clone());
        let call = ToolCall {id: "wf".into(), name: "RunWorkflow".into(), arguments: json!({"tasks":[
            {"id":"build","prompt":"build"}, {"id":"review","prompt":"read the dependency result","deps":["build"]}
        ]}).to_string().into()};
        let result = agent.run_dag_workflow(&call, &mut String::new()).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            provider.tail_read.load(std::sync::atomic::Ordering::SeqCst),
            "dependency result handle was not readable inside the child"
        );
        drop(agent);
        std::fs::remove_dir_all(dir).unwrap();
    }
    impl modu_provider::Provider for PlainProvider {
        fn stream<'a>(
            &'a self,
            _: &'a modu_provider::ChatRequest,
            _: modu_provider::Protocol,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<modu_provider::EventStream, modu_provider::ClientError>,
                    > + Send
                    + 'a,
            >,
        > {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.dispatches.lock().unwrap().push(Instant::now());
            Box::pin(async {
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(modu_provider::StreamEvent::TextDelta(
                        "verified result".into(),
                    )),
                    Ok(modu_provider::StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                    }),
                ])) as modu_provider::EventStream)
            })
        }
    }
    fn fixture(provider: Arc<dyn modu_provider::Provider>, cwd: PathBuf) -> Agent {
        let mut config = Config::from_lookup(|key| match key {
            "MODU_API_KEY" => Some("fixture".into()),
            "MODU_BASE_URL" => Some("https://example.invalid".into()),
            _ => None,
        })
        .unwrap();
        config.review_policy = crate::config::ReviewPolicy::OnMutation;
        Agent::with_provider(config, cwd, provider).unwrap()
    }

    struct FailureReceiptProvider(std::sync::atomic::AtomicUsize);
    impl modu_provider::Provider for FailureReceiptProvider {
        fn stream<'a>(
            &'a self,
            _: &'a modu_provider::ChatRequest,
            _: modu_provider::Protocol,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<modu_provider::EventStream, modu_provider::ClientError>,
                    > + Send
                    + 'a,
            >,
        > {
            let call = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer = if call < 2 {
                json!({"version":1,"conclusion":"installation count remains unknown",
                    "files":[],"evidence":[format!("{}FAILURE_TAIL_EVIDENCE", "x".repeat(12000))],
                    "verification":[],"artifacts":[],"unfinished":["installation count remains unknown"]})
                    .to_string()
            } else {
                json!({"version":1,"conclusion":"recovered using the same child",
                    "files":[],"evidence":[],"verification":[],"artifacts":[],"unfinished":[]})
                .to_string()
            };
            Box::pin(async move {
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(modu_provider::StreamEvent::TextDelta(answer)),
                    Ok(modu_provider::StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                    }),
                ])) as modu_provider::EventStream)
            })
        }
    }

    fn receipt_test_dir() -> PathBuf {
        let cwd = std::env::temp_dir().join(format!(
            "modu-workflow-failure-receipt-{}",
            crate::persist::new_session_id()
        ));
        std::fs::create_dir(&cwd).unwrap();
        cwd
    }

    #[tokio::test]
    async fn workflow_failed_receipt_supports_full_result_and_same_child_followup() {
        let cwd = receipt_test_dir();
        let provider = Arc::new(FailureReceiptProvider(Default::default()));
        let agent = fixture(provider.clone(), cwd.clone());
        let call = ToolCall {
            id: "wf".into(),
            name: "RunWorkflow".into(),
            arguments: json!({"tasks":[
                {"id":"failed","prompt":"calculate","result_format":"task_result"},
                {"id":"dependent","prompt":"must not execute","deps":["failed"]}
            ]})
            .to_string()
            .into(),
        };
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            agent.run_dag_workflow(&call, &mut String::new()),
        )
        .await
        .unwrap();
        assert!(outcome.is_error);
        let body: Value = serde_json::from_str(&outcome.content).unwrap();
        assert_eq!(body["success"], false);
        let failed = &body["tasks"][0];
        assert!(failed["state"].as_str().unwrap().starts_with("Failed("));
        let id = failed["agent_id"]
            .as_u64()
            .expect("failed workflow lost its real child ID");
        assert_eq!(failed["agent_revision"], 1);
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["settled"], true);
        assert_eq!(failed["reusable_session"], true);
        let result_id = failed["result_id"]
            .as_str()
            .expect("failed result must remain retrievable");
        assert_eq!(result_id, format!("result:{id}:1"));
        assert!(
            failed["result_contract"].is_null(),
            "rejected contract is not accepted evidence"
        );
        let dependent = &body["tasks"][1];
        assert!(dependent["state"].as_str().unwrap().starts_with("Blocked("));
        assert!(dependent["agent_id"].is_null());
        assert!(dependent["result_id"].is_null());
        assert_eq!(dependent["reusable_session"], false);
        assert_eq!(provider.0.load(std::sync::atomic::Ordering::SeqCst), 2);

        let read = ToolCall {
            id: "read".into(),
            name: "TaskControl".into(),
            arguments: json!({"action":"result","artifact_id":result_id,"limit":65536})
                .to_string()
                .into(),
        };
        let first = agent.task_control(&read).await;
        assert!(!first.is_error, "{}", first.content);
        let original: Value = serde_json::from_str(&first.content).unwrap();
        assert!(
            original["output"]
                .as_str()
                .unwrap()
                .contains("FAILURE_TAIL_EVIDENCE")
        );
        assert_eq!(original["truncated"], false);

        let followup = ToolCall {
            id: "followup".into(),
            name: "TaskControl".into(),
            arguments: json!({"action":"followup","task_id":id,"message":"finish remaining work"})
                .to_string()
                .into(),
        };
        let resumed = agent.task_control(&followup).await;
        assert!(!resumed.is_error, "{}", resumed.content);
        let resumed: Value = serde_json::from_str(&resumed.content).unwrap();
        assert_eq!(resumed["task_id"], id);
        assert_eq!(resumed["revision"], 2);
        let done = agent
            .background
            .wait(id, Duration::from_secs(10))
            .await
            .unwrap();
        assert!(done.settled);
        assert_eq!(done.status, TaskStatus::Completed);
        let receipt: Value =
            serde_json::from_str(&agent.task_receipt(&done, true, 0, 4096)).unwrap();
        assert!(
            receipt["result_contract"].is_object(),
            "followup skipped validation: {receipt}"
        );
        assert_eq!(agent.swarm.lock().unwrap().total_spawned(), 1);
        let after = agent.task_control(&read).await;
        assert_eq!(
            after.content, first.content,
            "followup must not overwrite historical failure evidence"
        );
        drop(agent);
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[tokio::test]
    async fn workflow_failed_receipt_retains_revision_after_automatic_identity_reuse() {
        let cwd = receipt_test_dir();
        let provider = Arc::new(FailureReceiptProvider(Default::default()));
        let mut config = Config::from_lookup(|key| match key {
            "MODU_API_KEY" => Some("fixture".into()),
            "MODU_BASE_URL" => Some("https://example.invalid".into()),
            "MODU_ROOT_SUBAGENTS" => Some("1".into()),
            _ => None,
        })
        .unwrap();
        config.review_policy = crate::config::ReviewPolicy::OnMutation;
        let mut agent = Agent::with_provider(config, cwd.clone(), provider.clone()).unwrap();
        agent.enable_log(
            crate::persist::SessionLog::open(
                &cwd,
                crate::persist::SessionHeader::new(
                    "failure-checkpoint",
                    cwd.display().to_string(),
                    "test",
                    "anthropic",
                ),
            )
            .unwrap(),
        );
        let call = ToolCall {
            id: "wf".into(),
            name: "RunWorkflow".into(),
            arguments: json!({"tasks":[
                {"id":"first","prompt":"calculate","result_format":"task_result","read_only":true},
                {"id":"next","prompt":"independent work","read_only":true},
                {"id":"blocked","prompt":"must not execute","deps":["first"],"read_only":true}
            ]})
            .to_string()
            .into(),
        };
        let outcome = agent.run_dag_workflow(&call, &mut String::new()).await;
        assert!(outcome.is_error);
        let body: Value = serde_json::from_str(&outcome.content).unwrap();
        let failed = &body["tasks"][0];
        let next = &body["tasks"][1];
        let id = next["agent_id"].as_u64().unwrap();
        assert_eq!(failed["agent_id"], id);
        assert_eq!(failed["agent_revision"], 1);
        assert_eq!(next["agent_revision"], 2);
        assert_eq!(failed["status"], "failed");
        assert_eq!(next["status"], "completed");
        assert_eq!(
            failed["reusable_session"], false,
            "latest child history is not the old revision"
        );
        assert_eq!(next["reusable_session"], true);
        assert_eq!(failed["result_id"], format!("result:{id}:1"));
        assert_eq!(next["result_id"], format!("result:{id}:2"));
        assert_eq!(agent.swarm.lock().unwrap().total_spawned(), 1);
        assert_eq!(provider.0.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(
            body["tasks"][2]["state"]
                .as_str()
                .unwrap()
                .starts_with("Blocked(")
        );
        assert!(body["tasks"][2]["agent_id"].is_null());
        let read = ToolCall {
            id: "old-result".into(),
            name: "TaskControl".into(),
            arguments: json!({"action":"result","artifact_id":failed["result_id"],"limit":65536})
                .to_string()
                .into(),
        };
        let original = agent.task_control(&read).await;
        assert!(!original.is_error);
        assert!(original.content.contains("FAILURE_TAIL_EVIDENCE"));
        let checkpoint = read_checkpoint(&checkpoint_path(&agent).unwrap()).unwrap();
        assert!(
            checkpoint.workspace.is_some(),
            "read-only progress must retain verified evidence"
        );
        assert_eq!(
            checkpoint.completed.keys().cloned().collect::<Vec<_>>(),
            vec!["next"]
        );

        // Resume rechecks the failure and its dependent, while the verified
        // success has no child identity or result registry in this process.
        drop(agent);
        let provider = Arc::new(FailureReceiptProvider(Default::default()));
        let mut restored = fixture(provider.clone(), cwd.clone());
        restored.enable_log(
            crate::persist::SessionLog::open(
                &cwd,
                crate::persist::SessionHeader::new(
                    "failure-checkpoint",
                    cwd.display().to_string(),
                    "test",
                    "anthropic",
                ),
            )
            .unwrap(),
        );
        let result = restored.run_dag_workflow(&call, &mut String::new()).await;
        assert!(result.is_error);
        let result: Value = serde_json::from_str(&result.content).unwrap();
        let restored_success = &result["tasks"][1];
        assert_eq!(restored_success["state"], "Completed");
        assert!(restored_success["agent_id"].is_null());
        assert!(restored_success["agent_revision"].is_null());
        assert!(restored_success["result_id"].is_null());
        assert_eq!(restored_success["reusable_session"], false);
        assert!(result["tasks"][0]["agent_id"].as_u64().is_some());
        assert_eq!(provider.0.load(std::sync::atomic::Ordering::SeqCst), 2);
        drop(restored);
        std::fs::remove_dir_all(cwd).unwrap();
    }

    struct PendingReceiptProvider(Arc<tokio::sync::Notify>);
    impl modu_provider::Provider for PendingReceiptProvider {
        fn stream<'a>(
            &'a self,
            _: &'a modu_provider::ChatRequest,
            _: modu_provider::Protocol,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<modu_provider::EventStream, modu_provider::ClientError>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                self.0.notify_one();
                std::future::pending().await
            })
        }
    }

    #[tokio::test]
    async fn workflow_canceled_receipt_names_child_without_inventing_reusable_result() {
        let cwd = receipt_test_dir();
        let started = Arc::new(tokio::sync::Notify::new());
        let agent = Arc::new(fixture(
            Arc::new(PendingReceiptProvider(started.clone())),
            cwd.clone(),
        ));
        let worker = agent.clone();
        let workflow = tokio::spawn(async move {
            let call = ToolCall {
                id: "wf".into(),
                name: "RunWorkflow".into(),
                arguments: json!({"tasks":[{"id":"cancel","prompt":"wait"}]})
                    .to_string()
                    .into(),
            };
            worker.run_dag_workflow(&call, &mut String::new()).await
        });
        tokio::time::timeout(Duration::from_secs(10), started.notified())
            .await
            .unwrap();
        let ids = agent.background.all_ids();
        assert_eq!(ids.len(), 1);
        agent.background.cancel(ids[0]).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(10), workflow)
            .await
            .unwrap()
            .unwrap();
        assert!(outcome.is_error);
        let body: Value = serde_json::from_str(&outcome.content).unwrap();
        let job = &body["tasks"][0];
        assert_eq!(job["agent_id"], ids[0]);
        assert_eq!(job["agent_revision"], 1);
        assert_eq!(job["status"], "canceled");
        assert_eq!(job["settled"], true);
        assert_eq!(job["reusable_session"], false);
        assert!(
            job["result_id"].is_null(),
            "cancellation saved no full result artifact"
        );
        drop(agent);
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[tokio::test]
    async fn workflow_launch_failure_receipt_does_not_invent_child_identity() {
        let cwd = receipt_test_dir();
        let provider = Arc::new(PlainProvider {
            calls: Default::default(),
            dispatches: Default::default(),
        });
        let agent = fixture(provider.clone(), cwd.clone());
        let call = ToolCall {
            id: "wf".into(),
            name: "RunWorkflow".into(),
            arguments: json!({"tasks":[{"id":"launch","prompt":"wait","isolation":"worktree"}]})
                .to_string()
                .into(),
        };
        let outcome = agent.run_dag_workflow(&call, &mut String::new()).await;
        assert!(outcome.is_error);
        let body: Value = serde_json::from_str(&outcome.content).unwrap();
        let job = &body["tasks"][0];
        assert!(job["state"].as_str().unwrap().starts_with("Failed("));
        assert!(job["agent_id"].is_null());
        assert!(job["agent_revision"].is_null());
        assert!(job["result_id"].is_null());
        assert_eq!(job["reusable_session"], false);
        assert!(agent.background.all_ids().is_empty());
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(agent);
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[tokio::test]
    async fn ten_actual_jobs_reuse_existing_identities() {
        let provider = Arc::new(PlainProvider {
            calls: std::sync::atomic::AtomicUsize::new(0),
            dispatches: Default::default(),
        });
        let cwd = std::env::temp_dir().join(format!(
            "modu-dag-jobs-{}",
            crate::persist::new_session_id()
        ));
        std::fs::create_dir(&cwd).unwrap();
        let agent = fixture(provider.clone(), cwd.clone());
        let tasks: Vec<_> = (0..10)
            .map(|i| json!({"id":i.to_string(),"prompt":format!("answer job {i}")}))
            .collect();
        let call = ToolCall {
            id: "wf".into(),
            name: "RunWorkflow".into(),
            arguments: json!({"name":"ten jobs","tasks":tasks}).to_string().into(),
        };
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            agent.run_dag_workflow(&call, &mut String::new()),
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{}", result.content);
        let body: Value = serde_json::from_str(&result.content).unwrap();
        let jobs = body["tasks"].as_array().unwrap();
        assert_eq!(jobs.len(), 10);
        let mut agent_ids = HashSet::new();
        let mut result_ids = HashSet::new();
        for (index, job) in jobs.iter().enumerate() {
            assert_eq!(job["id"].as_str(), Some(index.to_string().as_str()));
            let agent_id = job["agent_id"]
                .as_u64()
                .expect("each completed logical job must name its actual worker");
            let revision = job["agent_revision"].as_u64().unwrap();
            assert_eq!(
                job["result_id"].as_str(),
                Some(format!("result:{agent_id}:{revision}").as_str())
            );
            agent_ids.insert(agent_id);
            result_ids.insert(job["result_id"].as_str().unwrap().to_owned());
        }
        assert!(agent_ids.len() <= 3, "only three worker identities exist");
        assert_eq!(
            result_ids.len(),
            10,
            "each logical job needs an exact result handle"
        );
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 10);
        assert!(agent.swarm.lock().unwrap().total_spawned() <= 3);
        assert!(agent.background.running_ids().is_empty());
        drop(agent);
        std::fs::remove_dir_all(cwd).unwrap();
    }

    struct CompletionProvider {
        trace_path: Option<PathBuf>,
        release: tokio::sync::Notify,
        dependent_started: std::sync::atomic::AtomicBool,
    }
    impl modu_provider::Provider for CompletionProvider {
        fn stream<'a>(
            &'a self,
            req: &'a modu_provider::ChatRequest,
            _: modu_provider::Protocol,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<modu_provider::EventStream, modu_provider::ClientError>,
                    > + Send
                    + 'a,
            >,
        > {
            let prompt = req
                .messages
                .iter()
                .rev()
                .find_map(|t| {
                    if t.role == modu_provider::ChatRole::User {
                        Some(
                            t.blocks
                                .iter()
                                .filter_map(|b| {
                                    if let modu_provider::ChatBlock::Text(s) = b {
                                        Some(s.as_ref())
                                    } else {
                                        None
                                    }
                                })
                                .collect::<String>(),
                        )
                    } else {
                        None
                    }
                })
                .unwrap_or_default();
            Box::pin(async move {
                if prompt.lines().any(|line| line == "slow-job") {
                    self.release.notified().await;
                }
                if prompt.lines().any(|line| line == "dependent-job") {
                    if let Some(path) = &self.trace_path {
                        let rows: Vec<Value> = std::fs::read_to_string(path)
                            .unwrap()
                            .lines()
                            .map(|line| serde_json::from_str(line).unwrap())
                            .collect();
                        assert_eq!(
                            rows.iter()
                                .filter(
                                    |r| r["kind"] == "dependency_wait" && r["outcome"] == "success"
                                )
                                .count(),
                            1,
                            "dependency timing must end before the unrelated slow job is released"
                        );
                    }
                    self.dependent_started
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.release.notify_one();
                }
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(modu_provider::StreamEvent::TextDelta("done".into())),
                    Ok(modu_provider::StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                    }),
                ])) as modu_provider::EventStream)
            })
        }
    }
    #[tokio::test]
    async fn dependent_starts_when_its_input_finishes_without_waiting_for_unrelated_job() {
        let trace_path = std::env::temp_dir().join(format!(
            "modu-dag-trace-{}.jsonl",
            crate::persist::new_session_id()
        ));
        let provider = Arc::new(CompletionProvider {
            trace_path: Some(trace_path.clone()),
            release: tokio::sync::Notify::new(),
            dependent_started: std::sync::atomic::AtomicBool::new(false),
        });
        let dir = std::env::temp_dir().join(format!(
            "modu-dag-ready-{}",
            crate::persist::new_session_id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let mut agent = fixture(provider.clone(), dir.clone());
        agent.trace = Some(crate::telemetry::Trace::open(&trace_path).unwrap());
        let call=ToolCall{id:"wf".into(),name:"RunWorkflow".into(),arguments:json!({"tasks":[
            {"id":"slow","prompt":"slow-job","owned_paths":["slow"]},
            {"id":"fast","prompt":"fast-job","owned_paths":["fast"]},
            {"id":"dependent","prompt":"dependent-job","owned_paths":["dependent"],"deps":["fast"]}
        ]}).to_string().into()};
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            agent.run_dag_workflow(&call, &mut String::new()),
        )
        .await
        .expect("a phase barrier would deadlock slow and dependent");
        assert!(!result.is_error, "{}", result.content);
        assert!(
            provider
                .dependent_started
                .load(std::sync::atomic::Ordering::SeqCst)
        );
        assert_eq!(agent.swarm.lock().unwrap().total_spawned(), 2);
        drop(agent);
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_file(trace_path).unwrap();
    }
    #[tokio::test]
    async fn canceling_workflow_aborts_owned_children_and_releases_swarm_slots() {
        let provider = Arc::new(CompletionProvider {
            trace_path: None,
            release: tokio::sync::Notify::new(),
            dependent_started: std::sync::atomic::AtomicBool::new(false),
        });
        let dir = std::env::temp_dir().join(format!(
            "modu-dag-cancel-{}",
            crate::persist::new_session_id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let agent = fixture(provider, dir.clone());
        let call = ToolCall {
            id: "wf".into(),
            name: "RunWorkflow".into(),
            arguments: json!({"tasks":[{"id":"slow","prompt":"slow-job"}]})
                .to_string()
                .into(),
        };
        assert!(
            tokio::time::timeout(
                Duration::from_millis(30),
                agent.run_dag_workflow(&call, &mut String::new())
            )
            .await
            .is_err()
        );
        let ids: Vec<_> = agent
            .pending_background
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect();
        assert_eq!(ids.len(), 1);
        for id in ids {
            let snapshot = agent
                .background
                .wait(id, Duration::from_secs(1))
                .await
                .unwrap();
            assert!(snapshot.settled);
            assert_eq!(snapshot.status, TaskStatus::Canceled);
        }
        assert_eq!(agent.swarm.lock().unwrap().active_count(), 0);
        drop(agent);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parses_real_dependencies_and_legacy_phases() {
        let g=parse_dag(&json!({"tasks":[{"id":"a","prompt":"inspect"},{"id":"b","deps":["a"],"prompt":"fix"}]}),WorkflowSize::Medium).unwrap();
        assert_eq!(g.ready_ids(), vec!["a"]);
        assert!(
            parse_dag(
                &json!({"tasks":[{"id":"a","prompt":"x","deps":["missing"]}]}),
                WorkflowSize::Medium
            )
            .is_err()
        );
        let g=parse_dag(&json!({"name":"legacy","phases":[{"title":"a","tasks":[{"prompt":"x"}]},{"title":"b","tasks":[{"prompt":"y"}]}]}),WorkflowSize::Medium).unwrap();
        assert_eq!(g.nodes()[1].deps, vec!["phase-1-task-1"]);
    }
    #[test]
    fn dependency_alias_is_compatible_but_conflicts_are_rejected() {
        let args = json!({"tasks":[{"id":"a","prompt":"one"},{"id":"b","prompt":"two","depends_on":["a"]}]});
        let graph = parse_dag(&args, WorkflowSize::Medium).unwrap();
        assert_eq!(graph.nodes()[1].deps, vec!["a"]);
        let mut conflict = args;
        conflict["tasks"][1]["deps"] = json!([]);
        assert!(
            parse_dag(&conflict, WorkflowSize::Medium)
                .unwrap_err()
                .contains("disagree")
        );
    }

    #[tokio::test]
    async fn legacy_phase_dag_fields_are_rejected_before_dispatch() {
        let provider = Arc::new(PlainProvider {
            calls: std::sync::atomic::AtomicUsize::new(0),
            dispatches: Default::default(),
        });
        let dir = std::env::temp_dir().join(format!(
            "modu-phase-fields-{}-{}",
            std::process::id(),
            next_worktree_seq()
        ));
        std::fs::create_dir(&dir).unwrap();
        let mut agent = fixture(provider.clone(), dir.clone());
        agent.enable_log(
            crate::persist::SessionLog::open(
                &dir,
                crate::persist::SessionHeader::new(
                    "mixed-phase-test",
                    dir.display().to_string(),
                    "test",
                    "anthropic",
                ),
            )
            .unwrap(),
        );
        let checkpoint = checkpoint_path(&agent).unwrap();
        let previous = b"preserve previous workflow journal";
        std::fs::write(&checkpoint, previous).unwrap();
        for field in ["id", "deps", "depends_on", "owned_paths", "context"] {
            for value in [Value::Null, json!([]), json!("state-ledger")] {
                let mut arguments = json!({"name":"mixed","phases":[
                    {"title":"preflight","tasks":[{"prompt":"valid earlier task"}]},
                    {"title":"calculate","tasks":[{"prompt":"must not launch"}]}
                ]});
                arguments["phases"][1]["tasks"][0][field] = value;
                let call = ToolCall {
                    id: "mixed".into(),
                    name: "RunWorkflow".into(),
                    arguments: arguments.to_string().into(),
                };
                let outcome = agent.run_dag_workflow(&call, &mut String::new()).await;
                assert!(outcome.is_error, "silently accepted {field}");
                assert!(
                    outcome.content.contains("phase 2 task 1"),
                    "{}",
                    outcome.content
                );
                assert!(outcome.content.contains(field), "{}", outcome.content);
                assert!(
                    outcome.content.contains("top-level `tasks`"),
                    "{}",
                    outcome.content
                );
                assert!(agent.background.running_ids().is_empty());
                assert!(agent.background.all_ids().is_empty());
                assert_eq!(agent.swarm.lock().unwrap().active_count(), 0);
                assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
                assert_eq!(std::fs::read(&checkpoint).unwrap(), previous);
            }
        }
        drop(agent);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn supported_legacy_phase_options_keep_barriers_and_capabilities() {
        let args = json!({"name":"legacy","phases":[
            {"title":"prepare","tasks":[{"prompt":"prepare","read_only":true,"estimated_ms":42,"result_format":"text"}]},
            {"title":"use","tasks":[{"prompt":"consume","inherit_context":true,"isolation":"worktree","result_format":"task_result"}]}
        ]});
        let graph = parse_dag(&args, WorkflowSize::Medium).unwrap();
        let first = graph.node("phase-1-task-1").unwrap();
        assert!(first.read_only);
        assert_eq!(first.estimated_ms, Some(42));
        let next = graph.node("phase-2-task-1").unwrap();
        assert_eq!(next.deps, vec!["phase-1-task-1"]);
        assert_eq!(next.context, ContextMode::Fork);
        assert_eq!(next.isolation, TaskIsolation::Worktree);
        assert_eq!(
            task_options(&args, &next.id).unwrap()["result_format"],
            "task_result"
        );
        let dag = json!({"tasks":[
            {"id":"state-ledger","prompt":"prepare","owned_paths":["ledger"],"context":"fresh"},
            {"id":"group-a","prompt":"consume a","depends_on":["state-ledger"],"owned_paths":["group-a"],"context":"fresh"},
            {"id":"group-b","prompt":"consume b","depends_on":["state-ledger"],"owned_paths":["group-b"],"context":"fresh"},
            {"id":"group-c","prompt":"consume c","depends_on":["state-ledger"],"owned_paths":["group-c"],"context":"fresh"}
        ]});
        let mut graph = parse_dag(&dag, WorkflowSize::Medium).unwrap();
        assert_eq!(graph.ready_ids(), vec!["state-ledger"]);
        let ledger = graph.claim(AgentId(1), 0, 100).unwrap().unwrap();
        assert_eq!(ledger.task_id, "state-ledger");
        assert!(graph.claim(AgentId(2), 0, 100).unwrap().is_none());
        graph.complete(&ledger, 1).unwrap();
        let mut launched = HashSet::new();
        for worker in 2..=4 {
            let claim = graph.claim(AgentId(worker), 1, 100).unwrap().unwrap();
            let node = graph.node(&claim.task_id).unwrap();
            assert_eq!(node.deps, vec!["state-ledger"]);
            assert_eq!(node.owned_paths, vec![node.id.clone()]);
            launched.insert(claim.task_id);
        }
        assert_eq!(
            launched,
            HashSet::from(["group-a".into(), "group-b".into(), "group-c".into()])
        );
    }

    #[test]
    fn handoff_includes_only_dependencies_and_prompt_is_last() {
        let mut completed = BTreeMap::new();
        completed.insert(
            "needed".into(),
            CompletedJob {
                summary: "relevant".into(),
                artifacts: vec![],
                ..CompletedJob::default()
            },
        );
        completed.insert(
            "unrelated".into(),
            CompletedJob {
                summary: "should not broadcast".into(),
                artifacts: vec![],
                ..CompletedJob::default()
            },
        );
        let mut node = TaskNode::new("job", "implement");
        node.deps = vec!["needed".into()];
        let (prompt, _) = handoff(&node, &completed);
        assert!(prompt.contains("relevant"));
        assert!(!prompt.contains("should not broadcast"));
        assert!(prompt.contains("host attaches patch artifact IDs after the child settles"));
        assert!(prompt.ends_with("implement"));
    }
    #[test]
    fn long_dependency_handoff_keeps_tail_evidence_and_exact_result_location() {
        let completed = BTreeMap::from([(
            "build".into(),
            CompletedJob {
                summary: format!("conclusion {} FINAL_EVIDENCE", "filler".repeat(3000)),
                result_id: "result:3:2".into(),
                workspace: Some(PathBuf::from("/tmp/isolated-workspace")),
                ..CompletedJob::default()
            },
        )]);
        let mut node = TaskNode::new("review", "inspect evidence");
        node.deps = vec!["build".into()];
        let (prompt, _) = handoff(&node, &completed);
        assert!(prompt.contains("conclusion"));
        assert!(prompt.contains("FINAL_EVIDENCE"));
        assert!(prompt.contains("result:3:2"));
        assert!(prompt.contains("/tmp/isolated-workspace"));
        let mut resumed = completed;
        resumed.get_mut("build").unwrap().result_id.clear();
        let (prompt, _) = handoff(&node, &resumed);
        assert!(prompt.contains("full result unavailable after restore"));
        assert!(!prompt.contains("result:3:2"));
    }
    #[test]
    fn checkpoint_requires_complete_input_and_workspace_identity() {
        let dir =
            std::env::temp_dir().join(format!("modu-dag-cp-{}", crate::persist::new_session_id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("progress.json");
        let cp = DagCheckpoint {
            version: 2,
            contract: "input".into(),
            workspace: Some("code".into()),
            completed: Default::default(),
        };
        save_checkpoint(&path, &cp).unwrap();
        assert!(load_checkpoint(&path, "input", "code").is_some());
        assert!(load_checkpoint(&path, "changed prompt", "code").is_none());
        assert!(load_checkpoint(&path, "input", "changed code").is_none());
        save_journal(&path, "input", &Default::default()).unwrap();
        assert!(
            load_checkpoint(&path, "input", "code").is_none(),
            "journal is not verified evidence"
        );
        let old = DagCheckpoint { version: 1, ..cp };
        save_checkpoint(&path, &old).unwrap();
        assert!(
            load_checkpoint(&path, "input", "code").is_none(),
            "v1 scan may have overlapped live writers"
        );
        std::fs::write(
            &path,
            r#"{"version":2,"contract":"input","workspace":"code","completed":{"#,
        )
        .unwrap();
        assert!(
            load_checkpoint(&path, "input", "code").is_none(),
            "partial checkpoint must be rejected"
        );
        std::fs::write(&path, r#"{"name":"same","done":["a"],"reports":[["old"]]}"#).unwrap();
        assert!(load_checkpoint(&path, "input", "code").is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stable_fingerprint_rejects_external_edits_and_propagates_unsupported_inputs() {
        let dir = std::env::temp_dir().join(format!(
            "modu-dag-stable-{}",
            crate::persist::new_session_id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("source.rs");
        std::fs::write(&source, "before").unwrap();
        let permissions = modu_core::Permissions::new(&dir);
        let mut calls = 0;
        let changed = stable_fingerprint_with(|| {
            calls += 1;
            let result = workspace_hash(&dir, &[], &permissions);
            if calls == 1 {
                std::fs::write(&source, "after ").unwrap();
            }
            result
        });
        assert!(
            changed.is_err(),
            "an external same-size edit between scans cannot be verified"
        );
        assert_eq!(calls, 2);
        let stable = stable_fingerprint_with(|| workspace_hash(&dir, &[], &permissions));
        assert!(stable.is_ok());
        let generated = std::fs::File::create(dir.join("generated.bin")).unwrap();
        generated.set_len(128 * 1024 * 1024 + 1).unwrap();
        let mut calls = 0;
        assert!(
            stable_fingerprint_with(|| {
                calls += 1;
                workspace_hash(&dir, &[], &permissions)
            })
            .is_err()
        );
        assert_eq!(
            calls, 1,
            "an unsupported large tree must not be scanned repeatedly"
        );
        std::fs::remove_file(dir.join("generated.bin")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&source, dir.join("alias.rs")).unwrap();
            assert!(stable_fingerprint_with(|| workspace_hash(&dir, &[], &permissions)).is_err());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn dependency_trace_distinguishes_blocked_from_canceled_without_task_text() {
        let path = std::env::temp_dir().join(format!(
            "modu-dag-outcomes-{}.jsonl",
            crate::persist::new_session_id()
        ));
        let trace = crate::telemetry::Trace::open(&path).unwrap();
        let mut dependent = TaskNode::new("private-dependent", "private-prompt");
        dependent.deps = vec!["private-input".into()];
        let mut graph = TaskGraph::new(vec![
            TaskNode::new("private-input", "private-prompt"),
            dependent,
        ])
        .unwrap();
        let mut spans = HashMap::from([(
            "private-dependent".to_owned(),
            trace.dependency_wait(0, None),
        )]);
        let claim = graph.claim(AgentId(1), 0, 100).unwrap().unwrap();
        graph.fail(&claim, 1, "failed input").unwrap();
        finish_dependency_waits(&graph, &mut spans);
        assert!(spans.is_empty());
        drop(trace.dependency_wait(0, None));
        let data = std::fs::read_to_string(&path).unwrap();
        let rows: Vec<Value> = data
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[0]["outcome"], "error");
        assert_eq!(rows[1]["outcome"], "canceled");
        assert!(!data.contains("private-"));
        drop(trace);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn fanout_preview_respects_capacity_and_existing_file_claims() {
        let mut a = TaskNode::new("a", "a");
        a.owned_paths = vec!["a".into()];
        let mut b = TaskNode::new("b", "b");
        b.owned_paths = vec!["b".into()];
        let mut c = TaskNode::new("c", "c");
        c.owned_paths = vec!["a/nested".into()];
        let mut graph = TaskGraph::new(vec![a, b, c]).unwrap();
        assert_eq!(planned_fanout(&graph, 3, u64::MAX), 2);
        assert_eq!(planned_fanout(&graph, 1, u64::MAX), 1);
        assert_eq!(planned_fanout(&graph, 0, u64::MAX), 0);
        assert_eq!(
            graph.ready_ids().len(),
            3,
            "preview must not mutate the graph"
        );
        graph.claim(AgentId(1), 0, 10).unwrap().unwrap();
        assert_eq!(planned_fanout(&graph, 3, u64::MAX), 1);
    }

    #[test]
    fn read_only_tasks_do_not_count_toward_a_writing_parents_prewarm() {
        let graph = parse_dag(
            &json!({"tasks":[
                {"id":"a","prompt":"inspect a","read_only":true},
                {"id":"b","prompt":"inspect b","read_only":true},
                {"id":"c","prompt":"change c","isolation":"worktree"}
            ]}),
            WorkflowSize::default(),
        )
        .unwrap();
        assert_eq!(planned_shared_fanout(&graph, 3, u64::MAX, false), 1);
        assert_eq!(planned_shared_fanout(&graph, 3, u64::MAX, true), 3);
    }
}
