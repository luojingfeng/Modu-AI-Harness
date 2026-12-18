//! Subagent swarm: spawn, quota, lifecycle.
//!
//! Two quota modes ([`QuotaMode`]):
//! - `Concurrent` (interactive sessions, the default for `Agent`): a parent may
//!   have at most N sub-agents **running at once**; finished ones free their slot.
//! - `Lifetime` (the production `modu-server job` protocol): a parent may spawn
//!   at most N sub-agents in total; finishing does not refund the slot.
//!
//! Optional host concurrency limit and the global lifetime budget stay as
//! independent constraints in both modes.

use std::collections::HashMap;

/// Sub-agent id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AgentId(pub u64);

/// Max characters in a task label.
///
/// Member metadata stays in memory (one per live agent), so labels must be
/// truncated. 48 characters; counted in **chars**, not bytes, so Chinese
/// is not split mid-character.
pub const MAX_TASK_LABEL_CHARS: usize = 48;

/// How a sub-agent gets context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMode {
    /// Task description only. Saves tokens; good for exploratory work.
    Fresh,
    /// Inherit the parent's **compacted prefix** (shared `Arc`, clone is O(1))
    /// and reuse the parent's cache key.
    ///
    /// It does **not** include the parent's recent turns — those still sit in
    /// `recent` after compaction. Tasks like "review what I just changed"
    /// need [`Self::ForkLast`], or the child gets an old summary and misses the scene.
    Fork,
    /// [`Self::Fork`] plus the parent's last `n` turns.
    ///
    /// The middle of the three: `Fresh` often has too little context and does
    /// something dumb; `Fork` still misses the scene; last-N is enough without
    /// hauling the whole unrelated history.
    ForkLast(usize),
}

/// Member run state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberState {
    Running,
    /// Finished normally.
    Completed,
    /// Failed or interrupted.
    Failed,
}

impl MemberState {
    /// Whether this still occupies a concurrency slot.
    pub fn is_active(self) -> bool {
        matches!(self, MemberState::Running)
    }
}

/// One member record. Kept tiny on purpose — it grows linearly with live agents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberRecord {
    pub id: AgentId,
    pub parent: Option<AgentId>,
    /// Root is 0; increments per layer.
    pub depth: u32,
    pub state: MemberState,
    /// Truncated task label, for display and logs.
    pub label: String,
    /// Harness-internal helper (e.g. the goal reviewer): never counted against
    /// any quota, never counted as a sibling.
    pub unmetered: bool,
}

/// How the per-parent identity quota is counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuotaMode {
    /// N spawns per parent over the swarm's life; finished children still count.
    #[default]
    Lifetime,
    /// N children per parent running at the same time.
    Concurrent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwarmError {
    /// Host-required evidence could not be initialized; no child may start.
    EvidenceUnavailable,
    /// Parent lifetime dispatch budget exhausted.
    ConcurrencyLimit {
        limit: usize,
    },
    /// Nested too deep.
    ParentConcurrencyLimit {
        limit: usize,
    },
    DepthLimit {
        limit: u32,
    },
    /// Session-total spawned agents already at the cap.
    ///
    /// A different dimension from [`Self::ConcurrencyLimit`]: that one is
    /// "how many at once"; this is "how many in total". The former cannot
    /// stop serial unbounded spawn.
    TotalLimit {
        limit: usize,
    },
    NotFound(AgentId),
    NotOwned(AgentId),
    AlreadyRunning(AgentId),
    ParentInactive(AgentId),
}

impl std::fmt::Display for SwarmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SwarmError::EvidenceUnavailable => write!(
                f,
                "Required job audit evidence is unavailable; child not started"
            ),
            SwarmError::ConcurrencyLimit { limit } => {
                write!(
                    f,
                    "This parent has already spawned its limit of {limit} sub-agents"
                )
            }
            SwarmError::ParentConcurrencyLimit { limit } => write!(
                f,
                "This parent already has {limit} sub-agents running. Wait for one to \
                 finish (TaskControl wait_any), reuse a completed one with \
                 reuse_agent_id, or do this part yourself."
            ),
            SwarmError::DepthLimit { limit } => {
                write!(f, "Nesting depth already at the limit of {limit}")
            }
            SwarmError::TotalLimit { limit } => write!(
                f,
                "This session has spawned {limit} sub-agents, the cumulative cap. \
                 This is a **lifetime count**, not concurrency — spawning more only burns quota. \
                 Fold remaining work into the current session, or start a new session."
            ),
            SwarmError::NotOwned(id) => write!(f, "Sub-agent {} belongs to another parent", id.0),
            SwarmError::AlreadyRunning(id) => write!(f, "Sub-agent {} is already running", id.0),
            SwarmError::ParentInactive(id) => write!(f, "Parent {} is not running", id.0),
            SwarmError::NotFound(id) => write!(f, "Sub-agent {} does not exist", id.0),
        }
    }
}

