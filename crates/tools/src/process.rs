//! Session-owned shell jobs. Cancellation requests and verified settlement are distinct.
use modu_core::ToolOutcome;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::task::{AbortHandle, JoinHandle};

#[derive(Debug)]
struct Job {
    task: tokio::sync::Mutex<Option<JoinHandle<ToolOutcome>>>,
    abort: AbortHandle,
    output: Option<Arc<crate::output::OutputFeed>>,
    cleanup: Option<crate::exec::CleanupState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupFailure {
    pub job_id: String,
    pub stage: &'static str,
    pub reason: String,
}

#[must_use = "a cancellation request is not a verified cleanup acknowledgement"]
#[derive(Debug, Clone, Default)]
pub struct CancelAllReport {
    pub confirmed_ids: Vec<String>,
    pub failures: Vec<CleanupFailure>,
}
impl CancelAllReport {
    pub fn result(&self) -> Result<(), String> {
        if self.failures.is_empty() {
            return Ok(());
        }
        Err(format!(
            "cleanup_unverified: {}",
            self.failures
                .iter()
                .map(|e| format!("job {} {}: {}", e.job_id, e.stage, e.reason))
                .collect::<Vec<_>>()
                .join("; ")
        ))
    }
}

#[derive(Debug, Default)]
struct Registry {
    jobs: HashMap<String, Arc<Job>>,
    closing: bool,
    active_bulks: usize,
    failures: HashMap<String, CleanupFailure>,
}

/// One already-polled bulk request owns one admission barrier, including while
/// it waits for another settlement. Notification alone does not settle it.
struct BulkRequest<'a> {
    registry: &'a Mutex<Registry>,
    active: bool,
}
impl BulkRequest<'_> {
    fn finish(&mut self, registry: &mut Registry) {
        registry.active_bulks -= 1;
        self.active = false;
        registry.closing = registry.active_bulks != 0
            || !registry.failures.is_empty()
            || !registry.jobs.is_empty();
    }
}
impl Drop for BulkRequest<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut registry = self.registry.lock().unwrap();
            registry.active_bulks -= 1;
            // Dropping a request is not a verified settlement. A later actual
            // settlement may reopen admission after all active requests finish.
            registry.closing = true;
        }
    }
}
fn cleanup_error_outcome(id: &str, cancel: bool, error: &str) -> ToolOutcome {
    let message = if cancel {
        format!("[cancel requested; {error}]")
    } else {
        format!("[{error}]")
    };
    ToolOutcome::error(id.to_string(), message)
}

/// Upper bound on a single `Process(poll|wait)` wait duration (10 minutes).
///
/// Raising this from 60s prevents long-running build/conversion jobs from waking
/// the model every minute (burning full-context LLM rounds just to poll again).
pub const MAX_PROCESS_WAIT_MS: u64 = 600_000;

#[derive(Debug, Default)]
pub struct Processes {
    registry: Mutex<Registry>,
    settle: tokio::sync::Mutex<()>,
}
impl Processes {
    pub fn pending_ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.registry.lock().unwrap().jobs.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// A session-local sticky fence. Normal yielded jobs do not prohibit model polling.
    pub fn cleanup_result(&self) -> Result<(), String> {
        let registry = self.registry.lock().unwrap();
        Self::fence(&registry)
    }
    pub fn settled_result(&self) -> Result<(), String> {
        let registry = self.registry.lock().unwrap();
        Self::fence(&registry)?;
        if !registry.jobs.is_empty() {
            return Err("cleanup_pending: owned process handles remain".into());
        }
        Ok(())
    }
    fn fence(registry: &Registry) -> Result<(), String> {
        if !registry.failures.is_empty() {
            let mut failures: Vec<_> = registry.failures.values().cloned().collect();
            failures.sort_by(|a, b| a.job_id.cmp(&b.job_id));
            return CancelAllReport {
                confirmed_ids: vec![],
                failures,
            }
            .result();
        }
        if registry.closing || registry.active_bulks != 0 {
            return Err("cleanup_pending: cancellation has not settled".into());
        }
        Ok(())
    }
    fn fail(&self, id: &str, stage: &'static str, error: impl std::fmt::Display) {
        let mut registry = self.registry.lock().unwrap();
        registry.closing = true;
        registry
            .failures
            .entry(id.into())
            .or_insert_with(|| CleanupFailure {
                job_id: id.into(),
                stage,
                reason: error.to_string().chars().take(512).collect(),
            });
    }
    fn check_cleanup(&self, id: &str, job: &Job) -> Result<(), String> {
        if let Some(cleanup) = &job.cleanup
            && let Err(error) = cleanup.result()
        {
            self.fail(id, "cleanup", &error);
            return Err(error);
        }
        if let Some(error) = self.registry.lock().unwrap().failures.get(id) {
            return Err(format!("cleanup_unverified: {}", error.reason));
        }
        Ok(())
    }
    fn remove_confirmed(&self, id: &str) {
        let mut registry = self.registry.lock().unwrap();
        if !registry.failures.contains_key(id) {
            registry.jobs.remove(id);
        }
    }

