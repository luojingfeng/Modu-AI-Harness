//! Session registry: allocate ids, track state, manage lifetime.
//!
//! # Why id allocation must recycle
//!
//! A long-running modu creates thousands of sessions. If ids only ever grow,
//! the counter itself is fine, but the **slot table keyed by id** grows without
//! bound with historical sessions — the classic "the longer it runs, the more
//! memory it uses" shape. Recycle ids from a free pool so the slot table's
//! size is determined by **concurrency**, not **historical total**.

use std::collections::HashMap;

use modu_protocol::SessionId;

/// Phase a session is currently in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPhase {
    /// Idle, waiting for user input.
    Idle,
    /// Requesting the model.
    Thinking,
    /// Executing tools.
    RunningTools,
    /// Closed, waiting to be reclaimed.
    Closed,
}

impl SessionPhase {
    /// Whether this phase occupies a concurrency slot.
    ///
    /// Idle and closed sessions do not — that is why "100 concurrent" can
    /// carry far more than 100 sessions in total: **only sessions that are
    /// actually running count as concurrent**.
    pub fn is_active(self) -> bool {
        matches!(self, SessionPhase::Thinking | SessionPhase::RunningTools)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    pub id: SessionId,
    pub phase: SessionPhase,
    /// Working directory, for display and dedup.
    pub cwd: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryError {
    /// Concurrency limit reached.
    ConcurrencyLimit { limit: usize },
    /// The given session does not exist.
    NotFound(SessionId),
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegistryError::ConcurrencyLimit { limit } => {
                write!(f, "concurrent session limit {limit} reached")
            }
            RegistryError::NotFound(id) => write!(f, "session {id} does not exist"),
        }
    }
}

impl std::error::Error for RegistryError {}

/// Session registry.
#[derive(Debug)]
pub struct Registry {
    entries: HashMap<SessionId, SessionEntry>,
    /// Recycled ids waiting to be reused. Vec rather than BTreeSet: allocate
    /// and free are both O(1), and id order is meaningless to callers.
    free_ids: Vec<SessionId>,
    next_id: SessionId,
    max_concurrent: usize,
}

