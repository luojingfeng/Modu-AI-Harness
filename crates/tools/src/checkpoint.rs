//! Snapshots taken before a file is changed, so every agent write can be undone.
//!
//! # Why this must exist
//!
//! `Write` **overwrites the whole file**, `Edit` changes a matching span —
//! both are irreversible. They now run unattended (overnight batches,
//! drawing takeoff for hours) with nobody watching. One confused write is
//! enough to destroy uncommitted work, and the model's next turn may keep
//! editing from the destroyed contents.
//!
//! `git` can save committed content, but not three other things:
//!
//! 1. **Uncommitted edits** — and the workspace is usually dirty while the
//!    agent works;
//! 2. **Directories that are not in a repository** — takeoff output,
//!    temporary conversion results;
//! 3. **Untracked files being overwritten** (Modu's own `.playwright-cli/`
//!    and similar).
//!
//! So snapshots depend on neither git nor a clean workspace.
//!
//! # Contract
//!
//! - **Record before the change, not after.** What is stored is "what it
//!   looked like originally", so the call site must sit in front of the
//!   write. Record too late and you snapshot the new contents; restore
//!   then does nothing.
//! - **A file that did not exist must restore to not existing.** Recording
//!   a new file as "empty contents" is wrong — restore would leave an
//!   empty shell, which is not the same as "never created". So records
//!   carry `existed`.
//! - **A failed record does not block the write.** Same stance as a disk
//!   write failure: a full disk or a permission error should not stop a
//!   running job. The cost is that that change cannot be undone — so we
//!   warn.
//! - **Keep only the last few versions.** A long job may edit the same
//!   file dozens of times; keeping all of them would fill the disk. Keep
//!   [`MAX_VERSIONS_PER_FILE`] versions per file.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Versions retained per file.
///
/// 5: a restore usually only needs "the previous step"; 5 versions cover
/// the lagged path of "edited, broke it, edited again, then noticed",
/// without filling the disk.
pub const MAX_VERSIONS_PER_FILE: usize = 5;

/// Size cap for a single snapshot.
///
/// Over the cap we do not record — when a 200 MB log is clobbered,
/// copying it is worse than losing one undo. Same order of magnitude as
/// the `Read` cap.
pub const MAX_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024;

/// Total snapshot disk budget per session (100 MB).
///
/// Individual files are already capped at 5 versions × 8 MB, but a long goal
/// touching hundreds of generated files could still grow `checkpoints/` without
/// bound. Once the store passes this cap, oldest file directories (other than
/// the just-recorded file) are evicted first.
pub const MAX_SESSION_CHECKPOINT_BYTES: u64 = 100 * 1024 * 1024;

/// Result of a restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restored {
    /// The file was written back; this many bytes.
    Content(u64),
    /// This file did not exist before the agent touched it, and has been deleted.
    Deleted,
    /// No record — this file was never changed by the agent.
    NotRecorded,
}

#[derive(Debug)]
pub enum CheckpointError {
    Io(std::io::Error),
}

impl std::fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CheckpointError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CheckpointError {}

impl From<std::io::Error> for CheckpointError {
    fn from(e: std::io::Error) -> Self {
        CheckpointError::Io(e)
    }
}

/// A snapshot store.
///
/// `Arc`-shared across all tool contexts: concurrent sub-agents edit the
/// same files, and their snapshots must land in the same store, or `/undo`
/// only sees a subset. A lock serializes index updates — two concurrent
/// writes appending the index would truncate each other.
#[derive(Debug)]
pub struct Checkpoints {
    dir: PathBuf,
    io: Mutex<()>,
}