impl std::error::Error for SwarmError {}

/// Swarm quotas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwarmLimits {
    /// 每个父代理累计可派发的子代理数量；字段名保留以兼容现有调用方。
    pub max_concurrent: usize,
    /// Max nesting depth. Depth 0 is the main session; 1 is a child it spawned directly.
    pub max_depth: u32,
    /// Whether a sub-agent may spawn further sub-agents.
    ///
    /// Turn it off and the topology flattens to one layer — the strongest recursion guard.
    pub allow_nested: bool,
    /// 兼容宿主显式配置的全局累计预算；TUI 不再暴露此项。
    pub max_total: usize,
}

impl Default for SwarmLimits {
    fn default() -> Self {
        // 默认两层，每个父代理三个；不额外设置全局总数档位。
        Self {
            max_concurrent: 3,
            max_depth: 2,
            allow_nested: true,
            max_total: u32::MAX as usize,
        }
    }
}

/// Sub-agent swarm.
#[derive(Debug)]
pub struct Swarm {
    members: HashMap<AgentId, MemberRecord>,
    limits: SwarmLimits,
    next_id: u64,
    max_per_parent: Option<usize>,
    root_limit: Option<usize>,
    /// Lifetime spawn count. **Only increases**, deliberately separate from `members.len()`.
    ///
    /// Using `members.len()` as the lifetime count is wrong: `forget_finished`
    /// deletes terminal records, so "reclaim memory" would refund already-spent
    /// quota — a spawn-and-reclaim loop could then run forever.
    spawned_total: usize,
    spawned_by_parent: HashMap<Option<AgentId>, usize>,
    quota: QuotaMode,
}

impl Swarm {
    pub fn new(limits: SwarmLimits) -> Self {
        Self {
            members: HashMap::new(),
            limits,
            next_id: 1,
            max_per_parent: None,
            root_limit: None,
            spawned_total: 0,
            spawned_by_parent: HashMap::new(),
            quota: QuotaMode::Lifetime,
        }
    }

    pub fn quota_mode(&self) -> QuotaMode {
        self.quota
    }

    pub fn set_quota_mode(&mut self, mode: QuotaMode) {
        self.quota = mode;
    }

    /// Metered children of `parent` that are running now.
    fn active_children(&self, parent: Option<AgentId>) -> usize {
        self.members
            .values()
            .filter(|m| m.parent == parent && m.state.is_active() && !m.unmetered)
            .count()
    }

    /// 仅限制同一父代理的同时存活子节点；整棵树共享此策略。
    pub fn set_parent_limit(&mut self, limit: usize) {
        self.max_per_parent = Some(limit);
    }

    /// Independent first-layer identity quota. Default inherits the historical
    /// per-parent setting (3); explicit root overrides are bounded to 1..=32.
    pub fn set_root_limit(&mut self, limit: usize) -> usize {
        let limit = limit.clamp(1, 32);
        self.root_limit = Some(limit);
        limit
    }

    pub fn root_limit(&self) -> usize {
        self.root_limit.unwrap_or(self.limits.max_concurrent)
    }

    fn identity_limit(&self, parent: Option<AgentId>) -> usize {
        if parent.is_none() {
            self.root_limit()
        } else {
            self.limits.max_concurrent
        }
    }

    /// Resume an existing terminal identity; no lifetime quota is refunded or spent.
    pub fn resume(
        &mut self,
        parent: Option<AgentId>,
        id: AgentId,
        task: &str,
    ) -> Result<(), SwarmError> {
        let member = self.members.get(&id).ok_or(SwarmError::NotFound(id))?;
        if member.parent != parent {
            return Err(SwarmError::NotOwned(id));
        }
        if member.state.is_active() {
            return Err(SwarmError::AlreadyRunning(id));
        }
        if let Some(pid) = parent {
            let p = self.members.get(&pid).ok_or(SwarmError::NotFound(pid))?;
            if !p.state.is_active() {
                return Err(SwarmError::ParentInactive(pid));
            }
            if !self.limits.allow_nested {
                return Err(SwarmError::DepthLimit { limit: 1 });
            }
        }
        if member.depth > self.limits.max_depth {
            return Err(SwarmError::DepthLimit {
                limit: self.limits.max_depth,
            });
        }
        if let Some(limit) = self.max_per_parent
            && self.active_children(parent) >= limit
        {
            return Err(SwarmError::ParentConcurrencyLimit { limit });
        }
        if self.quota == QuotaMode::Concurrent
            && self.active_children(parent) >= self.identity_limit(parent)
        {
            return Err(SwarmError::ParentConcurrencyLimit {
                limit: self.identity_limit(parent),
            });
        }
        let member = self.members.get_mut(&id).unwrap();
        member.state = MemberState::Running;
        member.label = truncate_label(task);
        Ok(())
    }

