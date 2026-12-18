//! 模型"看过"哪些文件——改之前拿它比一比。
//!
//! # 为什么需要
//!
//! `Edit` 是"读一次、写一次"：匹配用的 `old_string` 来自**模型的上下文**，而上下文是
//! 上一次 `Read` 时的样子。这中间文件可能被别人改过——用户自己在编辑器里动了，
//! 或者另一个子代理正好在改同一个文件（modu 的子代理是真并发，这不是假想）。
//!
//! 没有校验时，写下去的是"基于旧内容算出来的新内容"：如果 `old_string` 恰好还在，
//! 改动就**无声地盖掉**了别人那一笔（经典的 lost update）；不在了也只是报一句
//! "没找到那段文本"，模型并不知道真实原因是文件变了。
//!
//! # 判据
//!
//! 记 `(mtime, 字节数, SHA256)`。Linux 上连续等长改写可能连 mtime/ctime 都相同，
//! 所以仅凭元数据会漏掉并发改动。已有完整读取/写入字节时直接记其指纹，不再次读盘；
//! 检查磁盘当前状态时流式取指纹，避免把大文件整体载入内存。这是写前陈旧性检查，
//! 不提供跨进程原子写锁。
//!
//! # 为什么每个 agent 一份，而不是全会话共享
//!
//! 这份记录回答的是"**你**（这一条上下文）看过它吗"。子代理读过的文件并不在父代理的
//! 上下文里，父代理那份内容依然是旧的——共享一份会让父代理以为自己也看过，
//! 于是把该拦的那次写放过去。快照存储相反：那个是"这个会话改过什么"，必须共享
//! （见 `ToolContext::inherit_session_state_from` 的说明）。两者的共享范围不同，
//! 因为问的问题不同。

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// 一个文件在某一刻的样子。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    mtime: Option<SystemTime>,
    len: u64,
    digest: [u8; 32],
}

impl Stamp {
    fn of(path: &Path) -> Option<Self> {
        use sha2::{Digest, Sha256};
        if !std::fs::metadata(path).ok()?.is_file() {
            return None;
        }
        let mut options = std::fs::File::options();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // A regular file can become a FIFO between metadata and open.
            options.custom_flags(libc::O_NONBLOCK);
        }
        let mut file = options.open(path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        let mut hash = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        let mut len = 0;
        loop {
            let read = file.read(&mut buffer).ok()?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
            len += read as u64;
        }
        let after = file.metadata().ok()?;
        if len != meta.len()
            || meta.len() != after.len()
            || meta.modified().ok() != after.modified().ok()
        {
            return None;
        }
        Some(Self {
            mtime: meta.modified().ok(),
            len,
            digest: hash.finalize().into(),
        })
    }

    fn of_content(path: &Path, content: &[u8]) -> Option<Self> {
        use sha2::{Digest, Sha256};
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            mtime: meta.modified().ok(),
            len: content.len() as u64,
            digest: Sha256::digest(content).into(),
        })
    }

    fn matches_metadata(self, path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|meta| {
            meta.is_file() && meta.len() == self.len && meta.modified().ok() == self.mtime
        })
    }
}

/// 这一条上下文看过哪些文件。
#[derive(Debug, Default)]
pub struct Seen {
    stamps: Mutex<HashMap<PathBuf, Stamp>>,
    /// Files touched by this agent's own `Bash` commands since their last Read/Write/Edit.
    bash_touched: Mutex<HashSet<PathBuf>>,
}

impl Seen {
    pub fn new() -> Self {
        Self::default()
    }

    /// 记下"这个文件**现在**这个样子，我已经看过了"。
    ///
    /// 读成功、写成功之后都调一次：写完之后的内容也算看过。
    pub fn note(&self, path: &Path) {
        let Some(stamp) = Stamp::of(path) else { return };
        self.record(path, stamp);
    }

    /// 记录实际已读取/写入的完整字节，复用调用者缓冲区；切片显示仍传完整文件字节。
    pub fn note_content(&self, path: &Path, content: &[u8]) {
        let Some(stamp) = Stamp::of_content(path, content) else {
            return;
        };
        self.record(path, stamp);
    }

    /// Record the digest of the exact bytes consumed by a streaming reader.
    /// The caller must check the same open file's metadata before/after the scan.
    pub(crate) fn note_read_digest(
        &self,
        path: &Path,
        metadata: &std::fs::Metadata,
        digest: [u8; 32],
    ) {
        self.record(
            path,
            Stamp {
                mtime: metadata.modified().ok(),
                len: metadata.len(),
                digest,
            },
        );
    }

