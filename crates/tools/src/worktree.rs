//! Git worktree isolation: concurrent sub-agents each edit their own checkout.
//!
//! # Why it is needed
//!
//! One phase of a workflow dispatches several tasks **at the same time**,
//! and they share one working directory by default. Two agents editing
//! `config.rs` at once does not produce "one wins, one loses" — the later
//! write wipes the earlier edit entirely, and both sides believe they
//! succeeded. That damage does not error; it just makes one path's
//! conclusion vanish.
//!
//! Worktrees are git's answer: one repository, separate working directories,
//! a shared object store. Cheaper than clone (history is not copied) and
//! without copying the workspace.
//!
//! # Contract
//!
//! **No automatic merge and no automatic delete when the run finishes.**
//! When two parallel agents edit the same place, who resolves the conflict
//! is a real question, and auto-deleting throws their work away. So
//! [`Worktree`] only opens a clean place, reports the path back, and lets
//! the caller (and ultimately a person) decide which copies to keep and
//! how to merge them.

use std::path::{Path, PathBuf};

use modu_core::TruncationPolicy;

use crate::exec::run_shell;

/// Where worktrees live inside the workspace.
pub const WORKTREE_DIR: &str = ".modu/worktrees";

/// Timeout for a single `git` invocation.
///
/// Much shorter than a normal command: `worktree add` does not copy
/// history and usually finishes in milliseconds. A hang is almost always
/// a repo lock or a disk problem; waiting six minutes does not help.
const GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[derive(Debug)]
pub enum WorktreeError {
    /// The target directory is not inside a git repository.
    NotARepository(PathBuf),
    /// The repository has no commits yet — without HEAD a worktree cannot be created.
    NoCommits,
    /// A git command failed; includes its own output.
    Git(String),
}

impl std::fmt::Display for WorktreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorktreeError::NotARepository(p) => write!(
                f,
                "{} is not inside a git repository, so an isolated worktree cannot be created. \
                 Either run inside a repository, or drop isolation for this task (leave isolation unset).",
                p.display()
            ),
            WorktreeError::NoCommits => write!(
                f,
                "The repository has no commits yet, so there is no HEAD to base a worktree on. \
                 Commit once first, or drop isolation for this task."
            ),
            WorktreeError::Git(out) => write!(f, "git failed: {out}"),
        }
    }
}

impl std::error::Error for WorktreeError {}

/// An isolated checkout that has already been created.
///
/// Drop does **not** clean up automatically — see the serverle docs. Call
/// [`Self::remove`] explicitly to clean up.
#[derive(Debug, Clone)]
pub struct Worktree {
    path: PathBuf,
    repo: PathBuf,
    checkout_root: PathBuf,
    scope: PathBuf,
    baseline: String,
    name: String,
}