impl Checkpoints {
    /// Open a snapshot store under `dir` (created if missing).
    pub fn open(dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            io: Mutex::new(()),
        })
    }

    /// Default location: `checkpoints/` under the session log directory.
    pub fn default_dir(session_dir: &Path) -> PathBuf {
        session_dir.join("checkpoints")
    }

    /// Record this file's contents **as they are now**. Must be called before the change.
    ///
    /// Returns `Err` when recording fails; the caller decides what to do —
    /// the tool layer warns and continues (see the serverle docs).
    pub fn record(&self, path: &Path) -> Result<(), CheckpointError> {
        let _guard = self.io.lock().unwrap_or_else(|e| e.into_inner());
        let dir = self.dir_for(path)?;
        std::fs::create_dir_all(&dir)?;

        let existed = match std::fs::metadata(path) {
            Ok(m) if m.is_file() => {
                if m.len() > MAX_SNAPSHOT_BYTES {
                    // Too large: do not record. This is not "skip a version",
                    // it is that this version must not exist — recording it
                    // would blow the store, and if it really goes wrong a
                    // person may not want to restore it anyway
                    return Err(CheckpointError::Io(std::io::Error::other(format!(
                        "file is {:.1} MB, over the per-snapshot cap of {} MB; not recorded",
                        m.len() as f64 / 1_048_576.0,
                        MAX_SNAPSHOT_BYTES / 1_048_576
                    ))));
                }
                true
            }
            // A directory, or missing: do not record contents. Missing must
            // be recorded as existed=false, so restore **deletes** it rather
            // than leaving an empty shell
            Ok(_) => false,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };

        let seq = self.next_seq(&dir)?;
        if existed {
            let bytes = std::fs::read(path)?;
            std::fs::write(dir.join(format!("{seq}.snap")), bytes)?;
        }
        let entry = format!(
            "{{\"seq\":{seq},\"at\":{},\"existed\":{existed}}}\n",
            unix_now()
        );
        append(&dir.join("log.jsonl"), &entry)?;

        self.evict_old(&dir)?;
        let _ = self.evict_session_budget(&dir, MAX_SESSION_CHECKPOINT_BYTES);
        Ok(())
    }

    /// Restore the file to the **most recently recorded** state, and consume that version.
    ///
    /// 消费掉是"回退"该有的意思：这个文件被改过三次，第一次 `/undo` 回到第二次改动之前，
    /// 再按一次回到第一次改动之前——每一版记录的都是"那次改动**之前**的样子"，
    /// 拿走一版就是往回走一步。此前这里只 `pop` 内存里的副本、不动盘上的日志，于是
    /// 反复 `/undo` 永远回到同一个状态，而列表里还写着"N versions"（看着像能选第几版）。
    pub fn restore_latest(&self, path: &Path) -> Result<Restored, CheckpointError> {
        let _guard = self.io.lock().unwrap_or_else(|e| e.into_inner());
        let dir = self.dir_for(path)?;
        let mut log = read_log(&dir)?;
        let Some(last) = log.pop() else {
            return Ok(Restored::NotRecorded);
        };
        // 先把这一版从日志里拿掉：中途失败也不能让同一版被还原两次。
        // （快照文件等**读完**再删——先删就读不到了。）
        self.write_log(&dir, &log)?;
        let snap = dir.join(format!("{}.snap", last.seq));
        let drop_snapshot = || {
            let _ = std::fs::remove_file(&snap);
        };

        if !last.existed {
            // Originally did not exist — restore to not existing. Already
            // gone is also success (idempotent)
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            drop_snapshot();
            return Ok(Restored::Deleted);
        }

        let bytes = std::fs::read(&snap)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Restore should also keep the mode — unlike Edit, the file may
        // already have been deleted, and `fs::write` would recreate it
        // with the umask default. So look at the old mode first
        let mode = std::fs::metadata(path).ok().map(|m| m.permissions());
        std::fs::write(path, &bytes)?;
        if let Some(p) = mode {
            let _ = std::fs::set_permissions(path, p);
        }
        drop_snapshot();
        Ok(Restored::Content(bytes.len() as u64))
    }

    /// Every file that has been recorded, sorted by path.
    ///
    /// For `/undo`: list what can be reverted before changing any file.
    pub fn list(&self) -> Vec<Recorded> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<Recorded> = Vec::new();
        for e in entries.flatten() {
            let dir = e.path();
            let Ok(meta) = read_meta(&dir) else { continue };
            let Ok(log) = read_log(&dir) else { continue };
            let Some(last) = log.last() else { continue };
            out.push(Recorded {
                path: PathBuf::from(meta),
                versions: log.len(),
                at: last.at,
            });
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        out
    }

    /// Where this store lives. For the startup banner and debugging.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Snapshot directory for one file: hashed from the **absolute path**.
    ///
    /// Do not use the path as the directory name: it contains separators,
    /// may contain backslashes and colons, and long paths hit the filename
    /// length cap. A hash plus a `meta.json` holding the original path
    /// loses neither.
    fn dir_for(&self, path: &Path) -> Result<PathBuf, CheckpointError> {
        let abs = absolutize(path)?;
        let key = modu_core::prompt::fnv1a(abs.to_string_lossy().as_bytes());
        let dir = self.dir.join(format!("{key:016x}"));
        // Write the original path when the directory is first created.
        // `File::create_new` guarantees only one concurrent writer succeeds;
        // the other will not overwrite the contents with a different spelling
        let meta = dir.join("meta.json");
        if !meta.exists() {
            std::fs::create_dir_all(&dir)?;
            let body = serde_json::json!({ "path": abs.to_string_lossy() }).to_string();
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&meta)
            {
                use std::io::Write as _;
                let _ = f.write_all(body.as_bytes());
            }
        }
        Ok(dir)
    }

    /// Next available sequence number.
    ///
    /// Derived from `max(seq) + 1` in the log so that after `evict_old` trims
    /// older entries (keeping `MAX_VERSIONS_PER_FILE`), new snapshots never
    /// collide with or overwrite an existing `<seq>.snap`.
    fn next_seq(&self, dir: &Path) -> Result<u64, CheckpointError> {
        let log = read_log(dir)?;
        Ok(log.iter().map(|e| e.seq).max().map_or(0, |m| m + 1))
    }

    /// 重写这一份日志。顺序号会跟着剩下那些走——**不能**让下一次 `next_seq` 从
    /// 截断后的长度接着数，否则会和已有的号撞上。
    fn write_log(&self, dir: &Path, log: &[Entry]) -> Result<(), CheckpointError> {
        let text: String = log
            .iter()
            .map(|e| {
                format!(
                    "{{\"seq\":{},\"at\":{},\"existed\":{}}}\n",
                    e.seq, e.at, e.existed
                )
            })
            .collect();
        std::fs::write(dir.join("log.jsonl"), text)?;
        Ok(())
    }

    /// Keep only the last [`MAX_VERSIONS_PER_FILE`] versions.
    fn evict_old(&self, dir: &Path) -> Result<(), CheckpointError> {
        let log = read_log(dir)?;
        if log.len() <= MAX_VERSIONS_PER_FILE {
            return Ok(());
        }
        let drop = log.len() - MAX_VERSIONS_PER_FILE;
        for e in &log[..drop] {
            let _ = std::fs::remove_file(dir.join(format!("{}.snap", e.seq)));
        }
        self.write_log(dir, &log[drop..])
    }

    /// Evict oldest per-file snapshot directories (excluding `keep_dir`) until
    /// total snapshot bytes across this session stay within `budget`.
    fn evict_session_budget(&self, keep_dir: &Path, budget: u64) -> Result<(), CheckpointError> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Ok(());
        };
        let mut dirs: Vec<(PathBuf, u64, u64)> = Vec::new();
        let mut total = 0u64;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let size = dir_size(&path);
            total = total.saturating_add(size);
            let latest_at = read_log(&path)
                .ok()
                .and_then(|l| l.last().map(|e| e.at))
                .unwrap_or(0);
            dirs.push((path, size, latest_at));
        }
        if total <= budget {
            return Ok(());
        }
        dirs.sort_by_key(|(_, _, at)| *at);
        for (path, size, _) in dirs {
            if total <= budget {
                break;
            }
            if path == keep_dir {
                continue;
            }
            if std::fs::remove_dir_all(&path).is_ok() {
                total = total.saturating_sub(size);
            }
        }
        Ok(())
    }
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