    /// 清空上一会话的树，但保留共享句柄和用户设置。
    pub fn reset(&mut self) {
        self.members.clear();
        self.spawned_by_parent.clear();
        self.spawned_total = 0;
        self.next_id = 1;
    }

    pub fn remaining_for(&self, parent: Option<AgentId>) -> usize {
        let used = match self.quota {
            QuotaMode::Lifetime => self.spawned_by_parent.get(&parent).copied().unwrap_or(0),
            QuotaMode::Concurrent => self.active_children(parent),
        };
        let available = self.identity_limit(parent).saturating_sub(used);
        available.min(self.limits.max_total.saturating_sub(self.spawned_total))
    }

    pub fn limits(&self) -> SwarmLimits {
        self.limits
    }

    /// Replace the quotas at runtime; returns the limits now in force.
    ///
    /// Live members are **not** re-checked: they were admitted under the old number and
    /// killing them to fit a new one would throw away work the user already paid for. The
    /// new cap governs the next spawn — which is the direction the user is looking at
    /// when they lower it ("stop spawning more"), not "cancel what is running".
    pub fn set_limits(&mut self, limits: SwarmLimits) -> SwarmLimits {
        self.limits = limits;
        self.limits
    }

    /// Currently live (slot-occupying) member count, whole tree.
    pub fn active_count(&self) -> usize {
        self.members
            .values()
            .filter(|m| m.state.is_active())
            .count()
    }

    /// 单层活跃节点数，仅用于观测，不作为父代理累计配额。
    pub fn active_at(&self, depth: u32) -> usize {
        self.members
            .values()
            .filter(|m| m.state.is_active() && m.depth == depth)
            .count()
    }

    /// How many sub-agents have been spawned (including finished and reclaimed).
    ///
    /// Monotonic. **This is the quota view, not the memory view** — for current
    /// memory occupancy see [`Self::active_count`].
    pub fn total_spawned(&self) -> usize {
        self.spawned_total
    }

    pub fn get(&self, id: AgentId) -> Option<&MemberRecord> {
        self.members.get(&id)
    }

    /// Direct children of a member.
    pub fn children_of(&self, parent: AgentId) -> Vec<AgentId> {
        let mut v: Vec<_> = self
            .members
            .values()
            .filter(|m| m.parent == Some(parent))
            .map(|m| m.id)
            .collect();
        v.sort();
        v
    }

    /// Spawn a sub-agent.
    ///
    /// `parent` `None` means the main session spawned it (depth = 1).
    pub fn spawn(&mut self, parent: Option<AgentId>, task: &str) -> Result<AgentId, SwarmError> {
        // Depth check before quota: runaway recursion is more dangerous than a temporary over-quota
        let depth = match parent {
            Some(pid) => {
                let p = self.members.get(&pid).ok_or(SwarmError::NotFound(pid))?;
                if !p.state.is_active() {
                    return Err(SwarmError::ParentInactive(pid));
                }
                if !self.limits.allow_nested && p.depth >= 1 {
                    // Nesting disabled: a sub-agent must not spawn further
                    return Err(SwarmError::DepthLimit { limit: 1 });
                }
                p.depth + 1
            }
            None => 1,
        };

        if depth > self.limits.max_depth {
            return Err(SwarmError::DepthLimit {
                limit: self.limits.max_depth,
            });
        }

        if let Some(limit) = self.max_per_parent
            && self.active_children(parent) >= limit
        {
            return Err(SwarmError::ParentConcurrencyLimit { limit });
        }

        match self.quota {
            // Finished and reclaimed children still count, so serial spawning
            // cannot get around the per-parent limit.
            QuotaMode::Lifetime => {
                if self.spawned_by_parent.get(&parent).copied().unwrap_or(0)
                    >= self.identity_limit(parent)
                {
                    return Err(SwarmError::ConcurrencyLimit {
                        limit: self.identity_limit(parent),
                    });
                }
            }
            QuotaMode::Concurrent => {
                if self.active_children(parent) >= self.identity_limit(parent) {
                    return Err(SwarmError::ParentConcurrencyLimit {
                        limit: self.identity_limit(parent),
                    });
                }
            }
        }

        // Lifetime count: a **different** dimension the concurrency cap cannot cover —
        // "spawn one, wait, spawn the next" is always 1 live, yet can spawn forever
        if self.spawned_total >= self.limits.max_total {
            return Err(SwarmError::TotalLimit {
                limit: self.limits.max_total,
            });
        }

        let id = AgentId(self.next_id);
        self.next_id += 1;
        self.spawned_total += 1;
        *self.spawned_by_parent.entry(parent).or_default() += 1;
        self.members.insert(
            id,
            MemberRecord {
                id,
                parent,
                depth,
                state: MemberState::Running,
                label: truncate_label(task),
                unmetered: false,
            },
        );
        Ok(id)
    }

