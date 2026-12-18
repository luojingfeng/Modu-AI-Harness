//! Subprocess execution: timeouts, process-group cleanup, output truncation.
//!
//! # Why process groups matter
//!
//! `Child::kill()` only kills the direct child. Agents most often run
//! `cargo build`, `npm test`, and other commands that fork on their own —
//! after `sh` is killed, the compiler and test processes become orphans,
//! keep saturating the CPU, and nobody still knows they exist.
//!
//! So every command starts in **its own process group**, and on timeout
//! `kill(-pgid)` reaps the whole group.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use modu_core::TruncationPolicy;

/// One command's cancellation receipt, shared with its Process handle.
#[derive(Debug, Clone, Default)]
pub struct CleanupState {
    record: std::sync::Arc<std::sync::Mutex<CleanupRecord>>,
    failed: std::sync::Arc<tokio::sync::Notify>,
}
#[derive(Debug, Default)]
struct CleanupRecord {
    started: bool,
    finished: bool,
    failure: Option<String>,
}
impl CleanupState {
    fn started(&self) {
        self.record
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .started = true;
    }
    fn finished(&self) {
        self.record
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished = true;
    }
    pub(crate) fn fail(&self, error: impl std::fmt::Display) {
        let mut record = self.record.lock().unwrap_or_else(|e| e.into_inner());
        record
            .failure
            .get_or_insert_with(|| error.to_string().chars().take(512).collect());
        self.failed.notify_one();
    }
    pub fn result(&self) -> Result<(), String> {
        let record = self.record.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(error) = &record.failure {
            Err(format!("cleanup_unverified: {error}"))
        } else if record.started && !record.finished {
            Err("cleanup_unverified: command cleanup did not finish".into())
        } else {
            Ok(())
        }
    }
}

/// Result of one command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    /// Combined stdout + stderr (already truncated).
    pub content: String,
    /// Exit code. `None` when killed by a signal.
    pub exit_code: Option<i32>,
    /// Whether the command was force-killed because it timed out.
    pub timed_out: bool,
    /// Whether the output was truncated.
    pub truncated: bool,
}

