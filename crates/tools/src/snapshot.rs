//! Task-scoped content snapshots use a private Git index, never the user's
//! index or a synthetic commit. Tree objects are pinned by private refs.
use crate::worktree::WorktreeError;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) struct TempDir(pub PathBuf);
impl TempDir {
    pub fn new() -> Result<Self, WorktreeError> {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        for _ in 0..100 {
            let path = std::env::temp_dir().join(format!(
                "modu-snapshot-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                            .map_err(io)?;
                    }
                    return Ok(Self(path));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io(e)),
            }
        }
        Err(io("could not allocate private snapshot directory"))
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
pub(crate) fn io(e: impl std::fmt::Display) -> WorktreeError {
    WorktreeError::Git(e.to_string())
}
pub(crate) fn command(
    root: &Path,
    args: &[&str],
    index: Option<&Path>,
) -> Result<Vec<u8>, WorktreeError> {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    use std::io::{Read, Seek};
    let scratch = TempDir::new()?;
    let mut stdout = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(scratch.0.join("stdout"))
        .map_err(io)?;
    let mut stderr = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(scratch.0.join("stderr"))
        .map_err(io)?;
    cmd.stdin(std::process::Stdio::null())
        .stdout(stdout.try_clone().map_err(io)?)
        .stderr(stderr.try_clone().map_err(io)?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(io)?;
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(io)? {
            break status;
        }
        if started.elapsed() > std::time::Duration::from_secs(120)
            || stdout.metadata().map_err(io)?.len() > 64 * 1024 * 1024
            || stderr.metadata().map_err(io)?.len() > 1024 * 1024
        {
            #[cfg(unix)]
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(io("snapshot command exceeded time/output bounds"));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    stdout.rewind().map_err(io)?;
    stderr.rewind().map_err(io)?;
    if !status.success() {
        let mut error = String::new();
        stderr.take(65536).read_to_string(&mut error).map_err(io)?;
        return Err(io(error));
    }
    let mut bytes = Vec::new();
    stdout
        .take(64 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() > 64 * 1024 * 1024 {
        return Err(io("snapshot output exceeds 64 MiB"));
    }
    Ok(bytes)
}
pub(crate) fn string(
    root: &Path,
    args: &[&str],
    index: Option<&Path>,
) -> Result<String, WorktreeError> {
    String::from_utf8(command(root, args, index)?)
        .map(|v| v.trim().to_owned())
        .map_err(io)
}
pub(crate) fn valid_scope(scope: &Path) -> bool {
    scope
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
        || scope.as_os_str().is_empty()
}
pub(crate) fn capture(root: &Path, scope: &Path) -> Result<String, WorktreeError> {
    if !valid_scope(scope) {
        return Err(io("invalid snapshot scope"));
    }
    let temp = TempDir::new()?;
    let index = temp.0.join("index");
    command(root, &["read-tree", "HEAD"], Some(&index))?;
    let scope = if scope.as_os_str().is_empty() {
        "."
    } else {
        scope.to_str().ok_or_else(|| io("scope must be UTF-8"))?
    };
    command(root, &["add", "-A", "--", scope], Some(&index))?;
    string(root, &["write-tree"], Some(&index))
}
pub(crate) fn stable_capture(root: &Path, scope: &Path) -> Result<String, WorktreeError> {
    let mut before = capture(root, scope)?;
    for _ in 0..3 {
        let after = capture(root, scope)?;
        if before == after {
            command(
                root,
                &[
                    "update-ref",
                    &format!("refs/modu/snapshots/{after}"),
                    &after,
                ],
                None,
            )?;
            return Ok(after);
        }
        before = after;
    }
    Err(io(
        "workspace changed while taking snapshot; retry after writers settle",
    ))
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WorktreeArtifact {
    pub scope: PathBuf,
    pub base_tree: String,
    pub result_tree: String,
    /// Git binary patch, including deletions/new files. Not a shell script.
    pub patch: String,
}
impl WorktreeArtifact {
    pub fn id(&self) -> String {
        use sha2::{Digest, Sha256};
        let identity = serde_json::to_vec(&(&self.scope, &self.base_tree, &self.result_tree))
            .expect("artifact identity serialization");
        format!("{:x}", Sha256::digest(identity))
    }
    pub(crate) fn validate(&self, root: &Path, scope: &Path) -> Result<(), WorktreeError> {
        let hash = |s: &str| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit());
        if !valid_scope(&self.scope)
            || self.scope != scope
            || !hash(&self.base_tree)
            || !hash(&self.result_tree)
        {
            return Err(io("artifact scope or object identity is invalid"));
        }
        let expected = command(
            root,
            &[
                "diff",
                "--binary",
                "--full-index",
                "--no-ext-diff",
                "--no-textconv",
                &self.base_tree,
                &self.result_tree,
                "--",
            ],
            None,
        )?;
        if expected != self.patch.as_bytes() {
            return Err(io(
                "artifact patch does not match its content-addressed trees",
            ));
        }
        let names = command(
            root,
            &[
                "diff",
                "--name-only",
                "-z",
                &self.base_tree,
                &self.result_tree,
            ],
            None,
        )?;
        for name in names.split(|b| *b == 0).filter(|v| !v.is_empty()) {
            let path = Path::new(std::str::from_utf8(name).map_err(io)?);
            if !valid_scope(path)
                || !path.starts_with(scope)
                || path.components().any(|c| c.as_os_str() == ".git")
            {
                return Err(io("artifact contains paths outside the task scope"));
            }
        }
        Ok(())
    }
}