    /// Request only; preserve join ownership and prohibit new admission until settlement.
    pub fn cancel_all_now(&self) {
        let mut registry = self.registry.lock().unwrap();
        registry.closing = true;
        for job in registry.jobs.values() {
            job.abort.abort();
        }
    }

    /// Abort every captured job before joining. An unknown result remains sticky and owned.
    pub async fn cancel_all(&self) -> CancelAllReport {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut request = {
            let mut registry = self.registry.lock().unwrap();
            registry.active_bulks += 1;
            registry.closing = true;
            for job in registry.jobs.values() {
                job.abort.abort();
            }
            BulkRequest {
                registry: &self.registry,
                active: true,
            }
        };
        let _settlement = match tokio::time::timeout_at(deadline, self.settle.lock()).await {
            Ok(guard) => guard,
            Err(_) => {
                let ids = self.pending_ids();
                for id in if ids.is_empty() {
                    vec!["<session>".into()]
                } else {
                    ids
                } {
                    self.fail(
                        &id,
                        "settlement",
                        "deadline waiting for concurrent bulk cancellation",
                    );
                }
                let registry = self.registry.lock().unwrap();
                let mut failures: Vec<_> = registry.failures.values().cloned().collect();
                failures.sort_by(|a, b| a.job_id.cmp(&b.job_id));
                return CancelAllReport {
                    confirmed_ids: vec![],
                    failures,
                };
            }
        };
        let jobs: Vec<_> = {
            let mut registry = self.registry.lock().unwrap();
            registry.closing = true;
            registry
                .jobs
                .iter()
                .map(|(id, job)| (id.clone(), job.clone()))
                .collect()
        };
        for (_, job) in &jobs {
            job.abort.abort();
        }
        let mut confirmed_ids = Vec::new();
        for (id, job) in jobs {
            let mut slot = match tokio::time::timeout_at(deadline, job.task.lock()).await {
                Ok(slot) => slot,
                Err(_) => {
                    self.fail(
                        &id,
                        "join",
                        "settlement deadline waiting for concurrent poll",
                    );
                    continue;
                }
            };
            if let Some(handle) = slot.as_mut() {
                match tokio::time::timeout_at(deadline, &mut *handle).await {
                    Ok(result) => {
                        slot.take();
                        if let Err(error) = result
                            && !error.is_cancelled()
                        {
                            self.fail(&id, "join", error);
                        }
                    }
                    Err(_) => {
                        self.fail(&id, "join", "settlement deadline; join ownership retained");
                        continue;
                    }
                }
            }
            // A concurrent poll may have taken the handle; it cannot take away cleanup evidence.
            if self.check_cleanup(&id, &job).is_ok() {
                self.remove_confirmed(&id);
                confirmed_ids.push(id);
            }
        }
        let mut registry = self.registry.lock().unwrap();
        let mut failures: Vec<_> = registry.failures.values().cloned().collect();
        failures.sort_by(|a, b| a.job_id.cmp(&b.job_id));
        confirmed_ids.sort();
        request.finish(&mut registry);
        CancelAllReport {
            confirmed_ids,
            failures,
        }
    }