impl ExecOutput {
    pub fn is_success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// Default command timeout.
///
/// The looseness is deliberate: builds and tests routinely take minutes.
/// Real protection comes from "timeout kills the whole group", not from a
/// short timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

/// Longest timeout a single command may request.
///
/// This wide because real jobs really do run this long: in the drawing
/// takeoff skill, a single QCAD native extract was measured at **26 min
/// 42 s and still not done**, and a full batch conversion takes tens of
/// minutes. Capping at a few minutes would make those jobs never finish.
///
/// The cap exists only to catch "the model slipped and wrote 999999999",
/// not to constrain ordinary work.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// Read a pipe, **keeping only what the truncation policy can use**.
///
/// # Why read this way
///
/// The old code was `read_to_end` then truncate — to give the model 12 KB,
/// the entire output was first loaded into memory. A command that produced
/// 512 MB was measured to push process RSS to **1 GB** (one doubling during
/// `Vec` growth). Under a "100 concurrent ≤ 1 GB" budget, a single
/// `cat huge.log` can blow the process, and the model only ever sees 12 KB.
///
/// # But we **must not** stop reading at the cap
///
/// Stopping the read closes the pipe's read end, and the child's next write
/// gets SIGPIPE and dies — turning a command that would have finished into
/// a failure. So we read all the way to EOF (the child writes as much as it
/// writes); we just **stop retaining** the middle bytes that would be
/// discarded anyway.
///
/// Retention: fill the head, then switch to a ring buffer for the **tail** —
/// so the "keep both ends" policy still holds under bounded memory.
#[cfg(test)]
async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(
    pipe: Option<&mut R>,
    policy: TruncationPolicy,
) -> Vec<u8> {
    let Some(pipe) = pipe else {
        return Vec::new();
    };
    // **Keep 1 extra byte**. This is deliberate, not a typo.
    //
    // Downstream `TruncationPolicy::apply` uses "content longer than the cap"
    // to decide whether to insert the "omitted N bytes" marker. If we retain
    // exactly the cap, `apply` thinks nothing was cut, the marker vanishes —
    // and the model gets 12 KB without knowing it lost hundreds of MB.
    // **Silent information loss** is far worse than one extra byte.
    //
    // One extra byte is enough for that predicate, and the total is still
    // independent of how much the command produced.
    read_bounded_inner(pipe, policy.head_bytes + policy.tail_bytes + 1).await
}

/// Read to EOF, keeping the first `head` bytes and the last `keep - head` bytes.
#[cfg(test)]
async fn read_bounded_inner<R: tokio::io::AsyncRead + Unpin>(pipe: &mut R, keep: usize) -> Vec<u8> {
    read_bounded_feed(pipe, keep, None, 0).await
}

async fn read_bounded_feed<R: tokio::io::AsyncRead + Unpin>(
    pipe: &mut R,
    keep: usize,
    feed: Option<&crate::output::OutputFeed>,
    stream: usize,
) -> Vec<u8> {
    // Give the extra byte to the head (when `keep` is odd): the truncation
    // policy itself is head-heavy (default 8 KB head + 4 KB tail). Errors
    // sit in the tail, context in the head. The two **exactly** sum to
    // `keep` — one more byte on either side would exceed the budget.
    let head_cap = keep - keep / 2;
    let tail_cap = keep / 2;

    let mut head: Vec<u8> = Vec::with_capacity(head_cap);
    let mut tail: std::collections::VecDeque<u8> =
        std::collections::VecDeque::with_capacity(tail_cap);
    let mut buf = [0u8; 16 * 1024];

    loop {
        let n = match tokio::io::AsyncReadExt::read(pipe, &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let chunk = &buf[..n];
        if let Some(feed) = feed {
            feed.push(stream, chunk);
        }

        // Fill the head first while it still has room
        if head.len() < head_cap {
            let take = (head_cap - head.len()).min(chunk.len());
            head.extend_from_slice(&chunk[..take]);
            if take == chunk.len() {
                continue;
            }
            push_tail(&mut tail, &chunk[take..], tail_cap);
            continue;
        }
        push_tail(&mut tail, chunk, tail_cap);
    }

    let mut out = head;
    out.extend(tail);
    out
}

/// Push a chunk into the ring buffer, dropping from the front when over capacity.
fn push_tail(tail: &mut std::collections::VecDeque<u8>, chunk: &[u8], cap: usize) {
    if chunk.len() >= cap {
        // This chunk itself exceeds capacity: only its last `cap` bytes are worth keeping
        tail.clear();
        tail.extend(&chunk[chunk.len() - cap..]);
        return;
    }
    while tail.len() + chunk.len() > cap {
        tail.pop_front();
    }
    tail.extend(chunk);
}

/// Run a shell command in its own process group.
pub async fn run_shell(
    script: &str,
    cwd: &Path,
    timeout: Duration,
    truncation: TruncationPolicy,
) -> std::io::Result<ExecOutput> {
    run_shell_sandboxed(script, cwd, timeout, truncation, None).await
}

/// Same as [`run_shell`], with an optional OS-level file boundary.
///
/// Sandbox and permission layer are **two different things**: the permission
/// layer decides whether a command should run (and can be bypassed by
/// `sh -c "$(curl x)"`); the sandbox has the kernel restrict what it can
/// touch once running (cannot be bypassed). Production needs both.
pub async fn run_shell_sandboxed(
    script: &str,
    cwd: &Path,
    timeout: Duration,
    truncation: TruncationPolicy,
    sandbox: Option<&crate::sandbox::Sandbox>,
) -> std::io::Result<ExecOutput> {
    run_shell_progress(script, cwd, timeout, truncation, sandbox, None).await
}

pub async fn run_shell_progress(
    script: &str,
    cwd: &Path,
    timeout: Duration,
    truncation: TruncationPolicy,
    sandbox: Option<&crate::sandbox::Sandbox>,
    feed: Option<std::sync::Arc<crate::output::OutputFeed>>,
) -> std::io::Result<ExecOutput> {
    run_shell_progress_tracked(
        script,
        cwd,
        timeout,
        truncation,
        sandbox,
        feed,
        CleanupState::default(),
    )
    .await
}

pub async fn run_shell_progress_tracked(
    script: &str,
    cwd: &Path,
    timeout: Duration,
    truncation: TruncationPolicy,
    sandbox: Option<&crate::sandbox::Sandbox>,
    feed: Option<std::sync::Arc<crate::output::OutputFeed>>,
    state: CleanupState,
) -> std::io::Result<ExecOutput> {
    state.result().map_err(std::io::Error::other)?;
    // Fail before spawning work if even our own identity cannot be collected.
    if let Err(error) = crate::proctree::snapshot_owned(&[std::process::id()]) {
        state.fail(&error);
        return Err(error);
    }
    let plain = vec!["/bin/sh".into(), "-c".into(), script.to_string()];
    let argv = sandbox.map_or_else(|| plain.clone(), |sandbox| sandbox.wrap(&plain));
    let (program, rest) = argv
        .split_first()
        .ok_or_else(|| std::io::Error::other("empty command"))?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(rest)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn()?;
    state.started();
    let pgid = child
        .id()
        .ok_or_else(|| std::io::Error::other("spawned command PID missing"))?;
    let descendants =
        std::sync::Arc::new(std::sync::Mutex::new(crate::proctree::Descendants::new()));
    let mut cleanup = CancelCleanup {
        pgid,
        tracker: None,
        descendants: descendants.clone(),
        state: state.clone(),
        armed: true,
    };
    {
        let mut owned = descendants
            .lock()
            .map_err(|_| std::io::Error::other("process tracker poisoned"))?;
        let snap = crate::proctree::snapshot_owned(&owned.roots(pgid)).map_err(|error| {
            state.fail(format!("initial process collector: {error}"));
            error
        })?;
        owned.record(pgid, &snap);
    }
    let tracker = {
        let descendants = descendants.clone();
        let state = state.clone();
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            loop {
                let interval = if started.elapsed().as_secs() < 10 {
                    500
                } else {
                    5_000
                };
                tokio::time::sleep(Duration::from_millis(interval)).await;
                let Ok(mut owned) = descendants.lock() else {
                    state.fail("process tracker poisoned");
                    break;
                };
                match crate::proctree::snapshot_owned(&owned.roots(pgid)) {
                    Ok(snapshot) => owned.record(pgid, &snapshot),
                    Err(error) => {
                        state.fail(format!("periodic process collector: {error}"));
                        break;
                    }
                }
            }
        })
    };
    cleanup.tracker = Some(tracker.abort_handle());
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let keep = truncation.head_bytes + truncation.tail_bytes + 1;
    let read_stdout = async {
        match stdout_pipe.as_mut() {
            Some(pipe) => read_bounded_feed(pipe, keep, feed.as_deref(), 0).await,
            None => Vec::new(),
        }
    };
    let read_stderr = async {
        match stderr_pipe.as_mut() {
            Some(pipe) => read_bounded_feed(pipe, keep, feed.as_deref(), 1).await,
            None => Vec::new(),
        }
    };
    let mut timed_out = false;
    let status = tokio::select! {
        (out, err, status) = async { tokio::join!(read_stdout, read_stderr, child.wait()) } => Some((out, err, status?)),
        _ = tokio::time::sleep(timeout) => { timed_out = true; cleanup.finish(); let _ = child.start_kill(); let _ = tokio::time::timeout(Duration::from_millis(250), child.wait()).await; None },
        _ = state.failed.notified() => { cleanup.finish(); let _ = child.start_kill(); let _ = tokio::time::timeout(Duration::from_millis(250), child.wait()).await; return Err(std::io::Error::other(state.result().unwrap_err())); },
    };
    tracker.abort();
    cleanup.finish();
    state.result().map_err(std::io::Error::other)?;
    let (raw_out, raw_err, exit_code) = match status {
        Some((out, err, status)) => (out, err, status.code()),
        None => (Vec::new(), Vec::new(), None),
    };
    let combined = combine_output(&raw_out, &raw_err, timed_out);
    let (content, truncated) = truncation.apply(&combined);
    Ok(ExecOutput {
        content,
        exit_code,
        timed_out,
        truncated,
    })
}

