//! Shared, credential-scoped request admission. Never formats credential keys.
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestLimits {
    pub max_concurrent: usize,
    /// Smoothed request starts per minute; unset means no local RPM cap.
    pub requests_per_minute: Option<u32>,
}
impl Default for RequestLimits {
    fn default() -> Self {
        Self {
            max_concurrent: 8,
            requests_per_minute: None,
        }
    }
}
use crate::{ClientError, EventStream};
use std::collections::{HashMap, hash_map::RandomState};
use std::hash::BuildHasher;
use std::sync::{Mutex, OnceLock};
use tokio::time::Instant;

impl RequestLimits {
    pub fn from_env() -> Self {
        Self {
            max_concurrent: std::env::var("MODU_PROVIDER_MAX_CONCURRENT")
                .ok()
                .and_then(|s| s.parse().ok())
                .filter(|n| *n > 0)
                .unwrap_or(8),
            requests_per_minute: std::env::var("MODU_PROVIDER_RPM")
                .ok()
                .and_then(|s| s.parse().ok())
                .filter(|n| *n > 0),
        }
    }
}
/// Which queue a request waits in.
///
/// Every request of a credential shares `max_concurrent` slots, held for the
/// whole stream. With background sub-agents outliving a turn, eight of them
/// streaming could make the user's own turn wait behind them. Background
/// requests therefore also need a slot from a smaller pool that leaves
/// `reserved_for_foreground` slots free for foreground work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RequestLane {
    /// The user's turn and everything on its critical path.
    #[default]
    Foreground,
    /// Background sub-agents and their descendants.
    Background,
}

/// A held admission: the shared slot, plus the background-pool slot for a
/// background request.
pub(crate) struct Lease {
    _slot: OwnedSemaphorePermit,
    _lane: Option<OwnedSemaphorePermit>,
}

impl From<OwnedSemaphorePermit> for Lease {
    fn from(slot: OwnedSemaphorePermit) -> Self {
        Self {
            _slot: slot,
            _lane: None,
        }
    }
}

/// Slots background requests may never take.
fn reserved_for_foreground(max_concurrent: usize) -> usize {
    match max_concurrent {
        0 | 1 => 0,
        2 => 1,
        _ => 2,
    }
}

#[derive(Debug)]
pub(crate) struct Scheduler {
    slots: Arc<Semaphore>,
    background: Arc<Semaphore>,
    limits: RequestLimits,
    timing: tokio::sync::Mutex<Instant>,
    cooldown: Mutex<Instant>,
}
impl Scheduler {
    pub(crate) fn new(mut limits: RequestLimits) -> Self {
        limits.max_concurrent = limits.max_concurrent.clamp(1, 1024);
        limits.requests_per_minute = limits.requests_per_minute.filter(|n| *n > 0);
        Self {
            slots: Arc::new(Semaphore::new(limits.max_concurrent)),
            background: Arc::new(Semaphore::new(
                limits.max_concurrent - reserved_for_foreground(limits.max_concurrent),
            )),
            limits,
            timing: tokio::sync::Mutex::new(Instant::now()),
            cooldown: Mutex::new(Instant::now() - Duration::from_secs(3)),
        }
    }
    pub(crate) async fn acquire(&self) -> OwnedSemaphorePermit {
        // Tokio semaphore is FIFO and removes cancelled waiters.
        self.slots
            .clone()
            .acquire_owned()
            .await
            .expect("scheduler semaphore never closes")
    }
    /// Admission for one request in `lane`.
    pub(crate) async fn acquire_lane(&self, lane: RequestLane) -> Lease {
        match lane {
            RequestLane::Foreground => self.acquire().await.into(),
            RequestLane::Background => {
                // Background pool first: a background request never holds a
                // shared slot while it waits for its own pool.
                let lane = self
                    .background
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("scheduler semaphore never closes");
                Lease {
                    _slot: self.acquire().await,
                    _lane: Some(lane),
                }
            }
        }
    }
    pub(crate) async fn start_measured(&self) -> Duration {
        let start = Instant::now();
        self.start().await;
        start.elapsed()
    }
    pub(crate) async fn start(&self) {
        // FIFO pacing lock also prevents a herd when cooldown expires. Cancellation
        // before admission does not reserve a future RPM slot.
        let mut next = self.timing.lock().await;
        loop {
            let deadline = (*next).max(*self.cooldown.lock().unwrap());
            if deadline <= Instant::now() {
                break;
            }
            tokio::time::sleep_until(deadline).await;
        }
        let spacing = self
            .limits
            .requests_per_minute
            .map(|n| Duration::from_secs_f64(60.0 / f64::from(n)))
            .unwrap_or(Duration::ZERO);
        let now = Instant::now();
        let cooling = *self.cooldown.lock().unwrap();
        let recovery_spacing = if now.saturating_duration_since(cooling) < Duration::from_secs(2) {
            jitter(Duration::from_millis(25))
        } else {
            Duration::ZERO
        };
        *next = now + spacing.max(recovery_spacing);
    }
    pub(crate) fn cool_down(&self, delay: Duration) {
        let mut until = self.cooldown.lock().unwrap();
        let now = Instant::now();
        // A maliciously large header must not panic Instant arithmetic.
        let deadline = now
            .checked_add(delay)
            .unwrap_or_else(|| now + Duration::from_secs(3_153_600_000));
        *until = (*until).max(deadline);
    }
}