impl Registry {
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            entries: HashMap::new(),
            free_ids: Vec::new(),
            next_id: 1,
            max_concurrent,
        }
    }

    /// Currently active (slot-occupying) session count.
    pub fn active_count(&self) -> usize {
        self.entries
            .values()
            .filter(|e| e.phase.is_active())
            .count()
    }

    /// Live session total (including idle).
    pub fn total_count(&self) -> usize {
        self.entries.len()
    }

    pub fn max_concurrent(&self) -> usize {
        self.max_concurrent
    }

    pub fn get(&self, id: SessionId) -> Option<&SessionEntry> {
        self.entries.get(&id)
    }

    /// Allocate a new session.
    ///
    /// Note: **creating does not occupy a concurrency slot** — a new session
    /// is idle. The slot is taken when it actually starts thinking (see
    /// [`Self::set_phase`]).
    pub fn create(&mut self, cwd: impl Into<String>) -> SessionId {
        let id = self.free_ids.pop().unwrap_or_else(|| {
            let id = self.next_id;
            self.next_id += 1;
            id
        });
        self.entries.insert(
            id,
            SessionEntry {
                id,
                phase: SessionPhase::Idle,
                cwd: cwd.into(),
            },
        );
        id
    }

    /// Change a session's phase, checking the concurrency limit when needed.
    pub fn set_phase(&mut self, id: SessionId, phase: SessionPhase) -> Result<(), RegistryError> {
        let was_active = self
            .entries
            .get(&id)
            .ok_or(RegistryError::NotFound(id))?
            .phase
            .is_active();

        // Only check on the inactive → active transition, so the same session
        // is not counted twice.
        if phase.is_active() && !was_active && self.active_count() >= self.max_concurrent {
            return Err(RegistryError::ConcurrencyLimit {
                limit: self.max_concurrent,
            });
        }

        let entry = self
            .entries
            .get_mut(&id)
            .ok_or(RegistryError::NotFound(id))?;
        entry.phase = phase;
        Ok(())
    }

    /// Close a session and recycle its id.
    pub fn close(&mut self, id: SessionId) -> Result<(), RegistryError> {
        self.entries
            .remove(&id)
            .ok_or(RegistryError::NotFound(id))?;
        self.free_ids.push(id);
        Ok(())
    }

    /// Snapshot of all sessions, sorted by id (stable display).
    pub fn snapshot(&self) -> Vec<SessionEntry> {
        let mut v: Vec<_> = self.entries.values().cloned().collect();
        v.sort_by_key(|e| e.id);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_sessions_with_distinct_ids() {
        let mut r = Registry::new(10);
        let a = r.create("/a");
        let b = r.create("/b");
        assert_ne!(a, b);
        assert_eq!(r.total_count(), 2);
    }

    #[test]
    fn new_sessions_are_idle_and_do_not_consume_slots() {
        // Key semantics: creating is not occupying a concurrency slot
        let mut r = Registry::new(2);
        r.create("/a");
        r.create("/b");
        r.create("/c");
        assert_eq!(r.total_count(), 3);
        assert_eq!(r.active_count(), 0);
    }

    #[test]
    fn idle_sessions_can_far_exceed_the_concurrency_limit() {
        // "100 concurrent" constrains what is running at once, not the session
        // total — allowing far more idle sessions than the limit is why this
        // design can carry multi-session workloads.
        let mut r = Registry::new(100);
        for i in 0..1000 {
            r.create(format!("/dir{i}"));
        }
        assert_eq!(r.total_count(), 1000);
        assert_eq!(r.active_count(), 0);
    }

    #[test]
    fn rejects_exceeding_the_concurrency_limit() {
        let mut r = Registry::new(2);
        let a = r.create("/a");
        let b = r.create("/b");
        let c = r.create("/c");

        r.set_phase(a, SessionPhase::Thinking).unwrap();
        r.set_phase(b, SessionPhase::Thinking).unwrap();
        assert_eq!(r.active_count(), 2);

        assert_eq!(
            r.set_phase(c, SessionPhase::Thinking),
            Err(RegistryError::ConcurrencyLimit { limit: 2 })
        );
        // The rejected session should stay as it was
        assert_eq!(r.get(c).unwrap().phase, SessionPhase::Idle);
    }

    #[test]
    fn re_setting_the_same_active_phase_does_not_double_count() {
        // Thinking → running tools is active-to-active and must not be blocked
        // by the concurrency limit.
        let mut r = Registry::new(1);
        let a = r.create("/a");
        r.set_phase(a, SessionPhase::Thinking).unwrap();
        r.set_phase(a, SessionPhase::RunningTools).unwrap();
        assert_eq!(r.active_count(), 1);
    }

    #[test]
    fn finishing_frees_a_slot_for_another_session() {
        let mut r = Registry::new(1);
        let a = r.create("/a");
        let b = r.create("/b");
        r.set_phase(a, SessionPhase::Thinking).unwrap();
        assert!(r.set_phase(b, SessionPhase::Thinking).is_err());

        // a finished → b should be able to start immediately
        r.set_phase(a, SessionPhase::Idle).unwrap();
        r.set_phase(b, SessionPhase::Thinking).unwrap();
        assert_eq!(r.active_count(), 1);
    }

    #[test]
    fn closed_ids_are_reused_instead_of_growing_forever() {
        // In a long-running modu the slot table must be sized by concurrency,
        // not historical total.
        let mut r = Registry::new(10);
        let mut seen = Vec::new();
        for _ in 0..5 {
            let id = r.create("/x");
            seen.push(id);
            r.close(id).unwrap();
        }
        // The same id is reused every time, and the total does not grow
        assert!(seen.iter().all(|&id| id == seen[0]));
        assert_eq!(r.total_count(), 0);
        assert_eq!(r.next_id, 2, "next_id should not grow with recycling");
    }

    #[test]
    fn reuses_dont_collide_with_live_sessions() {
        let mut r = Registry::new(10);
        let a = r.create("/a");
        let b = r.create("/b");
        r.close(a).unwrap();
        let c = r.create("/c"); // reuse a's id
        assert_eq!(c, a);
        assert_ne!(c, b);
        // b is still intact
        assert_eq!(r.get(b).unwrap().cwd, "/b");
        assert_eq!(r.total_count(), 2);
    }

    #[test]
    fn operations_on_unknown_sessions_report_not_found() {
        let mut r = Registry::new(10);
        assert_eq!(
            r.set_phase(999, SessionPhase::Idle),
            Err(RegistryError::NotFound(999))
        );
        assert_eq!(r.close(999), Err(RegistryError::NotFound(999)));
        assert!(r.get(999).is_none());
    }

    #[test]
    fn snapshot_is_sorted_and_complete() {
        let mut r = Registry::new(10);
        let a = r.create("/a");
        let b = r.create("/b");
        let c = r.create("/c");
        r.close(b).unwrap();

        let snap = r.snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].id, a);
        assert_eq!(snap[1].id, c);
        // Sorting keeps display stable (otherwise TUI tabs would jump)
        assert!(snap.windows(2).all(|w| w[0].id <= w[1].id));
    }

    #[test]
    fn closed_phase_is_not_active() {
        assert!(!SessionPhase::Closed.is_active());
        assert!(!SessionPhase::Idle.is_active());
        assert!(SessionPhase::Thinking.is_active());
        assert!(SessionPhase::RunningTools.is_active());
    }
}
