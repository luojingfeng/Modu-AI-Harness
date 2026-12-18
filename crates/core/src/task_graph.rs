//! Deterministic task DAG. The host serializes access (for example with a Mutex),
//! supplies a monotonic clock, and stops expired workers before reassigning work.
//! Jobs and worker identities are separate: three workers can finish many jobs.
use crate::{AgentId, ContextMode};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskIsolation {
    #[default]
    Shared,
    Worktree,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskNode {
    pub id: String,
    pub deps: Vec<String>,
    pub prompt: String,
    pub context: ContextMode,
    pub isolation: TaskIsolation,
    pub owned_paths: Vec<String>,
    /// Host-enforced read-only capability, not a prompt promise.
    pub read_only: bool,
    /// Optional duration estimate; scheduling uses it only for a fully estimated DAG.
    pub estimated_ms: Option<u64>,
}
impl TaskNode {
    pub fn new(id: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            deps: vec![],
            prompt: prompt.into(),
            context: ContextMode::Fresh,
            isolation: TaskIsolation::Shared,
            owned_paths: vec![],
            read_only: false,
            estimated_ms: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskClaim {
    pub task_id: String,
    pub worker: AgentId,
    pub lease: u64,
    pub expires_at_ms: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    Pending,
    Running(TaskClaim),
    Completed,
    Failed(String),
    Blocked(String),
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskGraphError {
    Empty,
    TooManyTasks,
    InvalidNode(String),
    DuplicateId(String),
    DuplicateDependency(String),
    MissingDependency { task: String, dependency: String },
    Cycle,
    WorkerBusy(AgentId),
    InvalidLease,
    StaleClaim,
    NotFound(String),
}
impl std::fmt::Display for TaskGraphError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Task graph: {self:?}")
    }
}
impl std::error::Error for TaskGraphError {}

/// Portable handoff contract; artifacts and verification describe evidence, not authority.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskHandoff {
    pub goal: String,
    pub constraints: Vec<String>,
    pub files: Vec<String>,
    pub verification: Vec<String>,
    pub artifacts: Vec<String>,
    pub dependency_ids: Vec<String>,
}
impl TaskHandoff {
    pub fn render(&self) -> String {
        let mut text = format!("Goal: {}\n", self.goal);
        for (label, items) in [
            ("Constraints", &self.constraints),
            ("Files", &self.files),
            ("Verification", &self.verification),
            ("Artifacts", &self.artifacts),
            ("Dependencies", &self.dependency_ids),
        ] {
            if !items.is_empty() {
                text.push_str(&format!("{label}:\n"));
                for item in items {
                    text.push_str(&format!("- {item}\n"));
                }
            }
        }
        text
    }
}
#[derive(Debug, Clone)]
pub struct TaskGraph {
    nodes: Vec<TaskNode>,
    states: Vec<TaskState>,
    index: HashMap<String, usize>,
    next_lease: u64,
    critical_path_ms: Option<Vec<u64>>,
}
impl TaskGraph {
    pub fn new(nodes: Vec<TaskNode>) -> Result<Self, TaskGraphError> {
        if nodes.is_empty() {
            return Err(TaskGraphError::Empty);
        }
        if nodes.len() > crate::workflow::MAX_TOTAL_AGENTS {
            return Err(TaskGraphError::TooManyTasks);
        }
        let mut index = HashMap::new();
        for (i, node) in nodes.iter().enumerate() {
            if node.id.trim().is_empty()
                || node.prompt.trim().is_empty()
                || node.estimated_ms == Some(0)
                || node
                    .owned_paths
                    .iter()
                    .any(|p| normalized_path(p).is_none())
            {
                return Err(TaskGraphError::InvalidNode(node.id.clone()));
            }
            if index.insert(node.id.clone(), i).is_some() {
                return Err(TaskGraphError::DuplicateId(node.id.clone()));
            }
        }
        for node in &nodes {
            let mut seen = HashSet::new();
            for dep in &node.deps {
                if !seen.insert(dep) {
                    return Err(TaskGraphError::DuplicateDependency(node.id.clone()));
                }
                if !index.contains_key(dep) {
                    return Err(TaskGraphError::MissingDependency {
                        task: node.id.clone(),
                        dependency: dep.clone(),
                    });
                }
            }
        }
        let mut visited = HashSet::new();
        loop {
            let before = visited.len();
            for node in &nodes {
                if node.deps.iter().all(|d| visited.contains(d)) {
                    visited.insert(node.id.clone());
                }
            }
            if visited.len() == nodes.len() {
                break;
            }
            if before == visited.len() {
                return Err(TaskGraphError::Cycle);
            }
        }
        let critical_path_ms = critical_path_estimates(&nodes, &index);
        let states = vec![TaskState::Pending; nodes.len()];
        Ok(Self {
            nodes,
            states,
            index,
            next_lease: 1,
            critical_path_ms,
        })
    }
    /// Restore only a dependency-closed set verified by the host's checkpoint
    /// fingerprint. Validation is atomic: no partial completion on bad input.
    pub fn restore_completed(&mut self, ids: &[String]) -> Result<(), TaskGraphError> {
        let set: HashSet<_> = ids.iter().collect();
        if set.len() != ids.len() {
            return Err(TaskGraphError::DuplicateId("checkpoint".into()));
        }
        for id in ids {
            let node = self
                .node(id)
                .ok_or_else(|| TaskGraphError::NotFound(id.clone()))?;
            if !node.deps.iter().all(|d| set.contains(d)) {
                return Err(TaskGraphError::InvalidNode(id.clone()));
            }
            if !matches!(
                self.state(id),
                Some(TaskState::Pending | TaskState::Completed)
            ) {
                return Err(TaskGraphError::InvalidNode(id.clone()));
            }
        }
        for id in ids {
            self.states[self.index[id]] = TaskState::Completed;
        }
        Ok(())
    }

    pub fn nodes(&self) -> &[TaskNode] {
        &self.nodes
    }
    pub fn node(&self, id: &str) -> Option<&TaskNode> {
        self.index.get(id).map(|&i| &self.nodes[i])
    }
    pub fn state(&self, id: &str) -> Option<&TaskState> {
        self.index.get(id).map(|&i| &self.states[i])
    }
    pub fn is_finished(&self) -> bool {
        self.states.iter().all(|s| {
            matches!(
                s,
                TaskState::Completed | TaskState::Failed(_) | TaskState::Blocked(_)
            )
        })
    }
    pub fn is_success(&self) -> bool {
        self.states
            .iter()
            .all(|s| matches!(s, TaskState::Completed))
    }
    pub fn ready_ids(&self) -> Vec<&str> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(i, n)| {
                matches!(self.states[*i], TaskState::Pending)
                    && n.deps
                        .iter()
                        .all(|d| matches!(self.states[self.index[d]], TaskState::Completed))
            })
            .map(|(_, n)| n.id.as_str())
            .collect()
    }
    /// Atomic under the host's exclusive graph lock. Does not implicitly expire leases:
    /// the host must first stop expired workers so filesystem writes cannot overlap.
    pub fn claim(
        &mut self,
        worker: AgentId,
        now_ms: u64,
        lease_ms: u64,
    ) -> Result<Option<TaskClaim>, TaskGraphError> {
        let expires_at_ms = now_ms
            .checked_add(lease_ms)
            .filter(|_| lease_ms > 0)
            .ok_or(TaskGraphError::InvalidLease)?;
        if self
            .states
            .iter()
            .any(|s| matches!(s,TaskState::Running(c) if c.worker==worker))
        {
            return Err(TaskGraphError::WorkerBusy(worker));
        }
        let mut ready = self.ready_ids();
        if let Some(costs) = &self.critical_path_ms {
            // Stable ordering preserves the original policy for equal estimates.
            ready.sort_by_key(|id| std::cmp::Reverse(costs[self.index[*id]]));
        }
        let chosen = ready
            .into_iter()
            .find(|id| {
                let n = &self.nodes[self.index[*id]];
                !self.nodes.iter().zip(&self.states).any(|(other, s)| {
                    matches!(s, TaskState::Running(_)) && paths_conflict(n, other)
                })
            })
            .map(str::to_owned);
        let Some(task_id) = chosen else {
            return Ok(None);
        };
        let lease = self.next_lease;
        self.next_lease = self
            .next_lease
            .checked_add(1)
            .ok_or(TaskGraphError::InvalidLease)?;
        let claim = TaskClaim {
            task_id,
            worker,
            lease,
            expires_at_ms,
        };
        self.states[self.index[&claim.task_id]] = TaskState::Running(claim.clone());
        Ok(Some(claim))
    }
    fn checked_claim(&self, claim: &TaskClaim, now_ms: u64) -> Result<usize, TaskGraphError> {
        let &i = self
            .index
            .get(&claim.task_id)
            .ok_or_else(|| TaskGraphError::NotFound(claim.task_id.clone()))?;
        if !matches!(&self.states[i],TaskState::Running(c) if c==claim && now_ms<c.expires_at_ms) {
            return Err(TaskGraphError::StaleClaim);
        }
        Ok(i)
    }
    /// Extend a live worker's lease after a host heartbeat. The old claim becomes stale.
    pub fn renew(
        &mut self,
        claim: &TaskClaim,
        now_ms: u64,
        lease_ms: u64,
    ) -> Result<TaskClaim, TaskGraphError> {
        let i = self.checked_claim(claim, now_ms)?;
        let expires_at_ms = now_ms
            .checked_add(lease_ms)
            .filter(|_| lease_ms > 0)
            .ok_or(TaskGraphError::InvalidLease)?;
        let mut renewed = claim.clone();
        renewed.expires_at_ms = expires_at_ms.max(claim.expires_at_ms);
        self.states[i] = TaskState::Running(renewed.clone());
        Ok(renewed)
    }

    pub fn complete(&mut self, claim: &TaskClaim, now_ms: u64) -> Result<(), TaskGraphError> {
        let i = self.checked_claim(claim, now_ms)?;
        self.states[i] = TaskState::Completed;
        Ok(())
    }
    pub fn fail(
        &mut self,
        claim: &TaskClaim,
        now_ms: u64,
        reason: impl Into<String>,
    ) -> Result<(), TaskGraphError> {
        let i = self.checked_claim(claim, now_ms)?;
        self.states[i] = TaskState::Failed(reason.into().chars().take(2048).collect());
        loop {
            let mut changed = false;
            for i in 0..self.nodes.len() {
                if matches!(self.states[i], TaskState::Pending)
                    && let Some(dep) = self.nodes[i].deps.iter().find(|d| {
                        matches!(
                            self.states[self.index[*d]],
                            TaskState::Failed(_) | TaskState::Blocked(_)
                        )
                    })
                {
                    self.states[i] = TaskState::Blocked(dep.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        Ok(())
    }
    pub fn expired_claims(&self, now_ms: u64) -> Vec<TaskClaim> {
        self.states
            .iter()
            .filter_map(|s| match s {
                TaskState::Running(c) if now_ms >= c.expires_at_ms => Some(c.clone()),
                _ => None,
            })
            .collect()
    }
    /// Call only after the host has canceled and joined the expired workers.
    pub fn expire_leases(&mut self, now_ms: u64) -> Vec<TaskClaim> {
        let expired = self.expired_claims(now_ms);
        for c in &expired {
            self.states[self.index[&c.task_id]] = TaskState::Pending;
        }
        expired
    }
}
/// Longest remaining successor chain. Missing estimates disable reordering;
/// treating unknown work as zero would falsely favor well-instrumented branches.
fn critical_path_estimates(nodes: &[TaskNode], index: &HashMap<String, usize>) -> Option<Vec<u64>> {
    let estimates: Vec<u64> = nodes
        .iter()
        .map(|node| node.estimated_ms)
        .collect::<Option<_>>()?;
    let mut successors = vec![Vec::new(); nodes.len()];
    for (i, node) in nodes.iter().enumerate() {
        for dependency in &node.deps {
            successors[index[dependency]].push(i);
        }
    }
    fn visit(
        i: usize,
        estimates: &[u64],
        successors: &[Vec<usize>],
        memo: &mut [Option<u64>],
    ) -> u64 {
        if let Some(cost) = memo[i] {
            return cost;
        }
        let remaining = successors[i]
            .iter()
            .map(|next| visit(*next, estimates, successors, memo))
            .max()
            .unwrap_or(0);
        let cost = estimates[i].saturating_add(remaining);
        memo[i] = Some(cost);
        cost
    }
    let mut memo = vec![None; nodes.len()];
    Some(
        (0..nodes.len())
            .map(|i| visit(i, &estimates, &successors, &mut memo))
            .collect(),
    )
}
fn normalized_path(path: &str) -> Option<Vec<&str>> {
    if path.trim().is_empty() || path.contains('\\') {
        return None;
    }
    let parts: Vec<_> = path
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.contains(&"..") {
        None
    } else {
        Some(parts)
    }
}
fn paths_conflict(a: &TaskNode, b: &TaskNode) -> bool {
    if a.isolation == TaskIsolation::Worktree || b.isolation == TaskIsolation::Worktree {
        return false;
    }
    if a.read_only || b.read_only {
        // The host removes all write-capable tools for readers. Writers' declared
        // owned_paths do not enforce where a shell can write, so never overlap a
        // shared reader with a shared writer even when declarations are disjoint.
        return !(a.read_only && b.read_only);
    }
    // Unspecified ownership is not proof of read-only work. Reserve the shared
    // workspace until the host can enforce a narrower read-only/tool profile.
    if a.owned_paths.is_empty() || b.owned_paths.is_empty() {
        return true;
    }
    a.owned_paths.iter().any(|a| {
        b.owned_paths.iter().any(|b| {
            let a = normalized_path(a).unwrap();
            let b = normalized_path(b).unwrap();
            a.starts_with(&b) || b.starts_with(&a)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforced_readers_share_workspace_but_never_overlap_a_shared_writer() {
        let mut first = TaskNode::new("reader-a", "inspect");
        first.read_only = true;
        first.owned_paths = vec!["a".into()];
        let mut second = TaskNode::new("reader-b", "inspect");
        second.read_only = true;
        second.owned_paths = vec!["b".into()];
        let mut writer = TaskNode::new("writer", "edit");
        writer.owned_paths = vec!["unrelated-declared-path".into()];
        let mut graph = TaskGraph::new(vec![first, second, writer]).unwrap();
        let a = graph.claim(AgentId(1), 0, 100).unwrap().unwrap();
        let b = graph.claim(AgentId(2), 0, 100).unwrap().unwrap();
        assert_eq!(
            (a.task_id.as_str(), b.task_id.as_str()),
            ("reader-a", "reader-b")
        );
        assert!(graph.claim(AgentId(3), 0, 100).unwrap().is_none());
        graph.complete(&a, 1).unwrap();
        assert!(graph.claim(AgentId(3), 1, 100).unwrap().is_none());
        graph.complete(&b, 2).unwrap();
        assert_eq!(
            graph.claim(AgentId(3), 2, 100).unwrap().unwrap().task_id,
            "writer"
        );
    }

    fn mixed_duration_nodes(estimated: bool) -> Vec<TaskNode> {
        let mut nodes: Vec<_> = [
            ("short-a", 8),
            ("short-b", 8),
            ("chain-a", 7),
            ("chain-b", 7),
            ("chain-c", 7),
        ]
        .into_iter()
        .map(|(id, duration)| {
            let mut node = TaskNode::new(id, "work");
            node.read_only = true;
            node.estimated_ms = estimated.then_some(duration);
            node
        })
        .collect();
        nodes[3].deps = vec!["chain-a".into()];
        nodes[4].deps = vec!["chain-b".into()];
        nodes
    }

    fn simulated_makespan(nodes: Vec<TaskNode>) -> u64 {
        let durations = HashMap::from([
            ("short-a", 8),
            ("short-b", 8),
            ("chain-a", 7),
            ("chain-b", 7),
            ("chain-c", 7),
        ]);
        let mut graph = TaskGraph::new(nodes).unwrap();
        let mut now = 0;
        let mut running = Vec::<(TaskClaim, u64)>::new();
        while !graph.is_success() {
            for worker in [AgentId(1), AgentId(2)] {
                if running.iter().any(|(claim, _)| claim.worker == worker) {
                    continue;
                }
                if let Some(claim) = graph.claim(worker, now, 1000).unwrap() {
                    let end = now + durations[claim.task_id.as_str()];
                    running.push((claim, end));
                }
            }
            now = running.iter().map(|(_, end)| *end).min().unwrap();
            running.retain(|(claim, end)| {
                if *end == now {
                    graph.complete(claim, now).unwrap();
                    false
                } else {
                    true
                }
            });
        }
        now
    }

    #[test]
    fn complete_duration_estimates_reduce_critical_chain_makespan() {
        assert_eq!(simulated_makespan(mixed_duration_nodes(false)), 29);
        assert_eq!(simulated_makespan(mixed_duration_nodes(true)), 21);
        let mut partial = mixed_duration_nodes(true);
        partial[4].estimated_ms = None;
        assert_eq!(
            simulated_makespan(partial),
            29,
            "partial estimates must not invent priorities"
        );
    }

    #[test]
    fn estimate_ties_are_stable_zero_is_invalid_and_overflow_is_bounded() {
        let mut nodes = mixed_duration_nodes(true);
        nodes.iter_mut().for_each(|node| {
            node.deps.clear();
            node.estimated_ms = Some(1);
        });
        let mut graph = TaskGraph::new(nodes.clone()).unwrap();
        assert_eq!(
            graph.claim(AgentId(1), 0, 100).unwrap().unwrap().task_id,
            "short-a"
        );
        assert_eq!(
            graph.claim(AgentId(2), 0, 100).unwrap().unwrap().task_id,
            "short-b"
        );
        nodes[0].estimated_ms = Some(0);
        assert!(matches!(
            TaskGraph::new(nodes),
            Err(TaskGraphError::InvalidNode(_))
        ));
        let mut huge = mixed_duration_nodes(true);
        huge.iter_mut()
            .for_each(|node| node.estimated_ms = Some(u64::MAX));
        assert!(
            TaskGraph::new(huge)
                .unwrap()
                .claim(AgentId(1), 0, 100)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn checkpoint_restore_requires_dependency_closure_and_is_atomic() {
        let a = TaskNode::new("a", "work");
        let mut b = TaskNode::new("b", "work");
        b.deps = vec!["a".into()];
        let mut g = TaskGraph::new(vec![a, b]).unwrap();
        assert!(g.restore_completed(&["b".into()]).is_err());
        assert_eq!(g.state("a"), Some(&TaskState::Pending));
        assert_eq!(g.state("b"), Some(&TaskState::Pending));
        g.restore_completed(&["a".into()]).unwrap();
        assert_eq!(g.ready_ids(), vec!["b"]);
    }

    #[test]
    fn unspecified_shared_ownership_is_exclusive_but_worktrees_are_independent() {
        let a = TaskNode::new("a", "general write task");
        let mut b = TaskNode::new("b", "bounded write");
        b.owned_paths = vec!["src".into()];
        let mut c = TaskNode::new("c", "isolated write");
        c.isolation = TaskIsolation::Worktree;
        let mut g = TaskGraph::new(vec![a, b, c]).unwrap();
        let a = g.claim(AgentId(1), 0, 10).unwrap().unwrap();
        assert_eq!(a.task_id, "a");
        let c = g.claim(AgentId(2), 0, 10).unwrap().unwrap();
        assert_eq!(c.task_id, "c");
        assert!(g.claim(AgentId(3), 0, 10).unwrap().is_none());
        g.complete(&a, 1).unwrap();
        assert_eq!(g.claim(AgentId(3), 1, 10).unwrap().unwrap().task_id, "b");
    }

    #[test]
    fn lease_heartbeat_and_worker_ownership_are_checked() {
        let mut g = TaskGraph::new(vec![TaskNode::new("a", "work")]).unwrap();
        let old = g.claim(AgentId(1), 0, 10).unwrap().unwrap();
        let renewed = g.renew(&old, 9, 10).unwrap();
        assert!(g.expired_claims(10).is_empty());
        assert_eq!(g.complete(&old, 10), Err(TaskGraphError::StaleClaim));
        let mut forged = renewed.clone();
        forged.worker = AgentId(2);
        assert_eq!(g.complete(&forged, 10), Err(TaskGraphError::StaleClaim));
        g.complete(&renewed, 10).unwrap();
    }
    #[test]
    fn mutex_claims_never_assign_a_job_twice() {
        let graph = std::sync::Arc::new(std::sync::Mutex::new(
            TaskGraph::new(
                (0..10)
                    .map(|n| {
                        let mut node = TaskNode::new(n.to_string(), "work");
                        node.owned_paths = vec![format!("owned/{n}")];
                        node
                    })
                    .collect(),
            )
            .unwrap(),
        ));
        let mut workers = Vec::new();
        for id in 1..=3 {
            let graph = graph.clone();
            workers.push(std::thread::spawn(move || {
                let mut completed = Vec::new();
                loop {
                    let claim = graph.lock().unwrap().claim(AgentId(id), 0, 100).unwrap();
                    let Some(claim) = claim else { break };
                    std::thread::yield_now();
                    graph.lock().unwrap().complete(&claim, 1).unwrap();
                    completed.push(claim.task_id);
                }
                completed
            }));
        }
        let ids: Vec<_> = workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect();
        assert_eq!(ids.len(), 10);
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 10);
        assert!(graph.lock().unwrap().is_success());
    }

    #[test]
    fn dependencies_claims_and_reusable_workers() {
        let mut nodes: Vec<_> = (0..10)
            .map(|i| {
                let mut node = TaskNode::new(i.to_string(), "work");
                node.owned_paths = vec![format!("owned/{i}")];
                node
            })
            .collect();
        nodes[9].deps = (0..9).map(|i| i.to_string()).collect();
        let mut g = TaskGraph::new(nodes).unwrap();
        for batch in 0..3 {
            let claims: Vec<_> = (0..3)
                .map(|i| g.claim(AgentId(i), 0, 100).unwrap().unwrap())
                .collect();
            assert_eq!(
                g.claim(AgentId(0), 0, 100),
                Err(TaskGraphError::WorkerBusy(AgentId(0)))
            );
            assert!(!g.ready_ids().contains(&"9"));
            for c in claims {
                g.complete(&c, 1).unwrap();
            }
            assert!(!g.is_finished(), "batch {batch}");
        }
        let c = g.claim(AgentId(0), 2, 100).unwrap().unwrap();
        assert_eq!(c.task_id, "9");
        g.complete(&c, 3).unwrap();
        assert!(g.is_success());
    }
    #[test]
    fn lease_recovery_rejects_old_completion() {
        let mut g = TaskGraph::new(vec![TaskNode::new("a", "work")]).unwrap();
        let old = g.claim(AgentId(1), 10, 5).unwrap().unwrap();
        assert_eq!(g.complete(&old, 15), Err(TaskGraphError::StaleClaim));
        assert_eq!(g.expire_leases(15), vec![old.clone()]);
        let new = g.claim(AgentId(1), 15, 10).unwrap().unwrap();
        assert_eq!(g.complete(&old, 16), Err(TaskGraphError::StaleClaim));
        g.complete(&new, 16).unwrap();
    }
    #[test]
    fn failure_blocks_only_descendants() {
        let a = TaskNode::new("a", "work");
        let mut b = TaskNode::new("b", "work");
        b.deps = vec!["a".into()];
        let mut c = TaskNode::new("c", "work");
        c.deps = vec!["b".into()];
        let mut g = TaskGraph::new(vec![a, b, c, TaskNode::new("d", "work")]).unwrap();
        let claim = g.claim(AgentId(1), 0, 10).unwrap().unwrap();
        g.fail(&claim, 1, "failed").unwrap();
        assert!(matches!(g.state("c"), Some(TaskState::Blocked(_))));
        assert_eq!(g.ready_ids(), vec!["d"]);
    }
    #[test]
    fn invalid_graphs_rejected_before_dispatch() {
        let a = TaskNode::new("a", "work");
        assert!(matches!(
            TaskGraph::new(vec![a.clone(), a.clone()]),
            Err(TaskGraphError::DuplicateId(_))
        ));
        let mut b = TaskNode::new("b", "work");
        b.deps = vec!["missing".into()];
        assert!(matches!(
            TaskGraph::new(vec![a.clone(), b.clone()]),
            Err(TaskGraphError::MissingDependency { .. })
        ));
        b.deps = vec!["a".into(), "a".into()];
        assert!(matches!(
            TaskGraph::new(vec![a.clone(), b.clone()]),
            Err(TaskGraphError::DuplicateDependency(_))
        ));
        b.deps = vec!["a".into()];
        let mut a = a;
        a.deps = vec!["b".into()];
        assert!(matches!(
            TaskGraph::new(vec![a, b]),
            Err(TaskGraphError::Cycle)
        ));
    }
    #[test]
    fn shared_path_ownership_serializes_parent_and_child_paths() {
        let mut a = TaskNode::new("a", "work");
        a.owned_paths = vec!["src".into()];
        let mut b = TaskNode::new("b", "work");
        b.owned_paths = vec!["./src/main.rs".into()];
        let mut g = TaskGraph::new(vec![a, b]).unwrap();
        let c = g.claim(AgentId(1), 0, 10).unwrap().unwrap();
        assert!(g.claim(AgentId(2), 0, 10).unwrap().is_none());
        g.complete(&c, 1).unwrap();
        assert!(g.claim(AgentId(2), 1, 10).unwrap().is_some());
    }
}