struct CancelCleanup {
    pgid: u32,
    tracker: Option<tokio::task::AbortHandle>,
    descendants: std::sync::Arc<std::sync::Mutex<crate::proctree::Descendants>>,
    state: CleanupState,
    armed: bool,
}
impl CancelCleanup {
    fn finish(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        if let Some(tracker) = &self.tracker {
            tracker.abort();
        }
        let mut owned = match self.descendants.lock() {
            Ok(owned) => owned,
            Err(_) => {
                self.state.fail("process tracker poisoned during cleanup");
                return;
            }
        };
        match crate::proctree::snapshot_owned(&owned.roots(self.pgid)) {
            Ok(snapshot) => owned.record(self.pgid, &snapshot),
            Err(error) => self
                .state
                .fail(format!("cleanup process collector: {error}")),
        }
        let identities = owned.identities();
        drop(owned);
        // Only signal this group while its leader still has the captured identity.
        if let Some(expected) = identities.iter().find(|identity| identity.pid == self.pgid) {
            match crate::proctree::identity(self.pgid) {
                Ok(Some(current)) if current == *expected => {
                    if let Err(error) = kill_process_group(self.pgid) {
                        self.state.fail(error);
                    }
                }
                Ok(_) => {}
                Err(error) => self.state.fail(format!("group identity unknown: {error}")),
            }
        }
        if let Err(error) = crate::proctree::freeze_and_kill(&identities) {
            self.state.fail(format!("owned process cleanup: {error}"));
        }
        let until = std::time::Instant::now() + Duration::from_millis(250);
        loop {
            let mut alive = false;
            for expected in &identities {
                match crate::proctree::identity(expected.pid) {
                    Ok(Some(current)) if current == *expected => alive = true,
                    Ok(_) => {}
                    Err(error) => self
                        .state
                        .fail(format!("post-cleanup identity unknown: {error}")),
                }
            }
            if !alive {
                break;
            }
            if std::time::Instant::now() >= until {
                self.state.fail("owned process still alive after cleanup");
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.state.finished();
    }
}
impl Drop for CancelCleanup {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(unix)]
fn kill_process_group(pgid: u32) -> std::io::Result<()> {
    if pgid == 0 {
        return Err(std::io::Error::other("invalid owned process group"));
    }
    if unsafe { libc::kill(-(pgid as i32), libc::SIGKILL) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(error)
    }
}
#[cfg(not(unix))]
fn kill_process_group(_pgid: u32) -> std::io::Result<()> {
    Err(std::io::Error::other("process cleanup unsupported"))
}

/// Combine stdout and stderr, omitting an extra separator on an empty side.
fn combine_output(stdout: &[u8], stderr: &[u8], timed_out: bool) -> String {
    let out = String::from_utf8_lossy(stdout);
    let err = String::from_utf8_lossy(stderr);

    let mut s = String::with_capacity(out.len() + err.len() + 64);
    if timed_out {
        s.push_str("[command timed out, killed]\n");
    }
    if !out.is_empty() {
        s.push_str(&out);
    }
    if !err.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            s.push('\n');
        }
        s.push_str("[stderr]\n");
        s.push_str(&err);
    }
    if s.is_empty() {
        s.push_str("[no output]");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cwd() -> &'static Path {
        Path::new("/tmp")
    }