/// One file that has been recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub path: PathBuf,
    pub versions: usize,
    /// Time just before the most recent change (Unix seconds).
    pub at: u64,
}

/// One log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    seq: u64,
    at: u64,
    existed: bool,
}

/// Read `log.jsonl`. **Skip bad lines rather than fail the whole log** —
/// one bad line in a snapshot store must not make every other file
/// unrestorable.
fn read_log(dir: &Path) -> Result<Vec<Entry>, CheckpointError> {
    let Ok(text) = std::fs::read_to_string(dir.join("log.jsonl")) else {
        return Ok(Vec::new()); // no log yet = nothing recorded
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let (Some(seq), Some(at), Some(existed)) = (
            v.get("seq").and_then(|x| x.as_u64()),
            v.get("at").and_then(|x| x.as_u64()),
            v.get("existed").and_then(|x| x.as_bool()),
        ) else {
            continue;
        };
        out.push(Entry { seq, at, existed });
    }
    Ok(out)
}

fn read_meta(dir: &Path) -> Result<String, CheckpointError> {
    let text = std::fs::read_to_string(dir.join("meta.json"))?;
    let v: serde_json::Value = serde_json::from_str(&text)?;
    match v.get("path").and_then(|p| p.as_str()) {
        Some(p) => Ok(p.to_string()),
        None => Err(CheckpointError::Io(std::io::Error::other(
            "meta.json is missing path",
        ))),
    }
}