impl Worktree {
    /// Open an isolated checkout inside the workspace.
    ///
    /// `name` is used only for the directory name and git's registration
    /// name, and is sanitized to a safe character set.
    pub async fn create(repo: &Path, name: &str) -> Result<Self, WorktreeError> {
        // Confirm this is a repository first: `worktree add` on a missing
        // repo creates the directory and then fails, leaving debris
        let probe = git(repo, &["rev-parse", "--git-dir"]).await?;
        if !probe.is_success() {
            return Err(WorktreeError::NotARepository(repo.to_path_buf()));
        }
        // `worktree add` on an empty repo (no HEAD) produces a confusing
        // error; detect that ourselves first
        let head = git(repo, &["rev-parse", "--verify", "HEAD"]).await?;
        if !head.is_success() {
            return Err(WorktreeError::NoCommits);
        }

        let root = PathBuf::from(crate::snapshot::string(
            repo,
            &["rev-parse", "--show-toplevel"],
            None,
        )?);
        let cwd = repo.canonicalize().map_err(crate::snapshot::io)?;
        let scope = cwd
            .strip_prefix(root.canonicalize().map_err(crate::snapshot::io)?)
            .map_err(crate::snapshot::io)?
            .to_path_buf();
        let name = sanitize(name);
        let dir = root.join(WORKTREE_DIR);
        std::fs::create_dir_all(&dir).map_err(crate::snapshot::io)?;
        let path = dir.join(&name);
        if path.exists() {
            return Err(crate::snapshot::io(
                "isolated checkout already exists; existing work was preserved",
            ));
        }
        ignore_worktree_dir(&root).await;
        let (snapshot_root, snapshot_scope) = (root.clone(), scope.clone());
        let baseline = tokio::task::spawn_blocking(move || {
            crate::snapshot::stable_capture(&snapshot_root, &snapshot_scope)
        })
        .await
        .map_err(crate::snapshot::io)??;

        // `--detach`: do not create a branch. A sub-agent's output is meant
        // to be **reviewed**, not landed as a branch — creating branches
        // would pile up names in `git branch` that nobody knows whether to
        // delete
        let out = git(
            repo,
            &[
                "worktree",
                "add",
                "--detach",
                "--no-checkout",
                &path.to_string_lossy(),
                "HEAD",
            ],
        )
        .await?;
        if !out.is_success() {
            return Err(WorktreeError::Git(out.content));
        }

        if !scope.as_os_str().is_empty() {
            let out = git(
                &path,
                &[
                    "sparse-checkout",
                    "set",
                    "--cone",
                    "--",
                    &scope.to_string_lossy(),
                ],
            )
            .await?;
            if !out.is_success() {
                return Err(crate::snapshot::io(out.content));
            }
        }
        let restore = git(&path, &["read-tree", "--reset", "-u", &baseline]).await?;
        if !restore.is_success() {
            let _ = git(
                &root,
                &["worktree", "remove", "--force", &path.to_string_lossy()],
            )
            .await;
            return Err(crate::snapshot::io(restore.content));
        }
        let task_path = path.join(&scope);
        std::fs::create_dir_all(&task_path).map_err(crate::snapshot::io)?;
        Ok(Self {
            path: task_path,
            checkout_root: path,
            repo: root,
            scope,
            baseline,
            name,
        })
    }

    pub fn baseline_id(&self) -> &str {
        &self.baseline
    }
    pub fn checkout_root(&self) -> &Path {
        &self.checkout_root
    }
    pub fn scope(&self) -> &Path {
        &self.scope
    }

    pub async fn export_artifact(&self) -> Result<crate::WorktreeArtifact, WorktreeError> {
        let (root, scope, base_tree) = (
            self.checkout_root.clone(),
            self.scope.clone(),
            self.baseline.clone(),
        );
        tokio::task::spawn_blocking(move || {
            let result_tree = crate::snapshot::stable_capture(&root, &scope)?;
            let patch = String::from_utf8(crate::snapshot::command(
                &root,
                &[
                    "diff",
                    "--binary",
                    "--full-index",
                    "--no-ext-diff",
                    "--no-textconv",
                    &base_tree,
                    &result_tree,
                    "--",
                ],
                None,
            )?)
            .map_err(crate::snapshot::io)?;
            Ok(crate::WorktreeArtifact {
                scope,
                base_tree,
                result_tree,
                patch,
            })
        })
        .await
        .map_err(crate::snapshot::io)?
    }