    pub async fn start(
        &self,
        future: impl std::future::Future<Output = ToolOutcome> + Send + 'static,
    ) -> Result<String, String> {
        self.start_with_output(future, None).await
    }
    pub async fn start_with_output(
        &self,
        future: impl std::future::Future<Output = ToolOutcome> + Send + 'static,
        output: Option<Arc<crate::output::OutputFeed>>,
    ) -> Result<String, String> {
        self.start_tracked_with_output(future, output, None).await
    }
    pub async fn start_tracked_with_output(
        &self,
        future: impl std::future::Future<Output = ToolOutcome> + Send + 'static,
        output: Option<Arc<crate::output::OutputFeed>>,
        cleanup: Option<crate::exec::CleanupState>,
    ) -> Result<String, String> {
        let mut registry = self.registry.lock().unwrap();
        Self::fence(&registry)?;
        if registry.jobs.len() >= 16 {
            return Err("process limit reached (16); collect or cancel existing jobs".into());
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed).to_string();
        let task = tokio::spawn(future);
        let abort = task.abort_handle();
        registry.jobs.insert(
            id.clone(),
            Arc::new(Job {
                task: tokio::sync::Mutex::new(Some(task)),
                abort,
                output,
                cleanup,
            }),
        );
        Ok(id)
    }
    pub fn take_output(&self, id: &str) -> String {
        self.registry
            .lock()
            .unwrap()
            .jobs
            .get(id)
            .and_then(|job| job.output.as_ref())
            .map(|out| out.drain())
            .unwrap_or_default()
    }
    pub async fn poll(
        &self,
        id: &str,
        wait_ms: u64,
        cancel: bool,
    ) -> Result<Option<ToolOutcome>, String> {
        let job = self
            .registry
            .lock()
            .unwrap()
            .jobs
            .get(id)
            .cloned()
            .ok_or_else(|| "unknown process handle in this session".to_string())?;
        if cancel {
            job.abort.abort();
        }
        let mut slot = job.task.lock().await;
        let Some(task) = slot.as_mut() else {
            if let Err(error) = self.check_cleanup(id, &job) {
                return Ok(Some(cleanup_error_outcome(id, cancel, &error)));
            }
            if cancel {
                return Ok(Some(ToolOutcome::ok(
                    id.to_string(),
                    "[command cancelled or already collected]",
                )));
            }
            return Err("process result already collected".into());
        };
        let result = match tokio::time::timeout(
            std::time::Duration::from_millis(wait_ms.min(MAX_PROCESS_WAIT_MS)),
            &mut *task,
        )
        .await
        {
            Err(_) => return Ok(None),
            Ok(result) => result,
        };
        slot.take();
        if let Err(error) = &result
            && !error.is_cancelled()
        {
            self.fail(id, "join", error);
        }
        if let Err(error) = self.check_cleanup(id, &job) {
            return Ok(Some(cleanup_error_outcome(id, cancel, &error)));
        }
        self.remove_confirmed(id);
        if cancel {
            return Ok(Some(ToolOutcome::ok(
                id.to_string(),
                format!(
                    "{}[command cancelled]",
                    job.output.as_ref().map(|f| f.drain()).unwrap_or_default()
                ),
            )));
        }
        result
            .map(|mut out| {
                if let Some(feed) = &job.output {
                    out.content = format!("{}{}", feed.drain(), out.content).into();
                }
                Some(out)
            })
            .map_err(|e| format!("command task failed: {e}"))
    }
}
impl Drop for Processes {
    fn drop(&mut self) {
        for job in self.registry.get_mut().unwrap().jobs.values() {
            job.abort.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn v048_every_polled_bulk_request_keeps_admission_closed_until_settled() {
        use std::future::Future;
        use std::sync::atomic::AtomicUsize;
        let jobs = Processes::default();
        let id = jobs.start(std::future::pending()).await.unwrap();
        let job = jobs.registry.lock().unwrap().jobs[&id].clone();
        let slot = job.task.lock().await;
        let first = jobs.cancel_all();
        let second = jobs.cancel_all();
        tokio::pin!(first, second);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        drop(slot);
        first.await.result().unwrap();
        // Notification of the second waiter is not execution or settlement.
        let polled = Arc::new(AtomicUsize::new(0));
        let spawned = polled.clone();
        let third = jobs
            .start(async move {
                spawned.fetch_add(1, Ordering::SeqCst);
                std::future::pending().await
            })
            .await;
        assert!(
            third.is_err(),
            "the second polled bulk is still pending; new work must not be spawned"
        );
        tokio::task::yield_now().await;
        assert_eq!(polled.load(Ordering::SeqCst), 0);
        assert!(jobs.cleanup_result().is_err());
        second.await.result().unwrap();
        jobs.settled_result().unwrap();
        jobs.start(std::future::pending()).await.unwrap();
        jobs.cancel_all().await.result().unwrap();
    }

    #[tokio::test]
    async fn v048_dropping_pending_bulk_after_another_settles_requires_fresh_settlement() {
        use std::future::Future;
        let jobs = Processes::default();
        let id = jobs.start(std::future::pending()).await.unwrap();
        let job = jobs.registry.lock().unwrap().jobs[&id].clone();
        let slot = job.task.lock().await;
        let mut first = Box::pin(jobs.cancel_all());
        let mut second = Box::pin(jobs.cancel_all());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        drop(slot);
        first.await.result().unwrap();
        drop(second);
        assert!(jobs.pending_ids().is_empty());
        assert!(jobs.start(std::future::pending()).await.is_err());
        assert!(jobs.settled_result().is_err());
        jobs.cancel_all().await.result().unwrap();
        jobs.settled_result().unwrap();
        jobs.start(std::future::pending()).await.unwrap();
        jobs.cancel_all().await.result().unwrap();
    }

    #[tokio::test]
    async fn v048_remaining_bulk_can_verify_settlement_after_first_is_dropped() {
        use std::future::Future;
        let jobs = Processes::default();
        let id = jobs.start(std::future::pending()).await.unwrap();
        let job = jobs.registry.lock().unwrap().jobs[&id].clone();
        let slot = job.task.lock().await;
        let mut first = Box::pin(jobs.cancel_all());
        let mut second = Box::pin(jobs.cancel_all());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        drop(first);
        assert!(jobs.start(std::future::pending()).await.is_err());
        drop(slot);
        second.await.result().unwrap();
        jobs.settled_result().unwrap();
        jobs.start(std::future::pending()).await.unwrap();
        jobs.cancel_all().await.result().unwrap();
    }

    #[tokio::test]
    async fn v048_bulk_unknown_remains_owned_after_settlement() {
        let jobs = Processes::default();
        let cleanup = crate::exec::CleanupState::default();
        cleanup.fail("synthetic collector identity unknown");
        let id = jobs
            .start_tracked_with_output(std::future::pending::<ToolOutcome>(), None, Some(cleanup))
            .await
            .unwrap();
        assert!(jobs.cancel_all().await.result().is_err());
        assert!(
            jobs.pending_ids().contains(&id),
            "unknown cleanup must retain an inspectable session-owned identity"
        );
    }

    #[tokio::test]
    async fn v048_empty_and_confirmed_bulk_allow_new_admission() {
        let jobs = Processes::default();
        assert!(jobs.cancel_all().await.result().is_ok());
        let id = jobs.start(std::future::pending()).await.unwrap();
        let report = jobs.cancel_all().await;
        assert_eq!(report.confirmed_ids, vec![id]);
        report.result().unwrap();
        jobs.settled_result().unwrap();
        let id = jobs
            .start(async { ToolOutcome::ok("next", "done") })
            .await
            .unwrap();
        assert!(!jobs.poll(&id, 1000, false).await.unwrap().unwrap().is_error);
    }

    #[tokio::test]
    async fn v048_concurrent_poll_and_two_bulk_calls_keep_unknown_sticky() {
        let jobs = Arc::new(Processes::default());
        let cleanup = crate::exec::CleanupState::default();
        cleanup.fail("synthetic missing descendant identity");
        let unknown = jobs
            .start_tracked_with_output(std::future::pending(), None, Some(cleanup))
            .await
            .unwrap();
        let confirmed = jobs.start(std::future::pending()).await.unwrap();
        let (other, id) = (jobs.clone(), unknown.clone());
        let poll = tokio::spawn(async move { other.poll(&id, 60_000, false).await });
        tokio::task::yield_now().await;
        let (first, second) = tokio::join!(jobs.cancel_all(), jobs.cancel_all());
        assert!(poll.await.unwrap().unwrap().unwrap().is_error);
        assert!(first.result().is_err() && second.result().is_err());
        assert!(
            first
                .failures
                .iter()
                .any(|failure| failure.job_id == unknown)
        );
        assert!(!jobs.pending_ids().contains(&confirmed));
        assert_eq!(jobs.pending_ids(), vec![unknown.clone()]);
        assert!(jobs.start(std::future::pending()).await.is_err());
        // The poll already consumed its join handle. Repeated bulk must still inspect cleanup.
        assert!(
            jobs.cancel_all()
                .await
                .failures
                .iter()
                .any(|failure| failure.job_id == unknown)
        );
    }

    #[tokio::test]
    async fn v048_bulk_closes_admission_while_poll_owns_join_slot() {
        let jobs = Arc::new(Processes::default());
        let id = jobs.start(std::future::pending()).await.unwrap();
        let job = jobs.registry.lock().unwrap().jobs[&id].clone();
        let slot = job.task.lock().await;
        let other = jobs.clone();
        let bulk = tokio::spawn(async move { other.cancel_all().await });
        tokio::task::yield_now().await;
        assert!(jobs.start(std::future::pending()).await.is_err());
        assert!(jobs.cleanup_result().is_err());
        drop(slot);
        bulk.await.unwrap().result().unwrap();
        jobs.settled_result().unwrap();
    }

    #[tokio::test]
    async fn v048_dropped_bulk_future_does_not_reopen_admission() {
        let jobs = Arc::new(Processes::default());
        let id = jobs.start(std::future::pending()).await.unwrap();
        let job = jobs.registry.lock().unwrap().jobs[&id].clone();
        let slot = job.task.lock().await;
        let other = jobs.clone();
        let bulk = tokio::spawn(async move { other.cancel_all().await });
        tokio::task::yield_now().await;
        bulk.abort();
        assert!(bulk.await.unwrap_err().is_cancelled());
        assert!(jobs.cleanup_result().is_err());
        assert!(jobs.pending_ids().contains(&id));
        assert!(jobs.start(std::future::pending()).await.is_err());
        drop(slot);
        // A later actual verified settlement can finish an interrupted request.
        jobs.cancel_all().await.result().unwrap();
    }

    #[tokio::test]
    async fn v047_cancel_exposes_unknown_cleanup_instead_of_success() {
        let jobs = Processes::default();
        let cleanup = crate::exec::CleanupState::default();
        cleanup.fail("injected owned PID query failure");
        let id = jobs
            .start_tracked_with_output(std::future::pending::<ToolOutcome>(), None, Some(cleanup))
            .await
            .unwrap();
        let outcome = jobs.poll(&id, 1000, true).await.unwrap().unwrap();
        assert!(outcome.is_error);
        assert!(outcome.content.contains("cleanup_unverified"));
        assert!(!outcome.content.contains("[command cancelled]"));
    }

    #[tokio::test]
    async fn v048_poll_without_cancel_reports_cleanup_unverified_without_cancel_prefix() {
        let jobs = Processes::default();
        let cleanup = crate::exec::CleanupState::default();
        cleanup.fail("injected cleanup failure");
        let id = jobs
            .start_tracked_with_output(
                async { ToolOutcome::ok("call", "done") },
                None,
                Some(cleanup),
            )
            .await
            .unwrap();
        let outcome = jobs.poll(&id, 1000, false).await.unwrap().unwrap();
        assert!(outcome.is_error);
        assert!(outcome.content.contains("cleanup_unverified"));
        assert!(!outcome.content.contains("cancel requested"));
    }

    #[tokio::test]
    async fn bookkeeping_keeps_uncollected_results_and_sync_cancel_aborts() {
        let jobs = Processes::default();
        let completed = jobs
            .start(async { ToolOutcome::ok("call", "done") })
            .await
            .unwrap();
        let pending = jobs
            .start(std::future::pending::<ToolOutcome>())
            .await
            .unwrap();
        tokio::task::yield_now().await;
        assert!(jobs.pending_ids().contains(&completed));
        assert!(jobs.pending_ids().contains(&pending));
        assert!(jobs.poll(&completed, 100, false).await.unwrap().is_some());
        assert_eq!(jobs.pending_ids(), vec![pending.clone()]);
        jobs.cancel_all_now();
        assert!(jobs.poll(&pending, 100, false).await.is_err());
        assert!(jobs.pending_ids().is_empty());
    }
    #[tokio::test]
    async fn incremental_output_is_consumed_once_and_cancel_interrupts_long_poll() {
        let jobs = Arc::new(Processes::default());
        let feed = Arc::new(crate::output::OutputFeed::default());
        let id = jobs
            .start_with_output(std::future::pending::<ToolOutcome>(), Some(feed.clone()))
            .await
            .unwrap();
        feed.push(0, b"first\n");
        assert_eq!(jobs.take_output(&id), "first\n");
        assert!(jobs.take_output(&id).is_empty());
        let (other, handle) = (jobs.clone(), id.clone());
        let poll = tokio::spawn(async move { other.poll(&handle, 60_000, false).await });
        tokio::task::yield_now().await;
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            jobs.poll(&id, 1000, true),
        )
        .await
        .unwrap();
        assert!(cancelled.is_ok(), "{cancelled:?}");
        assert!(poll.await.unwrap().is_err());
        assert!(jobs.pending_ids().is_empty());
    }
}
