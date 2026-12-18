//! Interactive approval.
//!
//! The permission policy marks out-of-bounds-but-visible operations as
//! `Verdict::Ask` for the user to decide. This module is the channel that
//! sends the question out and brings the answer back.
//!
//! # Why "synchronous submit + oneshot reply"
//!
//! The obvious shape is `async fn request() -> Decision`, but that forces
//! every trait method to return `Pin<Box<dyn Future>>`, every impl to box,
//! and borrowed lifetimes become hard to settle. Submitting with a reply
//! channel attached keeps the trait a plain sync method:
//!
//! - **CLI**: read one stdin line and stuff the result into the channel
//!   (sync blocking is acceptable here)
//! - **modu**: register in a wait table, broadcast an event, return
//!   immediately; the client answer wakes the channel on another path
//!
//! The latter is the point — the server must not block the whole event
//! loop waiting for a human keypress.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use tokio::sync::oneshot;

/// Longest time to wait for a user answer.
///
/// There must be a cap: a session in an unattended environment that waits
/// here forever would hold a concurrency slot indefinitely.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

/// The question to ask the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalPrompt {
    pub tool: String,
    /// Call summary, e.g. `Write(/tmp/x.txt)` — what the user judges from.
    pub preview: String,
    /// Why approval is needed.
    pub reason: String,
    /// Scope key for the grant. `AllowAlways` remembers it.
    pub key: String,
    /// The sub-agent asking; `None` is the main session.
    pub agent: Option<modu_protocol::AgentTag>,
}

/// A submitted request: the question plus the reply channel.
#[derive(Debug)]
pub struct ApprovalRequest {
    pub prompt: ApprovalPrompt,
    /// The answer comes back here. Implementations **must** send a value,
    /// or the caller waits until [`APPROVAL_TIMEOUT`].
    pub respond: oneshot::Sender<ApprovalDecision>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// This call only.
    AllowOnce,
    /// Do not ask again for this class of operation in this session.
    AllowAlways,
    Deny,
}

/// Approval channel.
pub trait Approver: Send + Sync {
    /// Submit one approval request.
    ///
    /// **Implementations must return immediately** — do not wait for the
    /// user here; waiting is the caller's job. The result is sent back
    /// through [`ApprovalRequest::respond`].
    fn request(&self, req: ApprovalRequest);
}

/// Default when there is no interactive channel: deny everything.
///
/// This is the safe-side default: forgetting to wire a channel restricts
/// capability instead of silently allowing out-of-bounds work.
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyAll;

impl Approver for DenyAll {
    fn request(&self, req: ApprovalRequest) {
        let _ = req.respond.send(ApprovalDecision::Deny);
    }
}

/// Approve everything. Tests and explicit non-interactive use only.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAll;

impl Approver for AllowAll {
    fn request(&self, req: ApprovalRequest) {
        let _ = req.respond.send(ApprovalDecision::AllowOnce);
    }
}

/// Answer from a script, for tests.
#[derive(Debug, Default)]
pub struct Scripted {
    decisions: Mutex<VecDeque<ApprovalDecision>>,
    /// Questions received, so tests can assert what was actually asked.
    seen: Mutex<Vec<ApprovalPrompt>>,
}

impl Scripted {
    pub fn new(decisions: impl IntoIterator<Item = ApprovalDecision>) -> Self {
        Self {
            decisions: Mutex::new(decisions.into_iter().collect()),
            seen: Mutex::new(Vec::new()),
        }
    }