    /// Apply checked dependency changes to this isolated checkout only. Git's
    /// index/worktree consistency check refuses overlapping concurrent edits.
    pub async fn apply_artifact(
        &mut self,
        artifact: &crate::WorktreeArtifact,
    ) -> Result<(), WorktreeError> {
        let (root, scope, artifact) = (
            self.checkout_root.clone(),
            self.scope.clone(),
            artifact.clone(),
        );
        let old_baseline = self.baseline.clone();
        let baseline = tokio::task::spawn_blocking(move || {
            artifact.validate(&root, &scope)?;
            if artifact.patch.is_empty() {
                return Ok(old_baseline);
            }
            // A dependency may already be present in a later node's snapshot
            // (for example, an earlier child wrote an identical report into
            // the parent before this worktree was opened). Git refuses to add
            // that path again. Skip only byte-identical tree entries whose
            // checkout and index still match our recorded baseline; preserve
            // the normal conflict check for every different path.
            let changed = crate::snapshot::command(
                &root,
                &[
                    "diff",
                    "--name-only",
                    "-z",
                    &artifact.base_tree,
                    &artifact.result_tree,
                ],
                None,
            )?;
            let mut paths = Vec::new();
            for name in changed
                .split(|byte| *byte == 0)
                .filter(|name| !name.is_empty())
            {
                let name = std::str::from_utf8(name).map_err(crate::snapshot::io)?;
                let literal = format!(":(literal){name}");
                let identical = crate::snapshot::command(
                    &root,
                    &[
                        "diff",
                        "--quiet",
                        &old_baseline,
                        &artifact.result_tree,
                        "--",
                        &literal,
                    ],
                    None,
                )
                .is_ok();
                if identical {
                    crate::snapshot::command(&root, &["diff", "--quiet", "--", &literal], None)?;
                    crate::snapshot::command(
                        &root,
                        &["diff", "--cached", "--quiet", &old_baseline, "--", &literal],
                        None,
                    )?;
                } else {
                    paths.push(literal);
                }
            }
            if paths.is_empty() {
                return Ok(old_baseline);
            }
            let mut diff_args = vec![
                "diff",
                "--binary",
                "--full-index",
                "--no-ext-diff",
                "--no-textconv",
                &artifact.base_tree,
                &artifact.result_tree,
                "--",
            ];
            diff_args.extend(paths.iter().map(String::as_str));
            let filtered_patch = crate::snapshot::command(&root, &diff_args, None)?;
            let temp = crate::snapshot::TempDir::new()?;
            let patch = temp.0.join("dependency.patch");
            std::fs::write(&patch, filtered_patch).map_err(crate::snapshot::io)?;
            let file = patch
                .to_str()
                .ok_or_else(|| crate::snapshot::io("invalid patch path"))?;
            let index = temp.0.join("baseline-index");
            crate::snapshot::command(&root, &["read-tree", &old_baseline], Some(&index))?;
            crate::snapshot::command(&root, &["apply", "--cached", file], Some(&index))?;
            let next_baseline = crate::snapshot::string(&root, &["write-tree"], Some(&index))?;
            crate::snapshot::command(&root, &["apply", "--index", "--check", file], None)?;
            crate::snapshot::command(&root, &["apply", "--index", file], None)?;
            crate::snapshot::command(
                &root,
                &[
                    "update-ref",
                    &format!("refs/modu/snapshots/{next_baseline}"),
                    &next_baseline,
                ],
                None,
            )?;
            Ok(next_baseline)
        })
        .await
        .map_err(crate::snapshot::io)??;
        self.baseline = baseline;
        Ok(())
    }

    /// The isolated working directory. Used as the sub-agent's `cwd` and permission root.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Diffstat relative to the parent repository (`git diff --stat`).
    ///
    /// Include it in the receipt so the parent session can tell whether this
    /// path actually changed anything — "done" and an empty diff are not the
    /// same thing.
    pub async fn diffstat(&self) -> String {
        match self.export_artifact().await {
            Ok(artifact) => match git(
                &self.checkout_root,
                &["diff", "--stat", &artifact.base_tree, &artifact.result_tree],
            )
            .await
            {
                Ok(out) if out.is_success() => out.content.trim().to_string(),
                _ => "(failed to read diffstat)".into(),
            },
            Err(error) => format!("(failed to capture diff: {error})"),
        }
    }

    /// Unregister this checkout. Uncommitted changes are discarded with it.
    pub async fn remove(self) -> Result<(), WorktreeError> {
        let out = git(
            &self.repo,
            &[
                "worktree",
                "remove",
                "--force",
                &self.checkout_root.to_string_lossy(),
            ],
        )
        .await?;
        if !out.is_success() {
            // Unregistered but the directory is still there (git sometimes leaves it)
            let _ = std::fs::remove_dir_all(&self.checkout_root);
            if !out.content.contains("is not a working tree") {
                return Err(WorktreeError::Git(out.content));
            }
        }
        let _ = git(&self.repo, &["worktree", "prune"]).await;
        Ok(())
    }