/// Process-local opaque fingerprints: never retain or format credential strings.
/// Conflicting policies for one account are rejected rather than opening a second pool.
pub(crate) fn shared(
    endpoint: &str,
    credential: &str,
    account: Option<&str>,
    limits: RequestLimits,
) -> Result<Arc<Scheduler>, ClientError> {
    type Registry = Mutex<HashMap<(u64, u64), (Arc<Scheduler>, Instant)>>;
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    static HASHES: OnceLock<(RandomState, RandomState)> = OnceLock::new();
    let (a, b) = HASHES.get_or_init(|| (RandomState::new(), RandomState::new()));
    // The HTTP adapter maps base/root and base/root/v1 to the same API URLs.
    // Preserve every tenant route component and query; only normalize this
    // conventional terminal version segment. Sharing is conservative for a
    // gateway that intentionally exposes both Responses versions.
    let canonical = reqwest::Url::parse(endpoint)
        .ok()
        .map(|mut url| {
            let path = url.path().trim_end_matches('/');
            let path = path.strip_suffix("/v1").unwrap_or(path).to_owned();
            url.set_path(if path.is_empty() { "/" } else { &path });
            url.set_fragment(None);
            url.to_string()
        })
        .unwrap_or_else(|| endpoint.trim_end_matches('/').to_owned());
    let scope = (canonical.as_str(), credential, account);
    let key = (a.hash_one(scope), b.hash_one(scope));
    let mut registry = REGISTRY.get_or_init(Default::default).lock().unwrap();
    let now = Instant::now();
    registry.retain(|_, (s, used)| {
        Arc::strong_count(s) > 1
            || now.duration_since(*used) < Duration::from_secs(600)
            || *s.cooldown.lock().unwrap() > now
    });
    let desired = Scheduler::new(limits);
    if let Some((s, used)) = registry.get_mut(&key) {
        if s.limits != desired.limits {
            return Err(ClientError::Parse(
                "Conflicting request limits for the same endpoint/account".into(),
            ));
        }
        *used = now;
        return Ok(s.clone());
    }
    let s = Arc::new(desired);
    registry.insert(key, (s.clone(), now));
    Ok(s)
}

pub(crate) fn hold(
    stream: EventStream,
    permit: impl Into<Lease>,
    scheduler: Arc<Scheduler>,
) -> EventStream {
    struct Held {
        inner: EventStream,
        lease: Option<(Lease, Arc<Scheduler>)>,
    }
    impl futures::Stream for Held {
        type Item = Result<crate::StreamEvent, ClientError>;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            let result = self.inner.as_mut().poll_next(cx);
            if let std::task::Poll::Ready(Some(Ok(crate::StreamEvent::ProviderError {
                kind, ..
            }))) = &result
                && matches!(
                    kind.as_str(),
                    "rate_limit_exceeded"
                        | "rate_limit_error"
                        | "overloaded_error"
                        | "server_overloaded"
                )
                && let Some((_, s)) = &self.lease
            {
                s.cool_down(jitter(Duration::from_secs(1)));
            }
            if result.is_ready() && matches!(result, std::task::Poll::Ready(None)) {
                self.lease.take();
            }
            result
        }
    }
    Box::pin(Held {
        inner: stream,
        lease: Some((permit.into(), scheduler)),
    })
}