    async fn run(script: &str) -> ExecOutput {
        run_shell(
            script,
            cwd(),
            Duration::from_secs(10),
            TruncationPolicy::default(),
        )
        .await
        .expect("execution failed")
    }

    #[tokio::test]
    async fn captures_stdout() {
        let r = run("echo hello").await;
        assert_eq!(r.exit_code, Some(0));
        assert!(r.content.contains("hello"));
        assert!(r.is_success());
    }

    #[tokio::test]
    async fn captures_nonzero_exit_code() {
        let r = run("exit 3").await;
        assert_eq!(r.exit_code, Some(3));
        assert!(!r.is_success());
    }

    #[tokio::test]
    async fn captures_stderr_with_marker() {
        let r = run("echo oops >&2").await;
        assert!(r.content.contains("[stderr]"));
        assert!(r.content.contains("oops"));
    }

    /// No matter how much the child produces, retained bytes must stay within `keep`.
    ///
    /// This is a **structural** assertion, not a memory assertion: memory
    /// numbers cannot be measured reliably inside the test harness (the
    /// process-wide allocator is polluted by other tests running in
    /// parallel; I tried, and the reading could differ by 2×), whereas
    /// "how many bytes we hold after the read" is a definite number.
    #[tokio::test]
    async fn reading_never_retains_more_than_the_keep_budget() {
        for size in [0usize, 10, 1000, 4096, 100_000, 5 * 1024 * 1024] {
            let data = vec![b'x'; size];
            let mut src: &[u8] = &data;
            let kept = read_bounded_inner(&mut src, 1000).await;
            assert!(
                kept.len() <= 1000,
                "input {size} bytes, retained {} bytes — cap is 1000",
                kept.len()
            );
            assert_eq!(
                kept.len(),
                size.min(1000),
                "wrong retained amount for input of {size} bytes"
            );
        }
    }