    /// Git's internal registration name, for logs and debugging.
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Sanitize a directory name: keep only characters that are safe in a path
/// and as a git registration name.
fn sanitize(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    // All-illegal input must not become an empty name — that would collide
    // with the worktrees root itself
    if out.trim_matches('-').is_empty() {
        out = "agent".to_string();
    }
    out.truncate(64);
    out
}

/// Add `.modu/worktrees` to this repository's `.git/info/exclude`.
///
/// Write `info/exclude` rather than `.gitignore`: the latter is a
/// **tracked file**, and editing it is a commit-content change the user
/// did not ask for. The former is private to this clone and never appears
/// in anyone's diff.
async fn ignore_worktree_dir(repo: &Path) {
    let Ok(out) = git(repo, &["rev-parse", "--git-common-dir"]).await else {
        return;
    };
    if !out.is_success() {
        return;
    }
    let dir = PathBuf::from(out.content.trim());
    // A relative path is relative to the directory passed to `-C`
    let dir = if dir.is_absolute() {
        dir
    } else {
        repo.join(dir)
    };
    let exclude = dir.join("info").join("exclude");

    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    let entry = format!("/{WORKTREE_DIR}/");
    if existing.lines().any(|l| l.trim() == entry) {
        return;
    }
    if std::fs::create_dir_all(dir.join("info")).is_err() {
        return;
    }
    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(&entry);
    next.push('\n');
    let _ = std::fs::write(&exclude, next);
}

/// Run git once. Output is truncated — failure messages can be long.
async fn git(cwd: &Path, args: &[&str]) -> Result<crate::ExecOutput, WorktreeError> {
    let script = format!(
        "git {}",
        args.iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    );
    run_shell(&script, cwd, GIT_TIMEOUT, TruncationPolicy::default())
        .await
        .map_err(|e| WorktreeError::Git(e.to_string()))
}

/// Wrap in single quotes and escape any single quotes inside.
///
/// The name comes from the model; interpolating it into a shell is command
/// injection — and the whole point of this isolation is "do not interfere
/// with each other", so allowing injection would make it pointless.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_sync(cwd: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git should be available");
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    /// Build a temporary repository with one commit.
    fn repo(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "modu-wt-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        git_sync(&p, &["init", "-q"]);
        git_sync(&p, &["config", "user.email", "t@example.com"]);
        git_sync(&p, &["config", "user.name", "t"]);
        std::fs::write(p.join("README.md"), "hello\n").unwrap();
        git_sync(&p, &["add", "-A"]);
        git_sync(&p, &["commit", "-qm", "init"]);
        p
    }