/// Independent jitter, never shorter than a server-specified cooldown.
pub(crate) fn jitter(delay: Duration) -> Duration {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    static HASH: OnceLock<RandomState> = OnceLock::new();
    let n = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let fraction = HASH.get_or_init(RandomState::new).hash_one(n) % 1001;
    delay.saturating_add(delay.mul_f64(fraction as f64 / 4000.0))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn holds_capacity_until_lease_dropped_and_cancelled_waiter_does_not_leak() {
        let s = Scheduler::new(RequestLimits {
            max_concurrent: 1,
            ..Default::default()
        });
        let first = s.acquire().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(20), s.acquire())
                .await
                .is_err()
        );
        drop(first);
        let second = tokio::time::timeout(Duration::from_millis(100), s.acquire())
            .await
            .unwrap();
        drop(second);
        assert!(s.acquire().await.num_permits() == 1);
    }
    #[tokio::test]
    async fn rpm_and_shared_cooldown_delay_starts() {
        let s = Scheduler::new(RequestLimits {
            requests_per_minute: Some(1200),
            ..Default::default()
        });
        s.start().await;
        let before = Instant::now();
        s.start().await;
        assert!(before.elapsed() >= Duration::from_millis(45));
        s.cool_down(Duration::from_millis(80));
        let before = Instant::now();
        s.start().await;
        assert!(before.elapsed() >= Duration::from_millis(75));
    }
    #[test]
    fn scope_shares_between_clients_but_isolates_accounts_and_endpoints() {
        let a = shared(
            "https://scope-test.invalid",
            "secret-a",
            None,
            Default::default(),
        )
        .unwrap();
        let b = shared(
            "https://scope-test.invalid/",
            "secret-a",
            None,
            Default::default(),
        )
        .unwrap();
        let c = shared(
            "https://scope-test.invalid",
            "secret-b",
            None,
            Default::default(),
        )
        .unwrap();
        let d = shared(
            "https://other-test.invalid",
            "secret-a",
            None,
            Default::default(),
        )
        .unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &c));
        assert!(!Arc::ptr_eq(&a, &d));
        assert!(
            shared(
                "https://scope-test.invalid",
                "secret-a",
                None,
                RequestLimits {
                    max_concurrent: 1,
                    ..Default::default()
                }
            )
            .is_err()
        );
    }
    #[tokio::test]
    async fn stream_eof_and_drop_release_without_dropping_stream_object() {
        use futures::StreamExt;
        let s = Arc::new(Scheduler::new(RequestLimits {
            max_concurrent: 1,
            ..Default::default()
        }));
        let mut stream = hold(
            Box::pin(futures::stream::empty()),
            s.acquire().await,
            s.clone(),
        );
        assert!(stream.next().await.is_none());
        let lease = tokio::time::timeout(Duration::from_millis(30), s.acquire())
            .await
            .unwrap();
        drop(lease);
        let pending = hold(
            Box::pin(futures::stream::pending()),
            s.acquire().await,
            s.clone(),
        );
        drop(pending);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), s.acquire())
                .await
                .is_ok()
        );
    }
    #[tokio::test]
    async fn admission_is_fifo_and_cancelled_head_does_not_block_followers() {
        let s = Scheduler::new(RequestLimits {
            max_concurrent: 1,
            ..Default::default()
        });
        let lease = s.acquire().await;
        let mut first = Box::pin(s.acquire());
        let mut second = Box::pin(s.acquire());
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        drop(lease);
        assert!(futures::poll!(&mut second).is_pending());
        drop(first); // cancelled oldest waiter must return its assigned permit
        assert!(
            tokio::time::timeout(Duration::from_millis(30), second)
                .await
                .is_ok()
        );
    }
    #[test]
    fn v1_alias_is_shared_but_tenant_routes_are_isolated() {
        let a = shared(
            "https://alias.invalid/tenant-a",
            "key",
            None,
            Default::default(),
        )
        .unwrap();
        let b = shared(
            "https://alias.invalid/tenant-a/v1/",
            "key",
            None,
            Default::default(),
        )
        .unwrap();
        let c = shared(
            "https://alias.invalid/tenant-b/v1",
            "key",
            None,
            Default::default(),
        )
        .unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &c));
    }
    #[tokio::test]
    async fn background_requests_leave_foreground_slots_free() {
        let s = Scheduler::new(RequestLimits {
            max_concurrent: 4,
            ..Default::default()
        });
        let a = s.acquire_lane(RequestLane::Background).await;
        let b = s.acquire_lane(RequestLane::Background).await;
        // The third background request waits: two slots are reserved…
        let mut third = Box::pin(s.acquire_lane(RequestLane::Background));
        assert!(futures::poll!(&mut third).is_pending());
        // …so the user's turn still gets in at once, twice.
        let f1 = tokio::time::timeout(
            Duration::from_millis(30),
            s.acquire_lane(RequestLane::Foreground),
        )
        .await
        .expect("foreground is not queued behind background work");
        let f2 = tokio::time::timeout(
            Duration::from_millis(30),
            s.acquire_lane(RequestLane::Foreground),
        )
        .await
        .expect("both reserved slots are usable");
        drop((a, f1, f2));
        assert!(
            tokio::time::timeout(Duration::from_millis(30), third)
                .await
                .is_ok()
        );
        drop(b);
    }
}
