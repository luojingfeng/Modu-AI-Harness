//! An injectable provider interface.
//!
//! # Why a trait is needed
//!
//! Constructing [`crate::Client`] locks in "talk HTTP". Call sites
//! (`Agent::drive_inner`) therefore cannot be driven in tests — checking
//! upper-layer logic such as "usage is accumulated after a round", "the
//! tool loop stops after three rounds", or "a workflow that dies in stage 2
//! resumes from stage 2" would require a real network request.
//!
//! Network requests are uncontrollable: slow, need a key, cost money, and
//! fail for reasons unrelated to the logic. Those upper-layer behaviours
//! could previously only be confirmed by reading the code. That is exactly
//! the gap this project keeps hitting — declared behaviour never proven on
//! the execution path.
//!
//! After extracting a trait, tests can install a **scripted** implementation
//! and turn that upper-layer logic into deterministic microsecond unit tests.
//!
//! # Why return `Pin<Box<dyn Future>>` instead of `async fn`
//!
//! `async fn` in a trait (AFIT) makes the trait dyn-incompatible, and
//! callers hold `Arc<dyn Provider>` — swapping implementations at runtime
//! is one of the reasons this trait exists (ACP, modu, and TUI may each
//! need a wrapper). One box is negligible next to a network round-trip.

use std::future::Future;
use std::pin::Pin;

use futures::Stream;

use crate::StreamEvent;
use crate::chat::ChatRequest;
use crate::client::{Client, ClientError, Protocol};

/// A normalized event stream. Byte-for-byte the same return type as
/// [`Client::stream`].
pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, ClientError>> + Send>>;

/// Accepted 仅表示远端 API 接管；Retained 表示本地恢复接管，两者都不得自动重发。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteerResult {
    Accepted {
        id: String,
    },
    /// 本地恢复已取走追加日志；不代表远端接受，传输实现不应生成此结果。
    Retained,
    Unavailable,
    Rejected {
        message: String,
    },
}

/// Originator of one streaming request.
pub trait Provider: Send + Sync + 'static {
    /// Retire transport state when a conversation ends or changes identity.
    fn forget_session(&self, _session_id: &str) {}

    fn steer<'a>(
        &'a self,
        _session_id: &'a str,
        _input: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<SteerResult, ClientError>> + Send + 'a>> {
        Box::pin(async { Ok(SteerResult::Unavailable) })
    }

    /// Start a request and return a normalized event stream.
    ///
    /// Implementations **should** finish "connect + status check" retries
    /// before returning; once a stream has been returned they must not
    /// resend (the caller may already have received partial text).
    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        protocol: Protocol,
    ) -> Pin<Box<dyn Future<Output = Result<EventStream, ClientError>> + Send + 'a>>;
}

impl Provider for Client {
    fn forget_session(&self, session_id: &str) {
        Client::forget_session(self, session_id);
    }

    fn steer<'a>(
        &'a self,
        session_id: &'a str,
        input: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<SteerResult, ClientError>> + Send + 'a>> {
        Box::pin(async move { Client::steer(self, session_id, input).await })
    }

    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        protocol: Protocol,
    ) -> Pin<Box<dyn Future<Output = Result<EventStream, ClientError>> + Send + 'a>> {
        // Deliberately write an `async move` block instead of
        // `Box::pin(self.stream(req, protocol))`: the latter would resolve
        // to this trait method and recurse forever. Call the inherent method.
        Box::pin(async move { Client::stream(self, req, protocol).await })
    }
}

/// One reply: either a sequence of events, or an error.
type Reply = Result<Vec<StreamEvent>, ClientError>;

/// A [`Provider`] that answers from a script.
///
/// Used only in tests and examples — it lives in the library so cli /
/// modu / tui tests do not each copy a fake.
#[derive(Clone)]
pub struct Scripted {
    responses: std::sync::Arc<std::sync::Mutex<Vec<Reply>>>,
    /// How many times it has been called. Callers assert "how many requests
    /// were sent in total" from this.
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Scripted {
    /// Answer in order: the n-th call returns the n-th event sequence.
    pub fn new(responses: Vec<Vec<StreamEvent>>) -> Self {
        Self {
            responses: std::sync::Arc::new(std::sync::Mutex::new(
                responses.into_iter().map(Ok).collect(),
            )),
            calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    /// Queue a failure. Used to verify retry and error-propagation paths.
    pub fn push_error(&self, e: ClientError) {
        self.responses
            .lock()
            .expect("scripted lock poisoned")
            .push(Err(e));
    }

    /// Number of requests already issued.
    pub fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Provider for Scripted {
    fn stream<'a>(
        &'a self,
        _req: &'a ChatRequest,
        _protocol: Protocol,
    ) -> Pin<Box<dyn Future<Output = Result<EventStream, ClientError>> + Send + 'a>> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let next = {
            let mut q = self.responses.lock().expect("scripted lock poisoned");
            if q.is_empty() {
                // Being called after the script is exhausted is a **test
                // bug**, not a bug in the code under test. Return a clear
                // error instead of panicking: a panic disguises "script too
                // short" as "lock poisoned under concurrency", which sends
                // debugging in the wrong direction entirely.
                Err(ClientError::Parse(format!(
                    "Scripted provider script exhausted; no reply for call {}",
                    n + 1
                )))
            } else {
                q.remove(0)
            }
        };
        Box::pin(async move {
            match next {
                Ok(events) => {
                    let s = futures::stream::iter(events.into_iter().map(Ok));
                    Ok(Box::pin(s) as EventStream)
                }
                Err(e) => Err(e),
            }
        })
    }
}