    /// Questions received, in order.
    pub fn seen(&self) -> Vec<ApprovalPrompt> {
        self.seen.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

impl Approver for Scripted {
    fn request(&self, req: ApprovalRequest) {
        if let Ok(mut seen) = self.seen.lock() {
            seen.push(req.prompt.clone());
        }
        // After the script runs out, keep denying: a test that omitted an
        // answer should look like "not approved", not panic or hang.
        let next = self
            .decisions
            .lock()
            .ok()
            .and_then(|mut d| d.pop_front())
            .unwrap_or(ApprovalDecision::Deny);
        let _ = req.respond.send(next);
    }
}

/// Parse a user's reply to an approval prompt.
///
/// `None` means unrecognised — the caller should **ask again**, not treat
/// it as denial. Turning a typo into a deny makes the user think they
/// failed to explain themselves.
pub fn parse_answer(s: &str) -> Option<ApprovalDecision> {
    match s.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" | "是" | "允许" => Some(ApprovalDecision::AllowOnce),
        "a" | "always" | "总是" | "都允许" => Some(ApprovalDecision::AllowAlways),
        // Bare enter is denial: the default must be the safe side.
        "n" | "no" | "否" | "拒绝" | "" => Some(ApprovalDecision::Deny),
        _ => None,
    }
}

impl ApprovalPrompt {
    /// Ask and wait for an answer.
    ///
    /// Timeout and a dropped channel both count as **deny**: no answer is
    /// not consent.
    pub async fn ask(self, approver: &dyn Approver) -> ApprovalDecision {
        let (respond, answer) = oneshot::channel();
        approver.request(ApprovalRequest {
            prompt: self,
            respond,
        });
        match tokio::time::timeout(APPROVAL_TIMEOUT, answer).await {
            Ok(Ok(decision)) => decision,
            Ok(Err(_)) => ApprovalDecision::Deny, // sender dropped
            Err(_) => ApprovalDecision::Deny,     // timeout
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt() -> ApprovalPrompt {
        ApprovalPrompt {
            tool: "Write".into(),
            preview: "Write(/tmp/x)".into(),
            reason: "超出工作区".into(),
            key: "write:/tmp".into(),
            agent: None,
        }
    }

    #[tokio::test]
    async fn deny_all_never_grants() {
        // The default must be the safe side.
        assert_eq!(prompt().ask(&DenyAll).await, ApprovalDecision::Deny);
    }

    #[tokio::test]
    async fn scripted_answers_in_order_then_falls_back_to_denial() {
        let a = Scripted::new([ApprovalDecision::AllowOnce, ApprovalDecision::AllowAlways]);
        assert_eq!(prompt().ask(&a).await, ApprovalDecision::AllowOnce);
        assert_eq!(prompt().ask(&a).await, ApprovalDecision::AllowAlways);
        // Script exhausted → deny, not panic or hang.
        assert_eq!(prompt().ask(&a).await, ApprovalDecision::Deny);
    }

    #[tokio::test]
    async fn the_question_reaches_the_approver_intact() {
        // The user sees exactly this; dropping any field makes approval a
        // blind sign-off.
        let a = Scripted::new([ApprovalDecision::Deny]);
        let p = prompt();
        p.clone().ask(&a).await;
        assert_eq!(a.seen(), vec![p]);
    }

    #[test]
    fn bare_enter_denies_rather_than_granting() {
        // Enter usually means "didn't read, moving on"; default must be deny.
        assert_eq!(parse_answer(""), Some(ApprovalDecision::Deny));
        assert_eq!(parse_answer("  \n"), Some(ApprovalDecision::Deny));
    }

    #[test]
    fn answers_accept_common_spellings() {
        assert_eq!(parse_answer("y"), Some(ApprovalDecision::AllowOnce));
        assert_eq!(parse_answer("Y\n"), Some(ApprovalDecision::AllowOnce));
        assert_eq!(parse_answer(" a "), Some(ApprovalDecision::AllowAlways));
        assert_eq!(parse_answer("n"), Some(ApprovalDecision::Deny));
        assert_eq!(parse_answer("是"), Some(ApprovalDecision::AllowOnce));
    }

    #[test]
    fn unrecognised_answers_ask_again_instead_of_denying() {
        // Denying on a typo makes the user think they failed to explain.
        assert_eq!(parse_answer("maybe"), None);
        assert_eq!(parse_answer("1"), None);
    }

    #[tokio::test]
    async fn a_dropped_responder_counts_as_denial() {
        // A broken channel is not consent.
        struct DropIt;
        impl Approver for DropIt {
            fn request(&self, req: ApprovalRequest) {
                drop(req);
            }
        }
        assert_eq!(prompt().ask(&DropIt).await, ApprovalDecision::Deny);
    }
}
