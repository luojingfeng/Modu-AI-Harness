//! Parent-owned background child task registry. Dropping a parent cancels its children.
use std::{
    collections::{HashMap, VecDeque},
    fmt,
    future::Future,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc},
    task::AbortHandle,
};

const OUTPUT_LIMIT: usize = 64 * 1024;
const MAX_TASKS: usize = 1024;
const INBOX_CAPACITY: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryMode {
    Queue,
    Steer,
    Interrupt,
}

#[derive(Clone, Debug)]
pub struct TaskMessage {
    pub text: String,
    pub mode: DeliveryMode,
}
pub struct TaskInbox {
    receiver: mpsc::Receiver<TaskMessage>,
    admission: Arc<Mutex<bool>>,
}
impl TaskInbox {
    pub async fn recv(&mut self) -> Option<TaskMessage> {
        self.receiver.recv().await
    }
    pub fn try_recv(&mut self) -> Result<TaskMessage, mpsc::error::TryRecvError> {
        self.receiver.try_recv()
    }
    pub fn is_closed(&self) -> bool {
        self.receiver.is_closed()
    }
    /// Send admission and the final empty check share one lock. A successful
    /// send is either consumed or keeps the worker alive for its next turn.
    pub fn finish_if_empty(&mut self) -> Result<(), TaskMessage> {
        let mut accepting = lock(&self.admission);
        match self.receiver.try_recv() {
            Ok(message) => Err(message),
            Err(_) => {
                *accepting = false;
                self.receiver.close();
                Ok(())
            }
        }
    }
}
impl std::ops::Deref for TaskMessage {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    Running,
    Completed,
    Failed,
    Canceled,
}
impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }
}
/// Settlement of futures is independent from confirmation of owned resource cleanup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CleanupStatus {
    #[default]
    Pending,
    Confirmed,
    Unverified,
}
impl CleanupStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Confirmed => "confirmed",
            Self::Unverified => "unverified",
        }
    }
}
#[derive(Clone, Debug, Default)]
pub struct CleanupOutcome {
    pub status: CleanupStatus,
    pub errors: Vec<String>,
}
impl CleanupOutcome {
    pub fn confirmed() -> Self {
        Self {
            status: CleanupStatus::Confirmed,
            errors: Vec::new(),
        }
    }
    pub fn unverified(error: impl std::fmt::Display) -> Self {
        Self {
            status: CleanupStatus::Unverified,
            errors: vec![error.to_string().chars().take(2048).collect()],
        }
    }
    pub fn merge(&mut self, other: Self) {
        if other.status != CleanupStatus::Confirmed {
            self.status = CleanupStatus::Unverified;
        }
        self.errors.extend(
            other
                .errors
                .into_iter()
                .take(32usize.saturating_sub(self.errors.len())),
        );
    }
    pub fn result(&self) -> Result<(), String> {
        if self.status == CleanupStatus::Confirmed {
            Ok(())
        } else {
            Err(format!(
                "cleanup_{}: {}",
                self.status.as_str(),
                self.errors.join("; ")
            ))
        }
    }
}

#[derive(Clone, Debug)]
pub struct TaskSnapshot {
    pub id: u64,
    /// Monotonic run number within one logical agent identity.
    pub revision: u64,
    pub status: TaskStatus,
    /// The worker and cleanup monitor finished. Inspect `cleanup` separately;
    /// an unverified owner remains retained and cannot be reused.
    pub settled: bool,
    pub cleanup: CleanupOutcome,
    pub output: Option<String>,
    pub truncated: bool,
    /// When this revision started. `TaskControl status` reports elapsed and idle time from here,
    /// so a child that quietly waits on a command is distinguishable from a dead one.
    pub started_at: std::time::SystemTime,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundError {
    UnknownTask,
    DuplicateId,
    RegistryFull,
    InboxFull,
    MessageTooLarge,
    NotRunning,
    StillRunning,
    CleanupUnverified,
}
impl fmt::Display for BackgroundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnknownTask => "unknown task in this parent session",
            Self::DuplicateId => "task id already exists",
            Self::RegistryFull => "background task registry is full",
            Self::InboxFull => "task inbox is full; retry later",
            Self::MessageTooLarge => "task message exceeds 64 KiB",
            Self::NotRunning => "task is no longer running",
            Self::StillRunning => "task is still running or cleaning up",
            Self::CleanupUnverified => "cleanup_unverified: parent resource fence prohibits reuse",
        })
    }
}
impl std::error::Error for BackgroundError {}