    /// Exercise the **full entry point** (including the `+1` budget conversion),
    /// not just the inner function.
    ///
    /// Division of labour with the test above: that one pins "bounded reading
    /// itself is correct"; this one pins "it is actually wired up". The first
    /// version only tested the inner function, so a mutant that switched the
    /// entry point back to `read_to_end` still passed — the guard did not
    /// cover the wiring, which is the same as no guard.
    #[tokio::test]
    async fn the_entry_point_also_keeps_the_read_bounded() {
        let policy = TruncationPolicy {
            head_bytes: 50,
            tail_bytes: 50,
        };
        let data = vec![b'x'; 100_000];
        let mut src: &[u8] = &data;

        let kept = read_bounded(Some(&mut src), policy).await;
        assert!(
            kept.len() <= policy.head_bytes + policy.tail_bytes + 1,
            "entry point returned {} bytes, budget is {} — the buffer is not wired up",
            kept.len(),
            policy.head_bytes + policy.tail_bytes + 1
        );
    }

    /// The reader must leave 1 extra byte, or the "truncated" marker vanishes.
    ///
    /// Downstream `apply` uses "content longer than the cap" to decide
    /// whether to insert the omission marker. If the reader retains exactly
    /// the cap, `apply` thinks nothing was cut — the model gets a short
    /// slice without knowing it lost almost everything. **Silent information
    /// loss**.
    #[tokio::test]
    async fn the_reader_leaves_room_for_the_truncation_marker() {
        let policy = TruncationPolicy {
            head_bytes: 100,
            tail_bytes: 100,
        };
        let data = vec![b'x'; 10_000];
        let mut src: &[u8] = &data;
        let kept = read_bounded(Some(&mut src), policy).await;

        let (content, truncated) = policy.apply(&String::from_utf8_lossy(&kept));
        assert!(
            truncated,
            "the reader truncated content to exactly the cap, so downstream cannot see that it was cut"
        );
        assert!(content.contains("omitted"), "omission marker is missing");
    }