    /// Spawn a harness-internal helper (e.g. the goal reviewer).
    ///
    /// Depth rules still apply, but no quota is checked or spent and the
    /// helper never counts as a sibling: the user's own `Task` budget must not
    /// shrink because the harness reviewed a goal round.
    pub fn spawn_unmetered(
        &mut self,
        parent: Option<AgentId>,
        task: &str,
    ) -> Result<AgentId, SwarmError> {
        let depth = match parent {
            Some(pid) => {
                let p = self.members.get(&pid).ok_or(SwarmError::NotFound(pid))?;
                if !p.state.is_active() {
                    return Err(SwarmError::ParentInactive(pid));
                }
                if !self.limits.allow_nested && p.depth >= 1 {
                    return Err(SwarmError::DepthLimit { limit: 1 });
                }
                p.depth + 1
            }
            None => 1,
        };
        if depth > self.limits.max_depth {
            return Err(SwarmError::DepthLimit {
                limit: self.limits.max_depth,
            });
        }
        let id = AgentId(self.next_id);
        self.next_id += 1;
        self.members.insert(
            id,
            MemberRecord {
                id,
                parent,
                depth,
                // Running, but outside every count (`active_children` skips it).
                state: MemberState::Running,
                label: truncate_label(task),
                unmetered: true,
            },
        );
        Ok(id)
    }

    /// Run an unmetered helper again (the goal reviewer between rounds).
    /// `false` when it is not this parent's helper or is still running.
    pub fn resume_unmetered(&mut self, parent: Option<AgentId>, id: AgentId) -> bool {
        match self.members.get_mut(&id) {
            Some(m) if m.unmetered && m.parent == parent && !m.state.is_active() => {
                m.state = MemberState::Running;
                true
            }
            _ => false,
        }
    }

    /// Re-register a child restored from disk (session resume), as a finished
    /// identity that can be reused. Spends no quota; keeps ids monotonic.
    pub fn restore_member(
        &mut self,
        id: AgentId,
        parent: Option<AgentId>,
        depth: u32,
        label: &str,
    ) {
        self.next_id = self.next_id.max(id.0 + 1);
        self.members.insert(
            id,
            MemberRecord {
                id,
                parent,
                depth,
                state: MemberState::Completed,
                label: truncate_label(label),
                unmetered: false,
            },
        );
    }

    /// Mark a member finished; lifetime dispatch count is unchanged.
    pub fn finish(&mut self, id: AgentId, state: MemberState) -> Result<(), SwarmError> {
        let m = self.members.get_mut(&id).ok_or(SwarmError::NotFound(id))?;
        m.state = state;
        Ok(())
    }

    /// Remove a member record and reclaim memory.
    ///
    /// Separate from [`Self::finish`]: the record is kept a while for the UI,
    /// but a long-running pile of finished records wastes memory.
    pub fn forget(&mut self, id: AgentId) -> Option<MemberRecord> {
        self.members.remove(&id)
    }

    /// Drop all finished member records; return how many were reclaimed.
    pub fn forget_finished(&mut self) -> usize {
        let before = self.members.len();
        self.members.retain(|_, m| m.state.is_active());
        before - self.members.len()
    }

    /// Member ids of the whole subtree (including self).
    pub fn subtree(&self, root: AgentId) -> Vec<AgentId> {
        let mut out = vec![root];
        let mut frontier = vec![root];
        while let Some(cur) = frontier.pop() {
            for child in self.children_of(cur) {
                out.push(child);
                frontier.push(child);
            }
        }
        out.sort();
        out
    }
}