    fn record(&self, path: &Path, stamp: Stamp) {
        let Ok(mut stamps) = self.stamps.lock() else {
            return;
        };
        // 上限只是防"一个超长会话读了几十万个文件"把内存撑起来；满了就整体清空重来，
        // 代价是那之后的第一次改动会重新记一遍（最坏情况是少拦一次，不会误拦）
        if stamps.len() > MAX_TRACKED_FILES {
            stamps.clear();
        }
        stamps.insert(path.to_path_buf(), stamp);
        if let Ok(mut touched) = self.bash_touched.lock() {
            touched.remove(path);
        }
    }

    /// Record that this agent's own `Bash` command targeted `path`, so a
    /// subsequent stale-read refusal can explain the real cause instead of
    /// blaming an external editor.
    pub fn note_bash_touched(&self, path: &Path) {
        if let Ok(mut touched) = self.bash_touched.lock() {
            if touched.len() > MAX_TRACKED_FILES {
                touched.clear();
            }
            touched.insert(path.to_path_buf());
        }
    }

    /// Whether `path` was targeted by this agent's own `Bash` command after its
    /// last recorded Read/Write/Edit.
    pub fn was_bash_touched(&self, path: &Path) -> bool {
        self.bash_touched
            .lock()
            .map(|touched| touched.contains(path))
            .unwrap_or(false)
    }

    /// 距离上次看过之后，这个文件被人改过吗。
    ///
    /// 没看过的文件返回 `false`：**判不了就不拦**——拦下来会让"新建一个文件"这种
    /// 正常操作卡住，而它本来也没有丢改动的风险（没有"旧内容"可以盖）。
    pub fn changed_since_seen(&self, path: &Path) -> bool {
        // 顺序要紧：**先看有没有记录，再看磁盘**。
        // 反过来写就错了——新建文件时磁盘上没有它，会被判成"文件没了 → 变过"，
        // 于是"写一个新文件"这个最正常的操作反而被拦住（真踩过）。
        let Ok(stamps) = self.stamps.lock() else {
            return false;
        };
        let Some(before) = stamps.get(path) else {
            return false; // 没看过：判不了，不拦
        };
        let before = *before;
        drop(stamps);
        if !before.matches_metadata(path) {
            return true;
        }
        match Stamp::of(path) {
            Some(now) => before != now,
            // 看过、现在没了：模型以为它还在，写下去会重新造一个，要拦
            None => true,
        }
    }

    /// Whether this agent has already observed the file in its current state.
    /// An unknown file is not current, even though `changed_since_seen` cannot
    /// reject a write to one.
    pub fn is_current(&self, path: &Path) -> bool {
        let Ok(stamps) = self.stamps.lock() else {
            return false;
        };
        let Some(before) = stamps.get(path).copied() else {
            return false;
        };
        drop(stamps);
        before.matches_metadata(path) && Stamp::of(path) == Some(before)
    }