    /// What is retained must be **both ends**, not the head only.
    ///
    /// Errors almost always sit in the tail; keeping only the head throws
    /// away the most useful part — that is why `TruncationPolicy` exists,
    /// and bounded reading must not lose it.
    #[tokio::test]
    async fn the_retained_bytes_are_the_head_and_the_tail() {
        // Three recognizable segments: head A, discarded middle B, tail C
        let mut data = vec![b'A'; 1000];
        data.extend(vec![b'B'; 100_000]);
        data.extend(vec![b'C'; 1000]);
        let mut src: &[u8] = &data;

        let kept = read_bounded_inner(&mut src, 1000).await;
        assert_eq!(kept.len(), 1000);
        assert!(kept[..400].iter().all(|&b| b == b'A'), "head was lost");
        assert!(kept[600..].iter().all(|&b| b == b'C'), "tail was lost");
        assert!(
            !kept.contains(&b'B'),
            "the middle that should have been dropped was kept"
        );
    }

    /// Input under the budget must pass through unchanged.
    #[tokio::test]
    async fn output_within_the_budget_is_untouched() {
        let data = b"hello world".to_vec();
        let mut src: &[u8] = &data;
        assert_eq!(read_bounded_inner(&mut src, 1000).await, data);
    }

    /// A single chunk that itself exceeds capacity must not blow the ring.
    #[tokio::test]
    async fn a_single_oversized_chunk_cannot_overflow_the_ring() {
        let mut tail = std::collections::VecDeque::new();
        push_tail(&mut tail, &vec![b'z'; 10_000], 100);
        assert_eq!(tail.len(), 100);
        assert!(tail.iter().all(|&b| b == b'z'));
    }

    #[tokio::test]
    async fn empty_output_is_labelled_not_blank() {
        // Empty output and "the tool never ran" must be distinguishable
        let r = run("true").await;
        assert_eq!(r.content, "[no output]");
    }