/// Truncate a task label by character.
fn truncate_label(task: &str) -> String {
    let mut s: String = task.chars().take(MAX_TASK_LABEL_CHARS).collect();
    if task.chars().count() > MAX_TASK_LABEL_CHARS {
        s.push('…');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_identity_resumes_without_spending_or_refunding_quota() {
        let mut s = Swarm::new(SwarmLimits::default());
        let id = s.spawn(None, "first").unwrap();
        for state in [MemberState::Completed, MemberState::Failed] {
            s.finish(id, state).unwrap();
            assert_eq!(
                s.resume(Some(AgentId(99)), id, "wrong"),
                Err(SwarmError::NotOwned(id))
            );
            s.resume(None, id, "next").unwrap();
            assert_eq!(s.total_spawned(), 1);
            assert_eq!(s.remaining_for(None), 2);
            assert_eq!(
                s.resume(None, id, "duplicate"),
                Err(SwarmError::AlreadyRunning(id))
            );
        }
    }
    #[test]
    fn independent_root_quota_does_not_raise_nested_quota() {
        let mut s = Swarm::new(SwarmLimits::default());
        assert_eq!(s.root_limit(), 3);
        assert_eq!(s.set_root_limit(100), 32);
        let roots: Vec<_> = (0..32).map(|_| s.spawn(None, "root").unwrap()).collect();
        assert!(s.spawn(None, "overflow").is_err());
        for _ in 0..3 {
            s.spawn(Some(roots[0]), "leaf").unwrap();
        }
        assert!(s.spawn(Some(roots[0]), "fourth").is_err());
        s.reset();
        assert_eq!(s.root_limit(), 32);
    }

    #[test]
    fn default_tree_has_two_levels_and_three_lifetime_children_per_parent() {
        let mut s = Swarm::new(SwarmLimits::default());
        let roots: Vec<_> = (0..3).map(|_| s.spawn(None, "root").unwrap()).collect();
        assert!(s.spawn(None, "fourth").is_err());
        for root in roots {
            for _ in 0..3 {
                let leaf = s.spawn(Some(root), "leaf").unwrap();
                assert!(s.spawn(Some(leaf), "third level").is_err());
                s.finish(leaf, MemberState::Completed).unwrap();
            }
            s.forget_finished();
            assert!(s.spawn(Some(root), "fourth ever").is_err());
        }
        assert_eq!(s.total_spawned(), 12);
    }

    fn swarm(max: usize) -> Swarm {
        Swarm::new(SwarmLimits {
            max_concurrent: max,
            max_depth: 3,
            allow_nested: true,
            max_total: usize::MAX,
        })
    }

    #[test]
    fn job_tree_allows_three_children_per_parent_at_two_levels() {
        let mut s = Swarm::new(SwarmLimits {
            max_concurrent: 9,
            max_depth: 2,
            allow_nested: true,
            max_total: 100,
        });
        s.set_parent_limit(3);
        let parents: Vec<_> = (0..3).map(|_| s.spawn(None, "parent").unwrap()).collect();
        assert_eq!(
            s.spawn(None, "fourth"),
            Err(SwarmError::ParentConcurrencyLimit { limit: 3 })
        );
        let mut leaves = Vec::new();
        for parent in parents {
            for _ in 0..3 {
                leaves.push(s.spawn(Some(parent), "leaf").unwrap());
            }
            assert_eq!(
                s.spawn(Some(parent), "fourth"),
                Err(SwarmError::ParentConcurrencyLimit { limit: 3 })
            );
        }
        assert_eq!(s.active_at(1), 3);
        assert_eq!(s.active_at(2), 9);
        assert_eq!(s.active_count(), 12);
        assert_eq!(
            s.spawn(Some(leaves[0]), "too deep"),
            Err(SwarmError::DepthLimit { limit: 2 })
        );
        let parent = s.members[&leaves[0]].parent;
        s.finish(leaves[0], MemberState::Completed).unwrap();
        assert!(s.spawn(parent, "replacement").is_ok());
    }

    #[test]
    fn spawns_a_root_child_at_depth_one() {
        let mut s = swarm(4);
        let id = s.spawn(None, "look into this bug").unwrap();
        let rec = s.get(id).unwrap();
        assert_eq!(rec.depth, 1);
        assert_eq!(rec.parent, None);
        assert_eq!(rec.state, MemberState::Running);
        assert_eq!(s.active_count(), 1);
    }

    #[test]
    fn spawns_nested_children_at_increasing_depth() {
        let mut s = swarm(10);
        let a = s.spawn(None, "a").unwrap();
        let b = s.spawn(Some(a), "b").unwrap();
        let c = s.spawn(Some(b), "c").unwrap();
        assert_eq!(s.get(b).unwrap().depth, 2);
        assert_eq!(s.get(c).unwrap().depth, 3);
    }

    #[test]
    fn enforces_the_concurrency_budget() {
        // This bounds memory, not throughput — over it must refuse, not queue
        let mut s = swarm(3);
        s.spawn(None, "1").unwrap();
        s.spawn(None, "2").unwrap();
        s.spawn(None, "3").unwrap();
        assert_eq!(
            s.spawn(None, "4"),
            Err(SwarmError::ConcurrencyLimit { limit: 3 })
        );
    }

    #[test]
    fn the_dispatch_cap_is_per_parent_not_per_level() {
        // 每个父代理独立计数，同层其他分支不能占用当前父代理的名额。
        let mut s = Swarm::new(SwarmLimits {
            max_concurrent: 2,
            max_depth: 3,
            allow_nested: true,
            max_total: 100,
        });
        let a = s.spawn(None, "1").unwrap();
        let b = s.spawn(None, "2").unwrap();
        assert_eq!(
            s.spawn(None, "3"),
            Err(SwarmError::ConcurrencyLimit { limit: 2 }),
            "第 1 层满了"
        );
        // 第 2 层此刻是空的，所以第 1 层的两个成员各派得动
        let a1 = s.spawn(Some(a), "1a").unwrap();
        let a2 = s.spawn(Some(a), "1b").unwrap();
        assert!(s.spawn(Some(b), "2a").is_ok());
        assert!(s.spawn(Some(b), "2b").is_ok());
        assert!(s.spawn(Some(b), "2c").is_err());
        // 第 3 层同样从零开始
        assert!(s.spawn(Some(a1), "1a-i").is_ok());
        // 而**根**那一层不受影响：b 的兄弟照样派得动
        assert!(
            s.spawn(None, "4").is_err(),
            "第 1 层仍然是满的（a、b 两个）"
        );
        let _ = (a2, b);
    }

    #[test]
    fn the_quotas_can_be_changed_mid_session() {
        // 弹窗改的就是这两个数：改完必须**立刻**对下一次 spawn 生效，
        // 而不是等下次开进程（用户按下回车就是想让下一句话按新数的来）。
        let mut s = swarm(1);
        s.spawn(None, "1").unwrap();
        assert!(s.spawn(None, "2").is_err(), "旧上限 1");
        let now = s.set_limits(SwarmLimits {
            max_concurrent: 4,
            max_depth: 1,
            allow_nested: true,
            max_total: 100,
        });
        assert_eq!(now.max_concurrent, 4);
        assert_eq!(s.limits().max_depth, 1);
        // 并发放开后派得动
        let b = s.spawn(None, "2").unwrap();
        // 深度改成 1：孩子再派就超了
        assert_eq!(
            s.spawn(Some(b), "deep"),
            Err(SwarmError::DepthLimit { limit: 1 }),
            "新深度上限立刻生效"
        );
    }

    #[test]
    fn lowering_the_cap_does_not_kill_the_running_ones() {
        // 调低上限是"别再派了"，不是"把在跑的掐掉"——那些活用户已经付过钱了。
        let mut s = swarm(3);
        let a = s.spawn(None, "1").unwrap();
        let b = s.spawn(None, "2").unwrap();
        s.set_limits(SwarmLimits {
            max_concurrent: 1,
            ..s.limits()
        });
        assert_eq!(s.active_count(), 2, "在跑的两个不动");
        assert!(s.spawn(None, "3").is_err(), "但新的派不出来");
        s.finish(a, MemberState::Completed).unwrap();
        s.finish(b, MemberState::Completed).unwrap();
        assert!(s.spawn(None, "4").is_err(), "完成不返还派发名额");
    }

    #[test]
    fn finishing_does_not_refund_dispatch_budget() {
        let mut s = swarm(1);
        let a = s.spawn(None, "a").unwrap();
        assert!(s.spawn(None, "b").is_err());
        s.finish(a, MemberState::Completed).unwrap();
        assert_eq!(s.active_count(), 0);
        assert!(s.spawn(None, "b").is_err());
    }

    #[test]
    fn enforces_the_depth_limit() {
        // Unbounded-depth spawn is infinite recursion; every layer costs memory
        let mut s = swarm(100);
        let a = s.spawn(None, "1").unwrap(); // depth 1
        let b = s.spawn(Some(a), "2").unwrap(); // depth 2
        let c = s.spawn(Some(b), "3").unwrap(); // depth 3
        assert_eq!(
            s.spawn(Some(c), "4"),
            Err(SwarmError::DepthLimit { limit: 3 })
        );
    }

    #[test]
    fn allow_nested_false_flattens_the_topology() {
        // Disabling nesting is the strongest recursion guard: a sub-agent must not spawn further
        let mut s = Swarm::new(SwarmLimits {
            max_concurrent: 10,
            max_depth: 5,
            allow_nested: false,
            max_total: usize::MAX,
        });
        let a = s.spawn(None, "root child").unwrap();
        assert_eq!(
            s.spawn(Some(a), "grandchild"),
            Err(SwarmError::DepthLimit { limit: 1 })
        );
        // The main session can still spawn directly
        s.spawn(None, "another root child").unwrap();
    }

    #[test]
    fn unknown_parent_is_reported_not_silently_created() {
        let mut s = swarm(4);
        assert_eq!(
            s.spawn(Some(AgentId(999)), "x"),
            Err(SwarmError::NotFound(AgentId(999)))
        );
    }

    #[test]
    fn depth_check_precedes_concurrency_check() {
        // When the quota is full, an over-deep spawn should report a depth error —
        // runaway recursion is the more fundamental problem; the error must name it
        let mut s = Swarm::new(SwarmLimits {
            max_concurrent: 1,
            max_depth: 1,
            allow_nested: true,
            max_total: usize::MAX,
        });
        s.spawn(None, "a").unwrap();
        // Quota is full; build a request that is both too deep and over quota
        let deep_parent = AgentId(1);
        s.members.get_mut(&deep_parent).unwrap().depth = 1;
        assert_eq!(
            s.spawn(Some(deep_parent), "b"),
            Err(SwarmError::DepthLimit { limit: 1 })
        );
    }

    #[test]
    fn task_labels_are_truncated_by_characters() {
        let long_task = "中".repeat(200);
        let mut s = swarm(4);
        let id = s.spawn(None, &long_task).unwrap();
        let label = &s.get(id).unwrap().label;
        // Truncation is by character; Chinese must not be split mid-character
        assert_eq!(label.chars().count(), MAX_TASK_LABEL_CHARS + 1); // +1 is the ellipsis
        assert!(label.ends_with('…'));
    }

    #[test]
    fn short_task_labels_are_left_intact() {
        let mut s = swarm(4);
        let id = s.spawn(None, "short task").unwrap();
        assert_eq!(s.get(id).unwrap().label, "short task");
    }

    #[test]
    fn children_of_lists_only_direct_children() {
        let mut s = swarm(10);
        let a = s.spawn(None, "a").unwrap();
        let b = s.spawn(Some(a), "b").unwrap();
        let c = s.spawn(Some(a), "c").unwrap();
        s.spawn(Some(b), "d").unwrap();

        let kids = s.children_of(a);
        assert_eq!(kids.len(), 2);
        assert!(kids.contains(&b) && kids.contains(&c));
    }

    #[test]
    fn subtree_covers_all_descendants() {
        let mut s = swarm(10);
        let a = s.spawn(None, "a").unwrap();
        let b = s.spawn(Some(a), "b").unwrap();
        let c = s.spawn(Some(b), "c").unwrap();
        let _other = s.spawn(None, "other").unwrap();

        let sub = s.subtree(a);
        assert_eq!(sub.len(), 3);
        assert!(sub.contains(&a) && sub.contains(&b) && sub.contains(&c));
    }

    #[test]
    fn forgetting_finished_members_reclaims_memory() {
        // Records accumulate with spawn; a long-running swarm must be able to reclaim
        let mut s = swarm(10);
        let ids: Vec<_> = (0..5)
            .map(|i| s.spawn(None, &format!("t{i}")).unwrap())
            .collect();
        for &id in &ids[..3] {
            s.finish(id, MemberState::Completed).unwrap();
        }
        assert_eq!(s.total_spawned(), 5);
        assert_eq!(s.forget_finished(), 3);
        assert_eq!(s.active_count(), 2, "live members must not be reclaimed");
        assert_eq!(
            s.total_spawned(),
            5,
            "lifetime count is **monotonic**: reclaiming memory must not refund already-spent quota"
        );
    }

    /// A swarm with a small lifetime cap.
    fn swarm_capped(total: usize) -> Swarm {
        Swarm::new(SwarmLimits {
            max_concurrent: 10,
            max_depth: 3,
            allow_nested: true,
            max_total: total,
        })
    }

    #[test]
    fn a_serial_spawn_loop_is_stopped_by_the_total_budget() {
        // The whole reason this quota exists: **the concurrency cap cannot catch it**.
        // Spawn one, wait, spawn the next — live count is always 1.
        let mut s = swarm_capped(3);
        for _ in 0..3 {
            let id = s.spawn(None, "t").unwrap();
            s.finish(id, MemberState::Completed).unwrap();
        }
        assert_eq!(s.active_count(), 0, "concurrency never hit the cap");
        assert_eq!(s.spawn(None, "t"), Err(SwarmError::TotalLimit { limit: 3 }));
    }

    #[test]
    fn finishing_an_agent_does_not_give_the_budget_back() {
        // The cost is **already spent**; resetting the count would let
        // "finish then spawn the next" bypass the limit
        let mut s = swarm_capped(1);
        let id = s.spawn(None, "t").unwrap();
        s.finish(id, MemberState::Completed).unwrap();
        assert!(s.spawn(None, "t").is_err(), "finish does not refund quota");
    }

    #[test]
    fn reclaiming_finished_records_does_not_give_the_budget_back() {
        // Especially important: reclaim is a **memory** operation and must not
        // refund quota — otherwise a spawn-and-reclaim loop can run forever
        let mut s = swarm_capped(2);
        for _ in 0..2 {
            let id = s.spawn(None, "t").unwrap();
            s.finish(id, MemberState::Completed).unwrap();
        }
        assert_eq!(s.forget_finished(), 2, "records were actually reclaimed");
        assert!(
            s.spawn(None, "t").is_err(),
            "reclaiming memory is not refunding quota"
        );
    }

    #[test]
    fn the_total_limit_message_explains_it_is_a_different_dimension() {
        // The error must say this is not the concurrency cap, or the model
        // will try to reduce concurrency and that is not the problem
        let msg = SwarmError::TotalLimit { limit: 5 }.to_string();
        assert!(msg.contains("lifetime"), "{msg}");
        assert!(
            msg.contains("concurrency"),
            "must distinguish from the concurrency cap: {msg}"
        );
        assert!(msg.contains("new session"), "must give a way out: {msg}");
    }

    #[test]
    fn finish_on_unknown_member_errors() {
        let mut s = swarm(4);
        assert_eq!(
            s.finish(AgentId(42), MemberState::Completed),
            Err(SwarmError::NotFound(AgentId(42)))
        );
    }

    #[test]
    fn spawned_ids_are_never_reused_and_do_not_collide() {
        let mut s = swarm(1000);
        let mut seen = std::collections::HashSet::new();
        for i in 0..50 {
            let id = s.spawn(None, &format!("t{i}")).unwrap();
            assert!(seen.insert(id), "id {id:?} was assigned twice");
        }
    }

    #[test]
    fn concurrent_mode_frees_a_slot_when_a_child_finishes() {
        let mut s = Swarm::new(SwarmLimits::default());
        s.set_quota_mode(QuotaMode::Concurrent);
        let mut ids = Vec::new();
        for _ in 0..3 {
            ids.push(s.spawn(None, "t").unwrap());
        }
        assert!(matches!(
            s.spawn(None, "t"),
            Err(SwarmError::ParentConcurrencyLimit { limit: 3 })
        ));
        s.finish(ids[0], MemberState::Completed).unwrap();
        // A long interactive session keeps delegating: serial spawns never run out.
        for _ in 0..20 {
            let id = s.spawn(None, "t").unwrap();
            s.finish(id, MemberState::Completed).unwrap();
        }
    }

    #[test]
    fn concurrent_mode_counts_resumed_children_as_running() {
        let mut s = Swarm::new(SwarmLimits::default());
        s.set_quota_mode(QuotaMode::Concurrent);
        let a = s.spawn(None, "a").unwrap();
        s.finish(a, MemberState::Completed).unwrap();
        let _b = s.spawn(None, "b").unwrap();
        let _c = s.spawn(None, "c").unwrap();
        let _d = s.spawn(None, "d").unwrap();
        assert!(matches!(
            s.resume(None, a, "again"),
            Err(SwarmError::ParentConcurrencyLimit { limit: 3 })
        ));
    }

    #[test]
    fn unmetered_helpers_spend_no_quota_in_either_mode() {
        for mode in [QuotaMode::Lifetime, QuotaMode::Concurrent] {
            let mut s = Swarm::new(SwarmLimits::default());
            s.set_quota_mode(mode);
            for _ in 0..10 {
                let r = s.spawn_unmetered(None, "goal reviewer").unwrap();
                s.finish(r, MemberState::Completed).unwrap();
            }
            let live = s.spawn_unmetered(None, "goal reviewer").unwrap();
            assert!(s.get(live).unwrap().state.is_active());
            for _ in 0..3 {
                s.spawn(None, "user task").unwrap();
            }
            // Exactly the user's three slots were used — none by the reviewers.
            assert_eq!(s.remaining_for(None), 0);
        }
    }

    #[test]
    fn restored_members_keep_ids_monotonic_and_are_reusable() {
        let mut s = Swarm::new(SwarmLimits::default());
        s.set_quota_mode(QuotaMode::Concurrent);
        s.restore_member(AgentId(7), None, 1, "old");
        let next = s.spawn(None, "new").unwrap();
        assert_eq!(next, AgentId(8));
        s.resume(None, AgentId(7), "again").unwrap();
    }
}
