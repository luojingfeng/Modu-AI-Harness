//! Process-tree reaping after a command times out.
//!
//! # Why `kill(-pgid)` is not enough
//!
//! On timeout we kill the **process group**. Descendants can call `setsid`
//! and start their own session, leaving the original group, so a group
//! signal no longer reaches them. This is not theoretical: the drawing
//! takeoff skill's ODA File Converter and QCAD both do this, and the
//! leftover orphans keep holding memory and commercial licenses.
//!
//! # Two rules
//!
//! 1. **Kill by PID + start time, never by name.** Matching by name would
//!    also kill unrelated processes of the same name on the same machine —
//!    for example someone else's in-flight build. Start time is required:
//!    PIDs are reused, and matching the number alone is a bet that it has
//!    not been.
//! 2. **Freeze, then kill.** Killing the parent while a child is in the
//!    middle of fork leaves a new batch behind. `SIGSTOP` every process
//!    first, then `SIGKILL` each one.

use std::collections::HashMap;

/// Identity of a process: PID **plus** its start time.
///
/// Both are required. PID alone will kill an innocent process after reuse —
/// which is worse than a miss, because a miss only wastes resources, while
/// a wrong kill destroys someone else's work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub pid: u32,
    /// Start time. Format differs by platform; it only needs to be
    /// **comparable on the same machine**.
    pub started: String,
}

/// A system snapshot: PID → (parent PID, start time).
pub type Snapshot = HashMap<u32, (u32, String)>;

/// Capture readable identities. Protected unrelated macOS PIDs are not a claim of full visibility.
pub fn snapshot() -> std::io::Result<Snapshot> {
    #[cfg(target_os = "macos")]
    {
        let mut rows = Snapshot::new();
        for pid in mac_pids(1, 0)? {
            // PROC_ALL_PIDS, SDK sys/proc_info.h.
            if let Ok(Some(row)) = process_row(pid) {
                rows.insert(pid, row);
            }
        }
        if !rows.contains_key(&std::process::id()) {
            return Err(std::io::Error::other(
                "process collector cannot observe self",
            ));
        }
        Ok(rows)
    }
    #[cfg(not(target_os = "macos"))]
    {
        platform_snapshot()
    }
}

/// Collect only owned roots and their children; an unreadable owned PID is an error.
/// This avoids confusing protected unrelated macOS processes with a missing child.
pub fn snapshot_owned(roots: &[u32]) -> std::io::Result<Snapshot> {
    #[cfg(target_os = "macos")]
    {
        let mut rows = Snapshot::new();
        let mut seen = std::collections::HashSet::new();
        let mut pending = roots.to_vec();
        while let Some(pid) = pending.pop() {
            if !seen.insert(pid) {
                continue;
            }
            if seen.len() > 65_536 {
                return Err(std::io::Error::other("owned process limit"));
            }
            if let Some(row) = process_row(pid)? {
                rows.insert(pid, row);
                pending.extend(mac_pids(6, pid)?); // PROC_PPID_ONLY, SDK sys/proc_info.h.
            }
        }
        Ok(rows)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let rows = platform_snapshot()?;
        for pid in roots {
            let _ = process_row(*pid)?;
        }
        Ok(rows)
    }
}

#[cfg(target_os = "macos")]
fn mac_pids(kind: u32, value: u32) -> std::io::Result<Vec<u32>> {
    let mut capacity = 1024;
    loop {
        let mut pids = vec![0i32; capacity];
        let bytes = pids.len() * std::mem::size_of::<i32>();
        // libproc reports bytes and returns zero with errno on failure.
        let n = unsafe {
            *libc::__error() = 0;
            libc::proc_listpids(kind, value, pids.as_mut_ptr().cast(), bytes as i32)
        };
        let error = std::io::Error::last_os_error();
        if n < 0 || (n == 0 && error.raw_os_error().unwrap_or(0) != 0) {
            return Err(error);
        }
        if n as usize > bytes || n % 4 != 0 {
            return Err(std::io::Error::other("invalid libproc PID byte count"));
        }
        if n as usize == bytes {
            if capacity >= 65_536 {
                return Err(std::io::Error::other("libproc PID list truncated"));
            }
            capacity *= 2;
            continue;
        }
        pids.truncate(n as usize / 4);
        return Ok(pids
            .into_iter()
            .filter(|pid| *pid > 0)
            .map(|pid| pid as u32)
            .collect());
    }
}