struct State {
    snapshot: Mutex<TaskSnapshot>,
    notify: Notify,
    events: Arc<CompletionEvents>,
    _cleanup_owner: Option<Arc<dyn std::any::Any + Send + Sync>>,
}
#[derive(Default)]
struct CompletionEvents {
    queue: Mutex<VecDeque<(u64, u64)>>,
    notify: Notify,
    /// Bumped on every settlement; lets [`CompletionSignal`] wait for *new*
    /// completions without consuming queue entries others rely on.
    seq: std::sync::atomic::AtomicU64,
}

/// Wakes when any task of the registry settles. Holds no lock on the registry
/// or its owner, so the session layer can wait while the agent is idle.
#[derive(Clone)]
pub struct CompletionSignal(Arc<CompletionEvents>);

impl CompletionSignal {
    pub fn seq(&self) -> u64 {
        self.0.seq.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Return once a settlement newer than `seen` happened, or at `timeout`.
    pub async fn wait_past(&self, seen: u64, timeout: Duration) {
        let notified = self.0.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.seq() > seen {
            return;
        }
        let _ = tokio::time::timeout(timeout, notified).await;
    }
}
struct Entry {
    state: Arc<State>,
    inbox: mpsc::Sender<TaskMessage>,
    abort: AbortHandle,
    admission: Arc<Mutex<bool>>,
}

/// Not Clone: ownership of this registry defines the parent cancellation boundary.
#[derive(Default)]
pub struct BackgroundTasks {
    entries: Mutex<HashMap<u64, Entry>>,
    events: Arc<CompletionEvents>,
    cancelling: std::sync::atomic::AtomicBool,
}
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl BackgroundTasks {
    pub fn all_ids(&self) -> Vec<u64> {
        let mut ids: Vec<_> = lock(&self.entries).keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub fn cleanup_result(&self) -> Result<(), String> {
        self.check_entries(&lock(&self.entries))
    }
    pub fn settled_result(&self) -> Result<(), String> {
        let entries = lock(&self.entries);
        self.check_entries(&entries)?;
        if entries
            .values()
            .any(|entry| !lock(&entry.state.snapshot).settled)
        {
            return Err("cleanup_pending: background work remains".into());
        }
        Ok(())
    }
    fn check_entries(&self, entries: &HashMap<u64, Entry>) -> Result<(), String> {
        let mut pending = false;
        for entry in entries.values() {
            let snapshot = lock(&entry.state.snapshot);
            if snapshot.cleanup.status == CleanupStatus::Unverified {
                return snapshot.cleanup.result();
            }
            pending |= !snapshot.settled;
        }
        if self.cancelling.load(std::sync::atomic::Ordering::SeqCst) && pending {
            return Err("cleanup_pending: background cancellation has not settled".into());
        }
        if !pending {
            self.cancelling
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
    }
    pub fn cancel_all(&self) {
        let entries = lock(&self.entries);
        self.cancelling
            .store(true, std::sync::atomic::Ordering::SeqCst);
        for entry in entries.values() {
            cancel(entry);
        }
    }
    /// A host-observed settlement deadline is sticky even if the monitor later
    /// finishes. It is not an automatic recovery authorization.
    pub(crate) fn mark_cleanup_unverified(&self, id: u64, error: impl fmt::Display) {
        if let Some(entry) = lock(&self.entries).get(&id) {
            lock(&entry.state.snapshot)
                .cleanup
                .merge(CleanupOutcome::unverified(error));
        }
    }
    pub fn running_ids(&self) -> Vec<u64> {
        lock(&self.entries)
            .iter()
            .filter_map(|(id, entry)| (!lock(&entry.state.snapshot).settled).then_some(*id))
            .collect()
    }

    #[cfg(test)]
    pub fn spawn<F, Fut>(&self, id: u64, work: F) -> Result<(), BackgroundError>
    where
        F: FnOnce(TaskInbox) -> Fut + Send + 'static,
        Fut: Future<Output = Result<String, String>> + Send + 'static,
    {
        self.start(id, work, false)
    }
    #[cfg(test)]
    pub fn resume<F, Fut>(&self, id: u64, work: F) -> Result<(), BackgroundError>
    where
        F: FnOnce(TaskInbox) -> Fut + Send + 'static,
        Fut: Future<Output = Result<String, String>> + Send + 'static,
    {
        self.start(id, work, true)
    }
    #[cfg(test)]
    fn start<F, Fut>(&self, id: u64, work: F, resume: bool) -> Result<(), BackgroundError>
    where
        F: FnOnce(TaskInbox) -> Fut + Send + 'static,
        Fut: Future<Output = Result<String, String>> + Send + 'static,
    {
        self.start_with_cleanup(
            id,
            work,
            resume,
            std::future::ready(CleanupOutcome::confirmed()),
        )
    }
    #[cfg(test)]
    pub fn start_with_cleanup<F, Fut, C>(
        &self,
        id: u64,
        work: F,
        resume: bool,
        cleanup: C,
    ) -> Result<(), BackgroundError>
    where
        F: FnOnce(TaskInbox) -> Fut + Send + 'static,
        Fut: Future<Output = Result<String, String>> + Send + 'static,
        C: Future<Output = CleanupOutcome> + Send + 'static,
    {
        self.start_with_cleanup_owner(id, work, resume, cleanup, None)
    }
    pub(crate) fn start_with_cleanup_owner<F, Fut, C>(
        &self,
        id: u64,
        work: F,
        resume: bool,
        cleanup: C,
        cleanup_owner: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<(), BackgroundError>
    where
        F: FnOnce(TaskInbox) -> Fut + Send + 'static,
        Fut: Future<Output = Result<String, String>> + Send + 'static,
        C: Future<Output = CleanupOutcome> + Send + 'static,
    {
        let mut entries = lock(&self.entries);
        self.check_entries(&entries)
            .map_err(|_| BackgroundError::CleanupUnverified)?;
        let revision = match entries.get(&id) {
            Some(_) if !resume => return Err(BackgroundError::DuplicateId),
            Some(entry) => {
                let snapshot = lock(&entry.state.snapshot);
                if !snapshot.settled {
                    return Err(BackgroundError::StillRunning);
                }
                if snapshot.cleanup.status != CleanupStatus::Confirmed {
                    return Err(BackgroundError::CleanupUnverified);
                }
                snapshot
                    .revision
                    .checked_add(1)
                    .ok_or(BackgroundError::RegistryFull)?
            }
            None if resume => return Err(BackgroundError::UnknownTask),
            None => 1,
        };
        if !resume && entries.len() >= MAX_TASKS {
            return Err(BackgroundError::RegistryFull);
        }
        let state = Arc::new(State {
            snapshot: Mutex::new(TaskSnapshot {
                id,
                revision,
                status: TaskStatus::Running,
                settled: false,
                cleanup: CleanupOutcome::default(),
                output: None,
                truncated: false,
                started_at: std::time::SystemTime::now(),
            }),
            notify: Notify::new(),
            events: self.events.clone(),
            _cleanup_owner: cleanup_owner,
        });
        let (inbox, receiver) = mpsc::channel(INBOX_CAPACITY);
        let admission = Arc::new(Mutex::new(true));
        let receiver = TaskInbox {
            receiver,
            admission: admission.clone(),
        };
        let task = tokio::spawn(async move { work(receiver).await });
        let abort = task.abort_handle();
        let guard = CompletionGuard(state.clone());
        // The monitor is not aborted with the worker. Join first, then await
        // descendant/process cleanup, and only then publish settlement.
        tokio::spawn(async move {
            let result = task
                .await
                .unwrap_or_else(|e| Err(format!("background task stopped: {e}")));
            let cleanup = cleanup.await;
            let error = {
                let mut snapshot = lock(&guard.0.snapshot);
                if snapshot.cleanup.status == CleanupStatus::Pending {
                    snapshot.cleanup = cleanup;
                } else {
                    snapshot.cleanup.merge(cleanup);
                }
                snapshot.cleanup.result().err()
            };
            finish_work(guard, error.map_or(result, Err));
        });
        entries.insert(
            id,
            Entry {
                state,
                inbox,
                abort,
                admission,
            },
        );
        Ok(())
    }

    pub(crate) fn completion_signal(&self) -> CompletionSignal {
        CompletionSignal(self.events.clone())
    }

    /// A handle that cancels this run of `id` without holding the registry
    /// (or the agent that owns it). The session layer keeps one per child so
    /// the user can stop a single sub-agent while the parent's turn holds the
    /// agent lock. Cancelling a settled or newer run is a no-op.
    pub(crate) fn canceller(&self, id: u64) -> Option<Canceller> {
        lock(&self.entries).get(&id).map(|entry| Canceller {
            state: entry.state.clone(),
            abort: entry.abort.clone(),
            revision: lock(&entry.state.snapshot).revision,
        })
    }

    fn state(&self, id: u64) -> Result<Arc<State>, BackgroundError> {
        lock(&self.entries)
            .get(&id)
            .map(|e| e.state.clone())
            .ok_or(BackgroundError::UnknownTask)
    }
    pub fn status(&self, id: u64) -> Result<TaskSnapshot, BackgroundError> {
        Ok(lock(&self.state(id)?.snapshot).clone())
    }

    /// Remove obsolete events when an identity has already started a newer run.
    pub fn take_completed(&self) -> Vec<TaskSnapshot> {
        let events: Vec<_> = lock(&self.events.queue).drain(..).collect();
        events
            .into_iter()
            .filter_map(|(id, revision)| {
                self.status(id)
                    .ok()
                    .filter(|s| s.revision == revision && s.settled)
            })
            .collect()
    }

    /// Completion order, not input order. Timeout is represented by None.
    pub async fn wait_any(&self, ids: &[u64], timeout: Duration) -> Option<TaskSnapshot> {
        let deadline = tokio::time::Instant::now() + timeout.min(Duration::from_secs(60));
        loop {
            let notified = self.events.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let event = {
                let mut queue = lock(&self.events.queue);
                queue
                    .iter()
                    .position(|(id, _)| ids.contains(id))
                    .and_then(|i| queue.remove(i))
            };
            if let Some((id, revision)) = event {
                if let Ok(snapshot) = self.status(id)
                    && snapshot.revision == revision
                    && snapshot.settled
                {
                    return Some(snapshot);
                }
                continue;
            }
            // An explicit wait after a parent inbox already consumed every
            // completion must not sleep for a full timeout with no live producer.
            if ids
                .iter()
                .all(|id| self.status(*id).is_ok_and(|s| s.settled))
                || tokio::time::timeout_at(deadline, notified).await.is_err()
            {
                return None;
            }
        }
    }
    /// Wait for resource cleanup, including cancellation. Timeout returns an
    /// unsettled snapshot; never holds a lock while awaiting.
    pub async fn wait(&self, id: u64, timeout: Duration) -> Result<TaskSnapshot, BackgroundError> {
        let state = self.state(id)?;
        let deadline = tokio::time::Instant::now() + timeout.min(Duration::from_secs(60));
        loop {
            let notified = state.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let snapshot = lock(&state.snapshot).clone();
            if snapshot.settled {
                return Ok(snapshot);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Ok(lock(&state.snapshot).clone());
            }
        }
    }
    /// Enqueue without blocking on a full inbox. Consumption is cooperative in the worker.
    #[cfg(test)]
    pub async fn send(&self, id: u64, message: String) -> Result<(), BackgroundError> {
        self.deliver(id, message, DeliveryMode::Queue).await
    }
    pub async fn deliver(
        &self,
        id: u64,
        message: String,
        mode: DeliveryMode,
    ) -> Result<(), BackgroundError> {
        if message.len() > OUTPUT_LIMIT {
            return Err(BackgroundError::MessageTooLarge);
        }
        let entries = lock(&self.entries);
        let entry = entries.get(&id).ok_or(BackgroundError::UnknownTask)?;
        let accepting = lock(&entry.admission);
        if !*accepting {
            return Err(BackgroundError::NotRunning);
        }
        if lock(&entry.state.snapshot).status != TaskStatus::Running {
            return Err(BackgroundError::NotRunning);
        }
        entry
            .inbox
            .try_send(TaskMessage {
                text: message,
                mode,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => BackgroundError::InboxFull,
                mpsc::error::TrySendError::Closed(_) => BackgroundError::NotRunning,
            })
    }
    pub fn cancel(&self, id: u64) -> Result<(), BackgroundError> {
        let entries = lock(&self.entries);
        let entry = entries.get(&id).ok_or(BackgroundError::UnknownTask)?;
        cancel(entry);
        Ok(())
    }
}
fn cancel(entry: &Entry) {
    let mut snapshot = lock(&entry.state.snapshot);
    if snapshot.status == TaskStatus::Running {
        snapshot.status = TaskStatus::Canceled;
        entry.abort.abort();
    }
    drop(snapshot);
    entry.state.notify.notify_waiters();
}
/// See [`BackgroundTasks::canceller`].
#[derive(Clone)]
pub struct Canceller {
    state: Arc<State>,
    abort: AbortHandle,
    revision: u64,
}

impl Canceller {
    /// `true` when a running task was stopped.
    pub fn cancel(&self) -> bool {
        let mut snapshot = lock(&self.state.snapshot);
        if snapshot.revision != self.revision || snapshot.status != TaskStatus::Running {
            return false;
        }
        snapshot.status = TaskStatus::Canceled;
        // Only the user reaches this handle (the model cancels through
        // TaskControl), so say so: the parent must not just restart it.
        snapshot.output = Some(
            "Cancelled by the user. Do not restart this task unless the user asks; \
             continue with the rest of the work or report what remains."
                .into(),
        );
        self.abort.abort();
        drop(snapshot);
        self.state.notify.notify_waiters();
        true
    }

    pub fn is_running(&self) -> bool {
        let snapshot = lock(&self.state.snapshot);
        snapshot.revision == self.revision && !snapshot.settled
    }
}

impl Drop for BackgroundTasks {
    fn drop(&mut self) {
        for entry in lock(&self.entries).values() {
            cancel(entry);
        }
    }
}
fn finish_work(guard: CompletionGuard, result: Result<String, String>) {
    // The awaited worker future has been destroyed before publishing settlement.
    let (status, mut output) = match result {
        Ok(output) => (TaskStatus::Completed, output),
        Err(error) => (TaskStatus::Failed, error),
    };
    let truncated = output.len() > OUTPUT_LIMIT;
    if truncated {
        let mut boundary = OUTPUT_LIMIT;
        while !output.is_char_boundary(boundary) {
            boundary -= 1;
        }
        output.truncate(boundary);
    }
    let mut snapshot = lock(&guard.0.snapshot);
    if snapshot.status == TaskStatus::Running {
        snapshot.status = status;
        snapshot.output = Some(output);
        snapshot.truncated = truncated;
    }
    drop(snapshot);
    // Guard drop is the single settlement/notification point for every exit.
}

struct CompletionGuard(Arc<State>);
impl Drop for CompletionGuard {
    fn drop(&mut self) {
        let mut snapshot = lock(&self.0.snapshot);
        if snapshot.status == TaskStatus::Running {
            snapshot.status = TaskStatus::Failed;
            snapshot.output = Some("background task stopped without a result".into());
        }
        if snapshot.cleanup.status == CleanupStatus::Pending {
            snapshot.cleanup =
                CleanupOutcome::unverified("cleanup monitor ended without confirmation");
        }
        if snapshot.cleanup.status != CleanupStatus::Confirmed && snapshot.output.is_none() {
            snapshot.output = snapshot.cleanup.result().err();
        }
        snapshot.settled = true;
        let event = (snapshot.id, snapshot.revision);
        drop(snapshot);
        lock(&self.0.events.queue).push_back(event);
        self.0
            .events
            .seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.notify.notify_waiters();
        self.0.events.notify.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn v048_settled_unknown_is_not_reusable_and_retains_owner() {
        let tasks = BackgroundTasks::default();
        let owner = Arc::new(());
        let weak = Arc::downgrade(&owner);
        tasks
            .start_with_cleanup_owner(
                1,
                |_| async { Ok("work finished".into()) },
                false,
                std::future::ready(CleanupOutcome::unverified("descendant ownership unknown")),
                Some(owner),
            )
            .unwrap();
        let snapshot = tasks.wait(1, Duration::from_secs(1)).await.unwrap();
        assert!(snapshot.settled);
        assert_eq!(snapshot.status, TaskStatus::Failed);
        assert_eq!(snapshot.cleanup.status, CleanupStatus::Unverified);
        assert!(tasks.cleanup_result().is_err());
        assert!(weak.upgrade().is_some());
        assert_eq!(
            tasks.resume(1, |_| async { Ok("retry".into()) }),
            Err(BackgroundError::CleanupUnverified)
        );
        assert_eq!(
            tasks.spawn(2, |_| async { Ok("new".into()) }),
            Err(BackgroundError::CleanupUnverified)
        );
        tasks.cancel_all();
        assert!(tasks.settled_result().is_err());
    }

    #[tokio::test]
    async fn v048_cleanup_monitor_panic_never_defaults_to_confirmation() {
        let tasks = BackgroundTasks::default();
        tasks
            .start_with_cleanup(1, |_| async { Ok("work finished".into()) }, false, async {
                panic!("synthetic cleanup monitor panic");
            })
            .unwrap();
        let snapshot = tasks.wait(1, Duration::from_secs(1)).await.unwrap();
        assert!(snapshot.settled);
        assert!(snapshot.cleanup.result().is_err());
        assert!(tasks.settled_result().is_err());
    }

    #[tokio::test]
    async fn v048_empty_and_confirmed_background_allow_reuse() {
        let tasks = BackgroundTasks::default();
        tasks.cancel_all();
        tasks.settled_result().unwrap();
        tasks.spawn(1, |_| async { Ok("done".into()) }).unwrap();
        tasks
            .wait(1, Duration::from_secs(1))
            .await
            .unwrap()
            .cleanup
            .result()
            .unwrap();
        tasks.cancel_all();
        tasks.settled_result().unwrap();
        tasks.resume(1, |_| async { Ok("again".into()) }).unwrap();
        assert_eq!(
            tasks
                .wait(1, Duration::from_secs(1))
                .await
                .unwrap()
                .revision,
            2
        );
    }

    #[tokio::test]
    async fn cancellation_waits_for_async_descendant_cleanup() {
        let tasks = BackgroundTasks::default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tasks
            .start_with_cleanup(
                1,
                |_| async { std::future::pending().await },
                false,
                async {
                    let _ = rx.await;
                    CleanupOutcome::confirmed()
                },
            )
            .unwrap();
        tasks.cancel(1).unwrap();
        assert!(
            !tasks
                .wait(1, Duration::from_millis(2))
                .await
                .unwrap()
                .settled
        );
        tx.send(()).unwrap();
        assert!(tasks.wait(1, Duration::from_secs(1)).await.unwrap().settled);
    }

    #[tokio::test]
    async fn completed_identity_can_run_again_without_stale_completion() {
        let tasks = BackgroundTasks::default();
        tasks.spawn(7, |_| async { Ok("first".into()) }).unwrap();
        let first = tasks.wait(7, Duration::from_secs(1)).await.unwrap();
        assert_eq!(first.revision, 1);
        tasks.resume(7, |_| async { Ok("second".into()) }).unwrap();
        let second = tasks.wait_any(&[7], Duration::from_secs(1)).await.unwrap();
        assert_eq!(second.revision, 2);
        assert_eq!(second.output.as_deref(), Some("second"));
        assert_eq!(tasks.take_completed().len(), 0);
    }

    #[tokio::test]
    async fn wait_any_reports_fast_worker_before_slow_worker() {
        let tasks = BackgroundTasks::default();
        tasks
            .spawn(1, |_| async { std::future::pending().await })
            .unwrap();
        tasks.spawn(2, |_| async { Ok("ready".into()) }).unwrap();
        let ready = tasks
            .wait_any(&[1, 2], Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(ready.id, 2);
        assert!(!tasks.status(1).unwrap().settled);
        tasks.cancel(1).unwrap();
        tasks.wait(1, Duration::from_secs(1)).await.unwrap();
    }

    #[tokio::test]
    async fn canceled_polled_worker_settles_after_drop_cleanup() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Cleanup(Arc<AtomicBool>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let cleaned = Arc::new(AtomicBool::new(false));
        let cleanup = Cleanup(cleaned.clone());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let tasks = BackgroundTasks::default();
        tasks
            .spawn(43, move |_| async move {
                let _cleanup = cleanup;
                let _ = started_tx.send(());
                std::future::pending().await
            })
            .unwrap();
        started_rx.await.unwrap();
        tasks.cancel(43).unwrap();
        assert!(!tasks.status(43).unwrap().settled);
        let result = tasks.wait(43, Duration::from_secs(1)).await.unwrap();
        assert!(result.settled);
        assert_eq!(result.status, TaskStatus::Canceled);
        assert!(cleaned.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn cancel_wait_observes_cleanup_even_before_first_worker_poll() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Cleanup(Arc<AtomicBool>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let cleaned = Arc::new(AtomicBool::new(false));
        let cleanup = Cleanup(cleaned.clone());
        let tasks = BackgroundTasks::default();
        tasks
            .spawn(42, move |_| async move {
                let _cleanup = cleanup;
                std::future::pending().await
            })
            .unwrap();
        // No yield: cancellation happens before Tokio can first poll the child.
        tasks.cancel(42).unwrap();
        assert_eq!(tasks.status(42).unwrap().status, TaskStatus::Canceled);
        assert_eq!(
            tasks.running_ids(),
            vec![42],
            "cancel request is not cleanup completion"
        );
        let result = tasks.wait(42, Duration::from_secs(1)).await.unwrap();
        assert_eq!(result.status, TaskStatus::Canceled);
        assert!(result.settled);
        assert!(
            cleaned.load(Ordering::SeqCst),
            "wait returned before worker cleanup"
        );
        assert!(tasks.running_ids().is_empty());
    }

    #[tokio::test]
    async fn inbox_is_bounded_and_other_parents_cannot_access_tasks() {
        let tasks = BackgroundTasks::default();
        tasks
            .spawn(10, |inbox| async move {
                let _inbox = inbox;
                std::future::pending().await
            })
            .unwrap();
        let other = BackgroundTasks::default();
        assert_eq!(other.status(10).unwrap_err(), BackgroundError::UnknownTask);
        for _ in 0..INBOX_CAPACITY {
            tasks.send(10, "queued".into()).await.unwrap();
        }
        assert_eq!(
            tasks.send(10, "overflow".into()).await,
            Err(BackgroundError::InboxFull)
        );
        assert_eq!(
            tasks.send(10, "x".repeat(OUTPUT_LIMIT + 1)).await,
            Err(BackgroundError::MessageTooLarge)
        );
    }

    #[tokio::test]
    async fn panic_is_terminal_and_completed_results_survive_cancel() {
        let tasks = BackgroundTasks::default();
        tasks
            .spawn(1, |_| async {
                panic!("test worker panic");
            })
            .unwrap();
        assert_eq!(
            tasks.wait(1, Duration::from_secs(1)).await.unwrap().status,
            TaskStatus::Failed
        );
        tasks
            .spawn(2, |_| async { Err("failed check".into()) })
            .unwrap();
        assert_eq!(
            tasks.wait(2, Duration::from_secs(1)).await.unwrap().status,
            TaskStatus::Failed
        );
        tasks.cancel(2).unwrap();
        assert_eq!(
            tasks.status(2).unwrap().output.as_deref(),
            Some("failed check")
        );
    }

    #[tokio::test]
    async fn spawn_returns_and_wait_receives_final_result() {
        let tasks = BackgroundTasks::default();
        tasks
            .spawn(7, |mut inbox| async move {
                Ok(inbox.recv().await.unwrap().text)
            })
            .unwrap();
        assert_eq!(tasks.status(7).unwrap().status, TaskStatus::Running);
        tasks.send(7, "continue".into()).await.unwrap();
        let result = tasks.wait(7, Duration::from_secs(1)).await.unwrap();
        assert_eq!(result.status, TaskStatus::Completed);
        assert_eq!(result.output.as_deref(), Some("continue"));
        assert!(tasks.spawn(7, |_| async { Ok(String::new()) }).is_err());
        assert!(tasks.status(99).is_err());
    }

    #[tokio::test]
    async fn cancellation_and_timeout_are_observable() {
        let tasks = BackgroundTasks::default();
        tasks
            .spawn(1, |_| async { std::future::pending().await })
            .unwrap();
        assert_eq!(
            tasks.wait(1, Duration::ZERO).await.unwrap().status,
            TaskStatus::Running
        );
        tasks.cancel(1).unwrap();
        assert_eq!(
            tasks.wait(1, Duration::from_secs(1)).await.unwrap().status,
            TaskStatus::Canceled
        );
        assert!(tasks.send(1, "ignored".into()).await.is_err());
        tasks.cancel(1).unwrap();
    }

    #[tokio::test]
    async fn drop_aborts_work_and_output_is_utf8_bounded() {
        let tasks = BackgroundTasks::default();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tasks
            .spawn(1, |_| async move {
                let _guard = tx;
                std::future::pending().await
            })
            .unwrap();
        tokio::task::yield_now().await;
        drop(tasks);
        assert!(rx.await.is_err());
        let tasks = BackgroundTasks::default();
        tasks
            .spawn(2, |_| async { Ok("中".repeat(100_000)) })
            .unwrap();
        let result = tasks.wait(2, Duration::from_secs(1)).await.unwrap();
        assert!(result.output.unwrap().len() <= OUTPUT_LIMIT);
        assert!(result.truncated);
    }
    #[tokio::test]
    async fn wait_any_after_all_completions_consumed_returns_without_timeout() {
        let tasks = BackgroundTasks::default();
        tasks.spawn(1, |_| async { Ok("done".into()) }).unwrap();
        assert!(tasks.wait(1, Duration::from_secs(1)).await.unwrap().settled);
        assert_eq!(tasks.take_completed().len(), 1);
        let next = tokio::time::timeout(
            Duration::from_millis(100),
            tasks.wait_any(&[1], Duration::from_secs(60)),
        )
        .await
        .expect("settled identities have no future completion to wait for");
        assert!(next.is_none());
    }
}