    /// 当前记着的文件数（测试与诊断用）。
    pub fn len(&self) -> usize {
        self.stamps.lock().map(|s| s.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 记多少条之后整体清空（见 [`Seen::note`]）。
const MAX_TRACKED_FILES: usize = 20_000;

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("modu-seen-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_file_nobody_touched_is_not_reported_as_changed() {
        let dir = tmp("clean");
        let f = dir.join("a.txt");
        std::fs::write(&f, "one").unwrap();

        let seen = Seen::new();
        // 没看过：判不了，不拦
        assert!(!seen.changed_since_seen(&f));
        seen.note(&f);
        assert!(!seen.changed_since_seen(&f), "没人动过就不该说变了");

        std::fs::write(&f, "two").unwrap();
        assert!(seen.changed_since_seen(&f), "内容变了要说变了");

        // 同样长度也要认出来：只看长度会漏掉这种改动
        seen.note(&f);
        std::fs::write(&f, "TWO").unwrap();
        assert!(
            seen.changed_since_seen(&f),
            "长度一样但内容不同，也要认出来"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_disappeared_counts_as_changed() {
        let dir = tmp("gone");
        let f = dir.join("b.txt");
        std::fs::write(&f, "here").unwrap();
        let seen = Seen::new();
        seen.note(&f);
        std::fs::remove_file(&f).unwrap();
        assert!(seen.changed_since_seen(&f), "被删掉也算变了");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn equal_length_rewrite_with_unchanged_mtime_is_detected() {
        let dir = tmp("same-mtime");
        let path = dir.join("pricing.py");
        std::fs::write(&path, "rate = 0.1\n").unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let seen = Seen::new();
        seen.note(&path);
        assert!(seen.is_current(&path));
        std::fs::write(&path, "rate = 0.2\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            modified
        );
        assert!(
            seen.changed_since_seen(&path),
            "same metadata must not hide changed bytes"
        );
        assert!(
            !seen.is_current(&path),
            "stale input must be prefetched again"
        );
        seen.note(&path);
        assert!(!seen.changed_since_seen(&path));
        assert!(seen.is_current(&path));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn observed_bytes_are_not_replaced_by_a_later_disk_version() {
        let dir = tmp("observed-bytes");
        let path = dir.join("pricing.py");
        std::fs::write(&path, "rate = 0.1\n").unwrap();
        let observed = std::fs::read(&path).unwrap();
        std::fs::write(&path, "rate = 0.2\n").unwrap();
        let seen = Seen::new();
        seen.note_content(&path, &observed);
        assert!(seen.changed_since_seen(&path));
        assert!(!seen.is_current(&path));
        seen.note_content(&path, b"rate = 0.2\n");
        assert!(!seen.changed_since_seen(&path));
        assert!(seen.is_current(&path));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn tracked_path_becoming_fifo_does_not_wait_for_a_writer() {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = tmp("fifo");
        let path = dir.join("input");
        std::fs::write(&path, "before").unwrap();
        let seen = std::sync::Arc::new(Seen::new());
        seen.note(&path);
        std::fs::remove_file(&path).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let checked = path.clone();
        let worker = std::thread::spawn(move || {
            tx.send(seen.changed_since_seen(&checked) && !seen.is_current(&checked))
                .unwrap();
        });
        let prompt = rx.recv_timeout(std::time::Duration::from_secs(1));
        // Unblock the deliberately broken implementation before failing the regression.
        let writer = if prompt.is_err() {
            Some(
                std::fs::File::options()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&path)
                    .unwrap(),
            )
        } else {
            None
        };
        worker.join().unwrap();
        drop(writer);
        std::fs::remove_dir_all(dir).unwrap();
        assert!(
            matches!(prompt, Ok(true)),
            "FIFO replacement must be refused without waiting for a writer"
        );
    }

    #[test]
    fn tracked_file_with_changed_length_is_rejected_before_reading_it() {
        let dir = tmp("large-replacement");
        let path = dir.join("input");
        std::fs::write(&path, "before").unwrap();
        let seen = std::sync::Arc::new(Seen::new());
        seen.note(&path);
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_len(1 << 40).unwrap(); // Sparse fixture, no terabyte allocation.
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            tx.send(seen.changed_since_seen(&path) && !seen.is_current(&path))
                .unwrap();
        });
        let prompt = rx.recv_timeout(std::time::Duration::from_secs(1));
        // Bound the negative-case read; always clean up and join before asserting.
        if prompt.is_err() {
            file.set_len(0).unwrap();
        }
        worker.join().unwrap();
        drop(file);
        std::fs::remove_dir_all(dir).unwrap();
        assert!(
            matches!(prompt, Ok(true)),
            "changed length must be rejected before hashing a huge file"
        );
    }

    #[test]
    fn only_an_observed_unchanged_file_is_current() {
        let dir = tmp("current");
        let f = dir.join("a.txt");
        std::fs::write(&f, "before\n").unwrap();
        let seen = Seen::new();
        assert!(!seen.is_current(&f));
        seen.note(&f);
        assert!(seen.is_current(&f));
        std::fs::write(&f, "after with a different length\n").unwrap();
        assert!(!seen.is_current(&f));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bash_touched_flag_is_set_and_cleared_on_fresh_read() {
        let dir = tmp("bash-touched");
        let f = dir.join("script.py");
        std::fs::write(&f, "v1").unwrap();
        let seen = Seen::new();
        seen.note(&f);
        assert!(!seen.was_bash_touched(&f));
        seen.note_bash_touched(&f);
        assert!(seen.was_bash_touched(&f));
        seen.note(&f);
        assert!(!seen.was_bash_touched(&f));
        let _ = std::fs::remove_dir_all(dir);
    }
}