#[cfg(target_os = "macos")]
fn process_row(pid: u32) -> std::io::Result<Option<(u32, String)>> {
    if pid > i32::MAX as u32 {
        return Err(std::io::Error::other("invalid process PID"));
    }
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let bytes = std::mem::size_of::<libc::proc_bsdinfo>();
    let n = unsafe {
        *libc::__error() = 0;
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            bytes as i32,
        )
    };
    if n == 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH)
            || (error.raw_os_error() == Some(libc::EPERM) && is_unowned_or_exited(pid))
        {
            return Ok(None);
        }
        return Err(error);
    }
    if n != bytes as i32 {
        return Err(std::io::Error::other("short libproc BSD identity"));
    }
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid || info.pbi_start_tvusec >= 1_000_000 {
        return Err(std::io::Error::other("invalid libproc BSD identity"));
    }
    if info.pbi_status == libc::SZOMB {
        return Ok(None);
    } // Exited, no live resource FDs.
    Ok(Some((
        info.pbi_ppid,
        format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec),
    )))
}

#[cfg(target_os = "macos")]
fn is_unowned_or_exited(pid: u32) -> bool {
    let mut short = std::mem::MaybeUninit::<libc::proc_bsdshortinfo>::zeroed();
    let bytes = std::mem::size_of::<libc::proc_bsdshortinfo>();
    let n = unsafe {
        *libc::__error() = 0;
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            short.as_mut_ptr().cast(),
            bytes as i32,
        )
    };
    if n == 0 {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    }
    if n != bytes as i32 {
        return false;
    }
    let short = unsafe { short.assume_init() };
    if short.pbsi_pid != pid {
        return false;
    }
    if short.pbsi_status == libc::SZOMB {
        return true;
    }
    short.pbsi_uid != unsafe { libc::geteuid() }
}

#[cfg(target_os = "linux")]
fn process_row(pid: u32) -> std::io::Result<Option<(u32, String)>> {
    let text = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let rest = text
        .rsplit_once(')')
        .ok_or_else(|| std::io::Error::other("invalid proc stat"))?
        .1;
    let fields: Vec<_> = rest.split_whitespace().collect();
    if fields.first() == Some(&"Z") {
        return Ok(None);
    }
    let ppid = fields
        .get(1)
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| std::io::Error::other("invalid proc parent"))?;
    let started = fields
        .get(19)
        .ok_or_else(|| std::io::Error::other("invalid proc start"))?;
    Ok(Some((ppid, (*started).into())))
}

#[cfg(target_os = "linux")]
fn platform_snapshot() -> std::io::Result<Snapshot> {
    let mut rows = Snapshot::new();
    for entry in std::fs::read_dir("/proc")?.flatten() {
        if let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok())
            && let Ok(Some(row)) = process_row(pid)
        {
            rows.insert(pid, row);
        }
    }
    Ok(rows)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn platform_snapshot() -> std::io::Result<Snapshot> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,lstart="])
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other("ps process collector failed"));
    }
    let rows = parse_ps(&String::from_utf8_lossy(&output.stdout));
    if rows.is_empty() {
        return Err(std::io::Error::other("empty ps process collector"));
    }
    Ok(rows)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_row(pid: u32) -> std::io::Result<Option<(u32, String)>> {
    Ok(platform_snapshot()?.get(&pid).cloned())
}

#[cfg(any(test, not(any(target_os = "macos", target_os = "linux"))))]
fn parse_ps(text: &str) -> Snapshot {
    let mut out = Snapshot::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (
            parts.next().and_then(|v| v.parse::<u32>().ok()),
            parts.next().and_then(|v| v.parse::<u32>().ok()),
        ) else {
            continue;
        };
        let started: Vec<_> = parts.collect();
        if !started.is_empty() {
            out.insert(pid, (ppid, started.join(" ")));
        }
    }
    out
}

pub fn identity(pid: u32) -> std::io::Result<Option<Identity>> {
    Ok(process_row(pid)?.map(|(_, started)| Identity { pid, started }))
}

/// Track every descendant of a process.
///
/// Used with [`snapshot`]: external tools `setsid` out of the process group,
/// but the **parent/child link does not disappear**, so walking ppid still
/// finds them.
#[derive(Debug, Default)]
pub struct Descendants {
    known: HashMap<u32, String>,
}