    #[tokio::test]
    async fn large_output_is_truncated_with_both_ends_kept() {
        let policy = TruncationPolicy {
            head_bytes: 100,
            tail_bytes: 100,
        };
        let r = run_shell(
            "printf 'A%.0s' $(seq 1 5000); printf 'TAILMARK'",
            cwd(),
            Duration::from_secs(10),
            policy,
        )
        .await
        .unwrap();
        assert!(r.truncated);
        assert!(r.content.starts_with("AAAA"));
        assert!(
            r.content.contains("TAILMARK"),
            "tail must be kept — errors sit in the tail"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn cancel_in_sandbox_releases_setsid_private_resource() {
        if std::env::var_os("MODU_CANCEL_TEST_SANDBOX_CHILD").is_none() {
            let tmp = std::env::var_os("TMPDIR").expect("explicit external test TMPDIR");
            let output = std::process::Command::new("/usr/bin/sandbox-exec")
                .args(["-p", "(version 1)\n(allow default)\n"])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "exec::tests::cancel_in_sandbox_releases_setsid_private_resource",
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &tmp)
                .env("TMPDIR", &tmp)
                .env("MODU_CANCEL_TEST_SANDBOX_CHILD", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "sandbox cancellation failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use std::os::fd::AsRawFd;
        fn released(path: &std::path::Path) -> bool {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                return true;
            }
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EWOULDBLOCK)
            );
            false
        }
        fn quote(text: &str) -> String {
            format!("'{}'", text.replace('\'', "'\\''"))
        }
        let root = std::env::temp_dir().join(format!(
            "cancel-private-fd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let code = "import os,sys,time,fcntl,pathlib\nos.setsid()\nf=open(sys.argv[1],'xb')\nfcntl.flock(f,fcntl.LOCK_EX)\npathlib.Path(sys.argv[2]).write_text(str(os.getpid()))\nend=time.monotonic()+4\nwhile time.monotonic()<end:\n f.write(b'x');f.flush();time.sleep(.05)\n";
        let python = "/opt/homebrew/bin/python3";
        let control_lease = root.join("unrelated.lease");
        let control_ready = root.join("unrelated.ready");
        let mut control = std::process::Command::new(python)
            .args(["-I", "-S", "-c", code])
            .arg(&control_lease)
            .arg(&control_ready)
            .spawn()
            .unwrap();
        let target_lease = root.join("target.lease");
        let target_ready = root.join("target.ready");
        let script = format!(
            "{} -I -S -c {} {} {} & wait",
            quote(python),
            quote(code),
            quote(target_lease.to_str().unwrap()),
            quote(target_ready.to_str().unwrap())
        );
        let command_root = root.clone();
        let task = tokio::spawn(async move {
            run_shell(
                &script,
                &command_root,
                Duration::from_secs(5),
                TruncationPolicy::default(),
            )
            .await
        });
        for _ in 0..70 {
            if target_ready.exists() && control_ready.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let started = target_ready.exists() && control_ready.exists();
        let held_before = started && !released(&target_lease) && !released(&control_lease);
        task.abort();
        let _ = task.await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let target_released = started && released(&target_lease);
        let unrelated_protected =
            control.try_wait().unwrap().is_none() && !released(&control_lease);
        let _ = control.kill();
        let _ = control.wait();
        // A failed regression must not leave its intentionally escaped child behind.
        if !target_released {
            tokio::time::sleep(Duration::from_millis(4100)).await;
        }
        assert!(
            started && held_before,
            "fixture did not actually acquire its private resource FD"
        );
        assert!(
            unrelated_protected,
            "same-name unrelated process was affected"
        );
        assert!(
            target_released,
            "cancel returned while setsid child still held its private resource FD"
        );
    }

    #[tokio::test]
    async fn v047_collector_preflight_failure_never_spawns_work() {
        let root = std::env::temp_dir().join(format!("collector-preflight-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let state = CleanupState::default();
        state.fail("injected collector capability unavailable");
        let result = run_shell_progress_tracked(
            "touch must-not-start",
            &root,
            Duration::from_secs(1),
            TruncationPolicy::default(),
            None,
            None,
            state,
        )
        .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("cleanup_unverified")
        );
        assert!(!root.join("must-not-start").exists());
    }

    #[tokio::test]
    async fn v047_periodic_collector_failure_stops_work_and_is_error() {
        let root = std::env::temp_dir().join(format!(
            "collector-error-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let state = CleanupState::default();
        let owner_state = state.clone();
        let command_root = root.clone();
        let task = tokio::spawn(async move {
            run_shell_progress_tracked(
                "printf ready > started; sleep 3; touch too-late",
                &command_root,
                Duration::from_secs(4),
                TruncationPolicy::default(),
                None,
                None,
                owner_state,
            )
            .await
        });
        for _ in 0..70 {
            if root.join("started").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(root.join("started").exists(), "command must actually start");
        state.fail("injected collector query EPERM");
        let result = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("cleanup_unverified")
        );
        assert!(!root.join("too-late").exists());
        assert!(
            state.result().is_err(),
            "later cleanup must not erase a collector failure"
        );
    }

    #[tokio::test]
    async fn cancelling_the_future_kills_background_descendants() {
        let marker = format!("/tmp/modu_cancel_test_{}", std::process::id());
        let _ = std::fs::remove_file(&marker);
        let script =
            format!("(for n in 1 2 3 4 5 6 7 8 9 10; do touch {marker}; sleep 0.1; done) & wait");
        let task = tokio::spawn(async move {
            run_shell(
                &script,
                cwd(),
                Duration::from_secs(30),
                TruncationPolicy::default(),
            )
            .await
        });
        for _ in 0..100 {
            if marker_exists(&marker) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            marker_exists(&marker),
            "child must start before cancellation"
        );
        task.abort();
        let _ = task.await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = std::fs::remove_file(&marker);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let still_running = marker_exists(&marker);
        let _ = std::fs::remove_file(&marker);
        assert!(
            !still_running,
            "cancelled task left a background child running"
        );
    }

    #[tokio::test]
    async fn timeout_kills_the_command() {
        let r = run_shell(
            "sleep 30",
            cwd(),
            Duration::from_millis(200),
            TruncationPolicy::default(),
        )
        .await
        .unwrap();
        assert!(r.timed_out, "should report timeout");
        assert!(r.content.contains("timed out"));
    }

    #[tokio::test]
    async fn timeout_kills_the_whole_process_group_not_just_the_shell() {
        // The core guarantee of this module: background children must be
        // reaped too, or they become orphans that keep using CPU.
        let marker = format!("/tmp/modu_orphan_test_{}", std::process::id());
        let _ = std::fs::remove_file(&marker);

        // sh starts a background child that touches a marker file every
        // second, then the parent shell sleeps a long time
        let script = format!("(while true; do touch {marker}; sleep 0.2; done) & sleep 30");
        let r = run_shell(
            &script,
            cwd(),
            Duration::from_millis(400),
            TruncationPolicy::default(),
        )
        .await
        .unwrap();
        assert!(r.timed_out);

        // Give the killed process a moment to exit, then clear the marker
        // and watch whether it is recreated
        tokio::time::sleep(Duration::from_millis(700)).await;
        let _ = std::fs::remove_file(&marker);
        tokio::time::sleep(Duration::from_millis(700)).await;

        let still_running = marker_exists(&marker);
        let _ = std::fs::remove_file(&marker);
        assert!(
            !still_running,
            "process group was not cleaned up: the background child is still running (orphan)"
        );
    }

    #[tokio::test]
    async fn timeout_also_reaps_a_child_that_escaped_the_process_group() {
        // `setsid` lets a grandchild start its own session, after which
        // process-group signals cannot reach it. The drawing takeoff skill's
        // ODA / QCAD do this — relying on kill(-pgid) alone leaves orphans
        // holding memory and commercial licenses.
        //
        // macOS has no setsid(1) (that is util-linux), so we use Python's
        // os.setsid(). **Must not** use a `setsid` command: it would be
        // command-not-found, the orphan would never be created, and the
        // test would pass in a vacuum — which is how the previous version
        // was written wrong.
        if std::process::Command::new("python3")
            .arg("-c")
            .arg("import os; os.setsid()")
            .output()
            .is_err()
        {
            return; // skip without python3; do not pretend we tested
        }

        let marker = format!("/tmp/modu_setsid_test_{}", std::process::id());
        let _ = std::fs::remove_file(&marker);

        let script = format!(
            "python3 -c \"import os,time,pathlib\nos.setsid()\np=pathlib.Path('{marker}')\nwhile True:\n    p.touch()\n    time.sleep(0.2)\" & sleep 30"
        );
        let r = run_shell(
            &script,
            cwd(),
            Duration::from_millis(1500),
            TruncationPolicy::default(),
        )
        .await
        .unwrap();
        assert!(r.timed_out);

        // Confirm the orphan **actually** ran: otherwise this test degenerates into a vacuum pass
        assert!(
            marker_exists(&marker),
            "the orphan never started, so this test measures nothing (script output: {})",
            r.content
        );

        tokio::time::sleep(Duration::from_millis(800)).await;
        let _ = std::fs::remove_file(&marker);
        tokio::time::sleep(Duration::from_millis(800)).await;

        let still_running = marker_exists(&marker);
        let _ = std::fs::remove_file(&marker);
        assert!(
            !still_running,
            "child that left the process group was not reaped: orphan still running"
        );
    }

    fn marker_exists(p: &str) -> bool {
        std::path::Path::new(p).exists()
    }

    #[tokio::test]
    async fn working_directory_is_respected() {
        let r = run("pwd").await;
        // On macOS /tmp is a symlink to /private/tmp
        assert!(r.content.contains("tmp"), "actual output: {}", r.content);
    }

    #[tokio::test]
    async fn stdin_is_closed_so_commands_cannot_hang_waiting_for_input() {
        // If stdin is inherited from the terminal, commands like `cat` hang forever
        let r = run_shell(
            "cat",
            cwd(),
            Duration::from_secs(2),
            TruncationPolicy::default(),
        )
        .await
        .unwrap();
        assert!(
            !r.timed_out,
            "stdin should already be closed, so cat should return immediately"
        );
    }

    #[tokio::test]
    async fn unicode_output_survives() {
        let r = run("echo '中文 🎯 内容'").await;
        assert!(r.content.contains("中文 🎯 内容"));
    }
}