    #[tokio::test]
    async fn dirty_monorepo_snapshot_preserves_scope_and_parent_index() {
        let root = repo("snapshot");
        std::fs::create_dir_all(root.join("project")).unwrap();
        std::fs::write(root.join("project/a"), "base").unwrap();
        std::fs::write(root.join("other"), "outside base").unwrap();
        git_sync(&root, &["add", "-A"]);
        git_sync(&root, &["commit", "-qm", "baseline"]);
        std::fs::write(root.join("project/a"), "staged").unwrap();
        git_sync(&root, &["add", "project/a"]);
        std::fs::write(root.join("project/a"), "working").unwrap();
        std::fs::write(root.join("project/new"), "untracked").unwrap();
        std::fs::write(root.join("other"), "outside dirty").unwrap();
        let index = git_sync(&root, &["diff", "--cached"]);
        let wt = Worktree::create(&root.join("project"), "snapshot")
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.path().join("a")).unwrap(),
            "working"
        );
        assert_eq!(
            std::fs::read_to_string(wt.path().join("new")).unwrap(),
            "untracked"
        );
        assert_eq!(git_sync(&root, &["diff", "--cached"]), index);
        wt.remove().await.unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn dependency_artifact_is_scoped_and_rejects_conflicting_edits() {
        let root = repo("artifact");
        let source = Worktree::create(&root, "source").await.unwrap();
        let mut target = Worktree::create(&root, "target").await.unwrap();
        std::fs::write(source.path().join("README.md"), "dependency result\n").unwrap();
        std::fs::write(source.path().join("new.bin"), [0u8, 1, 2, 3, 4]).unwrap();
        let artifact = source.export_artifact().await.unwrap();
        assert!(!artifact.patch.is_empty());
        target.apply_artifact(&artifact).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(target.path().join("README.md")).unwrap(),
            "dependency result\n"
        );
        assert_eq!(
            std::fs::read(target.path().join("new.bin")).unwrap(),
            [0, 1, 2, 3, 4]
        );
        assert!(
            target.export_artifact().await.unwrap().patch.is_empty(),
            "imported dependency is a new task baseline"
        );
        let mut conflict = Worktree::create(&root, "conflict").await.unwrap();
        std::fs::write(conflict.path().join("README.md"), "local edit\n").unwrap();
        assert!(conflict.apply_artifact(&artifact).await.is_err());
        assert_eq!(
            std::fs::read_to_string(conflict.path().join("README.md")).unwrap(),
            "local edit\n"
        );
        let mut malicious = artifact.clone();
        malicious.scope = PathBuf::from("../escape");
        assert!(target.apply_artifact(&malicious).await.is_err());
        malicious = artifact;
        malicious.patch.push_str("corrupt patch");
        assert!(target.apply_artifact(&malicious).await.is_err());
        source.remove().await.unwrap();
        target.remove().await.unwrap();
        conflict.remove().await.unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn dependency_artifact_accepts_identical_existing_file_without_losing_other_edits() {
        let root = repo("identical-dependency");
        let source = Worktree::create(&root, "source").await.unwrap();
        std::fs::write(source.path().join("report.json"), "same report\n").unwrap();
        std::fs::write(source.path().join("second.json"), "another report\n").unwrap();
        let artifact = source.export_artifact().await.unwrap();

        // A later DAG node can start after an equivalent report appeared in
        // the parent workspace. Importing the same content is a no-op, while
        // unrelated local work must survive the handoff.
        std::fs::write(root.join("report.json"), "same report\n").unwrap();
        let mut target = Worktree::create(&root, "target").await.unwrap();
        std::fs::write(target.path().join("own.txt"), "own contribution\n").unwrap();
        target.apply_artifact(&artifact).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(target.path().join("report.json")).unwrap(),
            "same report\n"
        );
        assert_eq!(
            std::fs::read_to_string(target.path().join("second.json")).unwrap(),
            "another report\n"
        );
        assert_eq!(
            std::fs::read_to_string(target.path().join("own.txt")).unwrap(),
            "own contribution\n"
        );
        assert!(
            target
                .export_artifact()
                .await
                .unwrap()
                .patch
                .contains("own.txt")
        );

        let mut conflict = Worktree::create(&root, "conflict-identical").await.unwrap();
        std::fs::write(conflict.path().join("report.json"), "different report\n").unwrap();
        assert!(conflict.apply_artifact(&artifact).await.is_err());
        assert_eq!(
            std::fs::read_to_string(conflict.path().join("report.json")).unwrap(),
            "different report\n"
        );

        source.remove().await.unwrap();
        target.remove().await.unwrap();
        conflict.remove().await.unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn dependency_import_preserves_own_changes_and_distinct_delta_identity() {
        let root = repo("preserve-own-artifact");
        let source = Worktree::create(&root, "source").await.unwrap();
        let mut target = Worktree::create(&root, "target").await.unwrap();
        std::fs::write(target.path().join("own.txt"), "own contribution").unwrap();
        let empty = source.export_artifact().await.unwrap();
        target.apply_artifact(&empty).await.unwrap();
        assert!(
            target
                .export_artifact()
                .await
                .unwrap()
                .patch
                .contains("own.txt")
        );
        std::fs::write(source.path().join("dependency.txt"), "dependency").unwrap();
        let dependency = source.export_artifact().await.unwrap();
        target.apply_artifact(&dependency).await.unwrap();
        let own = target.export_artifact().await.unwrap();
        assert!(own.patch.contains("own.txt"));
        assert!(!own.patch.contains("dependency.txt"));
        let mut clean = Worktree::create(&root, "clean").await.unwrap();
        clean.apply_artifact(&dependency).await.unwrap();
        let empty_after_dependency = clean.export_artifact().await.unwrap();
        assert_eq!(dependency.result_tree, empty_after_dependency.result_tree);
        assert_ne!(dependency.id(), empty_after_dependency.id());
        source.remove().await.unwrap();
        target.remove().await.unwrap();
        clean.remove().await.unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn names_are_sanitized_into_safe_path_segments() {
        // Names come from the model. A slash would create an extra directory,
        // and a space would split into two arguments when the command is built
        assert_eq!(sanitize("agent 1"), "agent-1");
        assert_eq!(sanitize("a/b/c"), "a-b-c");
        assert_eq!(sanitize("../../etc"), "------etc");
        assert_eq!(
            sanitize("..."),
            "agent",
            "all-illegal input needs a fallback name"
        );
        assert_eq!(sanitize(""), "agent");
    }

    #[test]
    fn shell_quoting_survives_quotes_and_metacharacters() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("a b"), "'a b'");
        // Single quote is the only character that needs a special case: close, escape, reopen
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("$(rm -rf /)"), "'$(rm -rf /)'");
    }

    #[test]
    fn a_sanitized_name_cannot_escape_the_worktree_directory() {
        // This is the **point** of the previous test: whatever name the model
        // supplies, the resulting path must still sit under `.modu/worktrees/`
        let root = PathBuf::from("/repo").join(WORKTREE_DIR);
        for evil in ["../../etc", "..", "a/../../b", "/abs/path", "./x"] {
            let p = root.join(sanitize(evil));
            assert!(
                p.starts_with(&root),
                "name {evil:?} escaped the worktree directory after sanitizing: {}",
                p.display()
            );
        }
    }

    #[tokio::test]
    async fn a_created_worktree_is_a_separate_checkout_sharing_the_repo() {
        let repo = repo("create");
        let wt = Worktree::create(&repo, "agent-1")
            .await
            .expect("should be able to create");

        assert!(
            wt.path().join("README.md").exists(),
            "should be a full checkout"
        );
        // Writes in the checkout must not be visible in the parent repo
        std::fs::write(wt.path().join("new.txt"), "x").unwrap();
        assert!(
            !repo.join("new.txt").exists(),
            "isolation failed: the edit leaked into the parent repo"
        );
        assert!(repo.join("README.md").exists());

        let stat = wt.diffstat().await;
        assert!(
            stat.contains("new.txt"),
            "diffstat should mention the new file: {stat}"
        );

        wt.remove().await.expect("cleanup should succeed");
        assert!(!repo.join(WORKTREE_DIR).join("agent-1").exists());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn two_worktrees_do_not_see_each_other() {
        // The reason this exists: two concurrent tasks each edit their own
        // copy, and neither should overwrite the other
        let repo = repo("parallel");
        let a = Worktree::create(&repo, "a").await.unwrap();
        let b = Worktree::create(&repo, "b").await.unwrap();
        assert_ne!(a.path(), b.path());

        std::fs::write(a.path().join("README.md"), "from a\n").unwrap();
        std::fs::write(b.path().join("README.md"), "from b\n").unwrap();

        assert_eq!(
            std::fs::read_to_string(a.path().join("README.md")).unwrap(),
            "from a\n"
        );
        assert_eq!(
            std::fs::read_to_string(b.path().join("README.md")).unwrap(),
            "from b\n"
        );
        // Parent repository stays as it was
        assert_eq!(
            std::fs::read_to_string(repo.join("README.md")).unwrap(),
            "hello\n"
        );

        a.remove().await.unwrap();
        b.remove().await.unwrap();
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn the_worktree_directory_is_hidden_from_the_parent_status() {
        // Without ignoring it, the parent session's `git status` fills with
        // untracked files, and the agent uses status to judge "what did I change"
        let repo = repo("ignored");
        let wt = Worktree::create(&repo, "agent").await.unwrap();
        let status = git_sync(&repo, &["status", "--porcelain"]);
        assert!(
            !status.contains(WORKTREE_DIR),
            "worktree directory showed up in the parent repo's status: {status}"
        );
        wt.remove().await.unwrap();
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn duplicate_worktree_name_never_discards_existing_work() {
        let repo = repo("stale");
        let first = Worktree::create(&repo, "agent").await.unwrap();
        std::fs::write(first.path().join("leftover.txt"), "valuable").unwrap();
        assert!(Worktree::create(&repo, "agent").await.is_err());
        assert_eq!(
            std::fs::read_to_string(first.path().join("leftover.txt")).unwrap(),
            "valuable"
        );
        first.remove().await.unwrap();
        let _ = std::fs::remove_dir_all(repo);
    }

    #[tokio::test]
    async fn a_directory_that_is_not_a_repository_says_how_to_proceed() {
        let mut p = std::env::temp_dir();
        p.push(format!("modu-wt-norepo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();

        let err = Worktree::create(&p, "x").await.unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, WorktreeError::NotARepository(_)));
        // The error must say **what to do**, or the model will just retry the same call
        assert!(
            msg.contains("drop isolation"),
            "error does not offer a way out: {msg}"
        );
        let _ = std::fs::remove_dir_all(&p);
    }

    #[tokio::test]
    async fn an_empty_repository_is_refused_before_touching_the_disk() {
        let mut p = std::env::temp_dir();
        p.push(format!("modu-wt-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        git_sync(&p, &["init", "-q"]);

        let err = Worktree::create(&p, "x").await.unwrap_err();
        assert!(matches!(err, WorktreeError::NoCommits), "actual: {err}");
        assert!(
            !p.join(WORKTREE_DIR).exists(),
            "an empty repo should be refused **before** creating the directory, so no debris is left"
        );
        let _ = std::fs::remove_dir_all(&p);
    }
}