impl Descendants {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bring `root` and all of its current descendants into tracking.
    pub fn record(&mut self, root: u32, snap: &Snapshot) {
        if let Some((_, started)) = snap.get(&root) {
            self.known.entry(root).or_insert_with(|| started.clone());
        }
        // Expand until no new processes appear: the tree can be deep
        // (shell → python → qcad → …)
        loop {
            let parents: Vec<u32> = self
                .known
                .iter()
                .filter(|(pid, started)| snap.get(pid).is_some_and(|(_, s)| s == *started))
                .map(|(pid, _)| *pid)
                .collect();
            let mut added = false;
            for (pid, (ppid, started)) in snap {
                if parents.contains(ppid) && !self.known.contains_key(pid) {
                    self.known.insert(*pid, started.clone());
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
    }

    /// PIDs that are still alive and whose identity has not changed.
    pub fn live(&self, snap: &Snapshot) -> Vec<u32> {
        self.known
            .iter()
            .filter(|(pid, started)| snap.get(pid).is_some_and(|(_, s)| s == *started))
            .map(|(pid, _)| *pid)
            .collect()
    }

    pub fn roots(&self, root: u32) -> Vec<u32> {
        let mut roots: Vec<_> = self.known.keys().copied().collect();
        roots.push(root);
        roots.sort_unstable();
        roots.dedup();
        roots
    }

    pub fn identities(&self) -> Vec<Identity> {
        self.known
            .iter()
            .map(|(pid, started)| Identity {
                pid: *pid,
                started: started.clone(),
            })
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.known.is_empty()
    }
}

/// Freeze and then kill the given processes.
///
/// The order is deliberate: **SIGSTOP all, then SIGKILL all**. A frozen
/// process cannot fork, so no new descendants appear after this step.
/// Doing it the other way around leaves stragglers if a process forks
/// mid-kill.
#[cfg(unix)]
pub fn freeze_and_kill(identities: &[Identity]) -> std::io::Result<()> {
    let mut stopped = Vec::new();
    let mut failure = None;
    for expected in identities {
        match identity(expected.pid) {
            Ok(Some(current)) if current == *expected => {
                if unsafe { libc::kill(expected.pid as i32, libc::SIGSTOP) } == 0 {
                    stopped.push(expected);
                } else {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::ESRCH) {
                        failure = Some(error);
                    }
                }
            }
            Ok(_) => {} // Gone or reused; never signal the replacement.
            Err(error) => {
                failure = Some(error);
            }
        }
    }
    for expected in stopped {
        if unsafe { libc::kill(expected.pid as i32, libc::SIGKILL) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                failure = Some(error);
            }
        }
    }
    if let Some(error) = failure {
        Err(error)
    } else {
        Ok(())
    }
}

#[cfg(not(unix))]
pub fn freeze_and_kill(_identities: &[Identity]) -> std::io::Result<()> {
    Err(std::io::Error::other("process cleanup unsupported"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn snapshot_in_sandbox_tracks_self() {
        if std::env::var_os("MODU_PROC_TEST_SANDBOX_CHILD").is_some() {
            let snap = snapshot().expect("process collector capability");
            assert!(
                snap.contains_key(&std::process::id()),
                "collector did not observe its own identity inside sandbox"
            );
            return;
        }
        let tmp = std::env::var_os("TMPDIR").expect("explicit external test TMPDIR");
        let output = std::process::Command::new("/usr/bin/sandbox-exec")
            .args(["-p", "(version 1)\n(allow default)\n"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "proctree::tests::snapshot_in_sandbox_tracks_self",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &tmp)
            .env("TMPDIR", &tmp)
            .env("MODU_PROC_TEST_SANDBOX_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "sandbox collector failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn ps_output_is_parsed_with_its_spaces_intact() {
        // lstart contains multiple spaces; splitting on whitespace naively would shatter the date
        let text = "\
  1     0 Mon Jan  1 00:00:00 2024
  42    1 Tue Feb 13 09:15:30 2024
";
        let snap = parse_ps(text);
        assert_eq!(
            snap.get(&1),
            Some(&(0, "Mon Jan 1 00:00:00 2024".to_string()))
        );
        assert_eq!(
            snap.get(&42),
            Some(&(1, "Tue Feb 13 09:15:30 2024".to_string()))
        );
    }

    #[test]
    fn malformed_ps_lines_are_skipped_not_panicking() {
        let snap = parse_ps("garbage\n\n  7  1\n1 2 NotADate\n");
        // Only the last line has a complete pid/ppid/start-time
        assert_eq!(snap.len(), 1);
        assert!(snap.contains_key(&1));
    }

    #[test]
    fn descendants_are_found_through_several_levels() {
        // A deep chain like shell → python → qcad must be found in full
        let mut snap = Snapshot::new();
        snap.insert(10, (1, "t".into()));
        snap.insert(11, (10, "t".into()));
        snap.insert(12, (11, "t".into()));
        snap.insert(99, (1, "t".into())); // unrelated process

        let mut d = Descendants::new();
        d.record(10, &snap);
        let mut live = d.live(&snap);
        live.sort();
        assert_eq!(live, vec![10, 11, 12]);
        assert!(!live.contains(&99), "must not involve unrelated processes");
    }

    #[test]
    fn a_recycled_pid_is_not_treated_as_ours() {
        // The thing this whole module exists to prevent: killing an innocent
        // process after PID reuse. Worse than a miss — a miss only wastes
        // resources; a wrong kill destroys someone else's work
        let mut before = Snapshot::new();
        before.insert(10, (1, "started Monday".into()));
        let mut d = Descendants::new();
        d.record(10, &before);

        let mut after = Snapshot::new();
        after.insert(10, (1, "started Tuesday".into())); // same PID, different process
        assert!(
            d.live(&after).is_empty(),
            "a changed identity must not be claimed"
        );
    }

    #[test]
    fn a_dead_process_is_not_reported_as_live() {
        let mut snap = Snapshot::new();
        snap.insert(10, (1, "t".into()));
        snap.insert(11, (10, "t".into()));
        let mut d = Descendants::new();
        d.record(10, &snap);

        snap.remove(&11);
        assert_eq!(d.live(&snap), vec![10]);
    }

    #[test]
    fn recording_an_unknown_root_is_harmless() {
        let mut d = Descendants::new();
        d.record(12345, &Snapshot::new());
        assert!(d.is_empty());
    }

    #[test]
    fn v047_recording_recycled_root_never_adopts_replacement_children() {
        let mut before = Snapshot::new();
        before.insert(10, (1, "old-microsecond".into()));
        let mut owned = Descendants::new();
        owned.record(10, &before);
        let mut after = Snapshot::new();
        after.insert(10, (1, "new-microsecond".into()));
        after.insert(99, (10, "unrelated".into()));
        owned.record(10, &after);
        assert!(owned.live(&after).is_empty());
        assert_eq!(
            owned.identities(),
            vec![Identity {
                pid: 10,
                started: "old-microsecond".into()
            }]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn v047_libproc_layout_identity_and_query_failure() {
        assert_eq!(std::mem::size_of::<libc::proc_bsdinfo>(), 136);
        assert_eq!(
            std::mem::offset_of!(libc::proc_bsdinfo, pbi_start_tvsec),
            120
        );
        let first = identity(std::process::id()).unwrap().unwrap();
        let second = identity(std::process::id()).unwrap().unwrap();
        assert_eq!(first, second);
        assert_eq!(first.started.split('.').next_back().unwrap().len(), 6);
        assert!(
            snapshot_owned(&[u32::MAX]).is_err(),
            "query failure must not be an empty successful snapshot"
        );
        assert!(
            freeze_and_kill(&[Identity {
                pid: u32::MAX,
                started: "unknown".into()
            }])
            .is_err()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn v048_elevated_or_other_user_pid_is_skipped_not_collector_error() {
        assert_eq!(std::mem::size_of::<libc::proc_bsdshortinfo>(), 64);
        if unsafe { libc::geteuid() } != 0 {
            assert!(identity(1).unwrap().is_none());
            let snap = snapshot_owned(&[std::process::id(), 1]).unwrap();
            assert!(snap.contains_key(&std::process::id()));
            assert!(!snap.contains_key(&1));
        }
        assert!(snapshot_owned(&[u32::MAX]).is_err());
    }

    #[test]
    fn a_real_snapshot_contains_this_process() {
        // The snapshot must include ourselves, or every downstream path is vacuous
        let snap = snapshot().expect("process collector capability");
        assert!(snap.contains_key(&std::process::id()));
    }
}