/// Append a line. Open with `append` so concurrent writers do not truncate
/// what the other has already written.
fn append(path: &Path, line: &str) -> Result<(), CheckpointError> {
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(line.as_bytes())?;
    Ok(())
}

/// Take an absolute path.
///
/// **Do not resolve symlinks**: snapshots must be filed under the path the
/// user gave — the same file reached via two symlinks being two records is
/// correct, because `/undo` has to revert along the same path.
fn absolutize(path: &Path) -> Result<PathBuf, CheckpointError> {
    if path.is_absolute() {
        return Ok(normalize(path));
    }
    let cwd = std::env::current_dir()?;
    Ok(normalize(&cwd.join(path)))
}

/// Strip `.` and `..` with no I/O.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl From<serde_json::Error> for CheckpointError {
    fn from(e: serde_json::Error) -> Self {
        CheckpointError::Io(std::io::Error::other(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_beyond_max_versions_does_not_collide() {
        let dir = std::env::temp_dir().join(format!("modu-ckpt-seq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.txt");
        let ckpt = Checkpoints::open(dir.join("ckpts")).unwrap();

        for i in 0..8 {
            std::fs::write(&file, format!("v{i}")).unwrap();
            ckpt.record(&file).unwrap();
        }
        std::fs::write(&file, "v8").unwrap();

        // Five consecutive undos must restore v7 -> v6 -> v5 -> v4 -> v3 without NotFound.
        for expected in ["v7", "v6", "v5", "v4", "v3"] {
            ckpt.restore_latest(&file).unwrap();
            assert_eq!(std::fs::read_to_string(&file).unwrap(), expected);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each test gets its own store — sharing would let parallel cases see each other's records.
    fn repo(tag: &str) -> (PathBuf, Checkpoints) {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "modu-ckpt-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        let cp = Checkpoints::open(p.join("store")).unwrap();
        (p, cp)
    }

    #[test]
    fn a_recorded_file_can_be_put_back() {
        let (dir, cp) = repo("basic");
        let f = dir.join("a.txt");
        std::fs::write(&f, "original").unwrap();

        cp.record(&f).unwrap();
        std::fs::write(&f, "clobbered").unwrap();
        assert_eq!(cp.restore_latest(&f).unwrap(), Restored::Content(8));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "original");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_did_not_exist_is_restored_to_not_existing() {
        // The easiest way to get this wrong: record "did not exist" as
        // "was empty", so restore leaves an empty shell — which is not the
        // same as "never created", and downstream will think it exists
        let (dir, cp) = repo("absent");
        let f = dir.join("new-file.txt");
        assert!(!f.exists());

        cp.record(&f).unwrap();
        std::fs::write(&f, "just created").unwrap();
        assert!(f.exists());

        assert_eq!(cp.restore_latest(&f).unwrap(), Restored::Deleted);
        assert!(
            !f.exists(),
            "a file that did not exist originally must not exist after restore"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restoring_a_file_that_was_never_touched_says_so() {
        // "not recorded" must not be treated as "restore to empty" — that
        // would delete a file the agent never touched
        let (dir, cp) = repo("untouched");
        let f = dir.join("someone-elses.txt");
        std::fs::write(&f, "must not change").unwrap();

        assert_eq!(cp.restore_latest(&f).unwrap(), Restored::NotRecorded);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "must not change");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_goes_back_one_step_at_a_time() {
        // A record is the scene **before** the change, so after two records
        // the first restore should go back to before the second change
        let (dir, cp) = repo("steps");
        let f = dir.join("s.txt");
        std::fs::write(&f, "v1").unwrap();
        cp.record(&f).unwrap();
        std::fs::write(&f, "v2").unwrap();
        cp.record(&f).unwrap();
        std::fs::write(&f, "v3").unwrap();

        assert_eq!(cp.restore_latest(&f).unwrap(), Restored::Content(2));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v2");

        // 再按一次要**继续往回走**（v2 之前是 v1），而不是原地打转：
        // 每一版记的都是"那次改动之前的样子"，拿走一版就是退一步。
        assert_eq!(cp.restore_latest(&f).unwrap(), Restored::Content(2));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
        // 退到底了就说"没记录过"，而不是重复还原
        assert_eq!(cp.restore_latest(&f).unwrap(), Restored::NotRecorded);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");

        // 列表里的版本数要跟着减少：它现在等于"还能往回退几步"
        std::fs::write(&f, "v2").unwrap();
        cp.record(&f).unwrap();
        assert_eq!(cp.list()[0].versions, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_history_is_bounded_per_file() {
        // The same file being edited dozens of times is normal; keeping all versions would fill the disk
        let (dir, cp) = repo("bounded");
        let f = dir.join("b.txt");
        for i in 0..(MAX_VERSIONS_PER_FILE + 4) {
            std::fs::write(&f, format!("v{i}")).unwrap();
            cp.record(&f).unwrap();
        }
        let recorded = cp.list();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].versions, MAX_VERSIONS_PER_FILE);

        // What is evicted is the **oldest** version: the most recent change can still be undone
        std::fs::write(&f, "broken").unwrap();
        // Restore is the **last record**, i.e. the contents just before they were clobbered
        assert_eq!(cp.restore_latest(&f).unwrap(), Restored::Content(2));
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            format!("v{}", MAX_VERSIONS_PER_FILE + 3)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_files_do_not_share_a_slot() {
        let (dir, cp) = repo("two");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "a orig").unwrap();
        std::fs::write(&b, "b orig").unwrap();
        cp.record(&a).unwrap();
        cp.record(&b).unwrap();
        std::fs::write(&a, "a broken").unwrap();
        std::fs::write(&b, "b broken").unwrap();

        // 两个文件各有各的槽位
        assert_eq!(cp.list().len(), 2);

        assert_eq!(cp.restore_latest(&a).unwrap(), Restored::Content(6));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a orig");
        // Restoring a must not touch b
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "b broken");
        // 还完之后 a 的槽位空了（那一版被消费掉了），b 的还在
        assert_eq!(cp.list().len(), 1);
        assert_eq!(cp.list()[0].path, b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_binary_file_survives_the_round_trip() {
        // Snapshots store **raw bytes**, not text. Going through String would
        // turn illegal UTF-8 into U+FFFD — which is restoring a corrupted file
        let (dir, cp) = repo("binary");
        let f = dir.join("bin.dat");
        let original: Vec<u8> = (0..=255u8).collect();
        std::fs::write(&f, &original).unwrap();

        cp.record(&f).unwrap();
        std::fs::write(&f, b"clobbered").unwrap();
        assert_eq!(cp.restore_latest(&f).unwrap(), Restored::Content(256));
        assert_eq!(
            std::fs::read(&f).unwrap(),
            original,
            "bytes must match one-for-one"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_relative_and_an_absolute_path_are_the_same_file() {
        // The model supplies a relative path, and filing must land in the
        // same slot — otherwise the same file is recorded twice because of
        // spelling, and restore goes back to the wrong version
        let (dir, cp) = repo("paths");
        let f = dir.join("rel.txt");
        std::fs::write(&f, "original").unwrap();

        cp.record(&f).unwrap();
        // "two spellings of the same file": build an absolute path with a `.`
        // component. After normalizing it is the same as the path above, so
        // it should land in the same slot
        let dotted = dir.join(".").join("rel.txt");
        cp.record(&dotted).unwrap();

        assert_eq!(
            cp.list().len(),
            1,
            "two spellings of the same path must not be two records"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_oversized_file_is_refused_rather_than_filling_the_disk() {
        let (dir, cp) = repo("big");
        let f = dir.join("big.bin");
        // Build a file over the cap without actually writing that many bytes into memory
        {
            use std::io::Write as _;
            let mut fh = std::fs::File::create(&f).unwrap();
            fh.set_len(MAX_SNAPSHOT_BYTES + 1).unwrap();
            fh.write_all(b"x").unwrap();
        }
        let err = cp.record(&f).unwrap_err();
        assert!(err.to_string().contains("cap"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_deleted_after_being_recorded_comes_back() {
        let (dir, cp) = repo("deleted");
        let f = dir.join("d.txt");
        std::fs::write(&f, "still here").unwrap();
        cp.record(&f).unwrap();
        std::fs::remove_file(&f).unwrap();

        assert_eq!(cp.restore_latest(&f).unwrap(), Restored::Content(10));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "still here");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restoring_twice_walks_back_a_step() {
        // **这条反转了。** 原来叫 `restoring_twice_is_idempotent`，理由是"连按两次不该
        // 退两步"。但那个理由没抗住一个更基本的问题：每个文件留了
        // `MAX_VERSIONS_PER_FILE` 版，却只够得着最后一版——**存着 5 版，4 版永远拿不回来**。
        // 界面上写着 "N versions"，读起来就是"能选第几版"，而实际是原地打转。
        //
        // 连按两次的顾虑另有更合适的着力点：TUI 里选完就关掉选择器（第二次回车落不到
        // 这个动作上），REPL 里要手打两次。而"能不能退回上一版"是丢了工作的人真正要的。
        let (dir, cp) = repo("idem");
        let f = dir.join("i.txt");
        std::fs::write(&f, "v1").unwrap();
        cp.record(&f).unwrap();
        std::fs::write(&f, "v2").unwrap();
        cp.record(&f).unwrap();
        std::fs::write(&f, "broken").unwrap();

        assert_eq!(cp.restore_latest(&f).unwrap(), Restored::Content(2));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v2");
        assert_eq!(cp.restore_latest(&f).unwrap(), Restored::Content(2));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_budget_evicts_oldest_snapshot_directories() {
        let (dir, cp) = repo("budget");
        let f1 = dir.join("old.txt");
        let f2 = dir.join("mid.txt");
        let f3 = dir.join("new.txt");
        std::fs::write(&f1, "a".repeat(2_000)).unwrap();
        std::fs::write(&f2, "b".repeat(2_000)).unwrap();
        std::fs::write(&f3, "c".repeat(2_000)).unwrap();
        cp.record(&f1).unwrap();
        // Force deterministic ordering in log timestamps.
        let d1 = cp.dir_for(&f1).unwrap();
        cp.write_log(
            &d1,
            &[Entry {
                seq: 0,
                at: 100,
                existed: true,
            }],
        )
        .unwrap();
        cp.record(&f2).unwrap();
        let d2 = cp.dir_for(&f2).unwrap();
        cp.write_log(
            &d2,
            &[Entry {
                seq: 0,
                at: 200,
                existed: true,
            }],
        )
        .unwrap();
        cp.record(&f3).unwrap();
        let d3 = cp.dir_for(&f3).unwrap();
        cp.write_log(
            &d3,
            &[Entry {
                seq: 0,
                at: 300,
                existed: true,
            }],
        )
        .unwrap();

        cp.evict_session_budget(&d3, 3_500).unwrap();
        assert!(!d1.exists(), "oldest directory must be evicted first");
        assert!(d3.exists(), "most recently recorded directory must stay");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
