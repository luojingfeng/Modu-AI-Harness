//! Read-only Git diff snapshots. No shell, external diff, textconv, or project writes.
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub const MAX_DIFF_BYTES: usize = 8 * 1024 * 1024;
const MAX_FILES: usize = 20_000;
const MAX_LINES: usize = 100_000;
const MAX_LINE_BYTES: usize = 32 * 1024;
#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";
#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeArea {
    Staged,
    Unstaged,
    Untracked,
}
impl ChangeArea {
    pub fn label(self) -> &'static str {
        match self {
            Self::Staged => "已暂存",
            Self::Unstaged => "未暂存",
            Self::Untracked => "未跟踪",
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub old_path: Option<String>,
    pub area: ChangeArea,
    pub status: String,
}
#[derive(Debug, Clone)]
pub struct ChangeSet {
    pub root: PathBuf,
    pub scope: PathBuf,
    pub files: Vec<ChangedFile>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Meta,
    Hunk,
    Context,
    Addition,
    Deletion,
}
#[derive(Debug, Clone)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub text: String,
}
#[derive(Debug, Clone)]
pub struct DiffDocument {
    pub file: ChangedFile,
    pub raw_patch: String,
    pub lines: Vec<DiffLine>,
    pub binary: bool,
    pub notice: Option<String>,
    pub additions: usize,
    pub deletions: usize,
}

fn bounded_read(mut reader: impl Read) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    (&mut reader)
        .take(MAX_DIFF_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    git_inner(root, args, true)
}

fn git_inner(root: &Path, args: &[&str], disable_filters: bool) -> Result<Vec<u8>, String> {
    let mut command = Command::new("git");
    command.arg("--no-pager").args([
        "--literal-pathspecs",
        "-c",
        "core.quotePath=false",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "color.ui=false",
        "-c",
        "diff.external=",
    ]);
    if disable_filters {
        // Even `git status` can invoke a configured clean/process filter. Neutralize
        // those helpers too, so opening a project cannot run its configured code.
        let config = git_inner(
            root,
            &[
                "config",
                "--null",
                "--name-only",
                "--get-regexp",
                r"^filter\..*\.(clean|process)$",
            ],
            false,
        )?;
        for key in config.split(|b| *b == 0).filter(|s| !s.is_empty()) {
            let key = std::str::from_utf8(key).map_err(|_| "Git filter config key is not UTF-8")?;
            command.arg("-c").arg(format!("{key}="));
        }
    }
    let mut child = command
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("无法运行 Git：{e}"))?;
    let stdout = child.stdout.take().ok_or("Git stdout unavailable")?;
    let stderr = child.stderr.take().ok_or("Git stderr unavailable")?;
    let out = std::thread::spawn(move || bounded_read(stdout));
    let err = std::thread::spawn(move || bounded_read(stderr));
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Git 查询超过 15 秒或进程异常；未修改项目".into());
            }
        }
    };
    let output = out
        .join()
        .map_err(|_| "Git output reader failed")?
        .map_err(|e| e.to_string())?;
    let error = err
        .join()
        .map_err(|_| "Git error reader failed")?
        .map_err(|e| e.to_string())?;
    if output.len() > MAX_DIFF_BYTES || error.len() > MAX_DIFF_BYTES {
        return Err(
            "Diff 超过 8 MiB 安全显示上限；未截断展示，请使用外部编辑器检查此文件。".into(),
        );
    }
    if !status.success()
        && !((args.contains(&"--no-index") || args.contains(&"--get-regexp"))
            && status.code() == Some(1))
    {
        return Err(format!(
            "Git 查询失败：{}",
            String::from_utf8_lossy(&error).trim()
        ));
    }
    Ok(output)
}

fn utf8(bytes: Vec<u8>) -> Result<String, String> {
    String::from_utf8(bytes)
        .map_err(|_| "内容不是 UTF-8 文本；请使用支持该编码的外部编辑器，未进行有损转换。".into())
}

fn checked_text(bytes: Vec<u8>) -> Result<String, String> {
    let text = utf8(bytes)?;
    if text.split_terminator('\n').count() > MAX_LINES {
        return Err("Diff 超过 100000 行安全显示上限；未截断展示，请使用外部编辑器。".into());
    }
    if text
        .split_terminator('\n')
        .any(|line| line.len() > MAX_LINE_BYTES)
    {
        return Err("Diff 存在超过 32 KiB 的单行；未截断展示，请使用外部编辑器。".into());
    }
    Ok(text)
}

pub fn load_changes(workspace: &Path) -> Result<ChangeSet, String> {
    let root = utf8(git(workspace, &["rev-parse", "--show-toplevel"])?)?;
    let root = PathBuf::from(root.strip_suffix('\n').unwrap_or(&root));
    let scope = workspace.canonicalize().map_err(|e| e.to_string())?;
    let canonical_root = root.canonicalize().map_err(|e| e.to_string())?;
    let relative = scope
        .strip_prefix(&canonical_root)
        .map_err(|_| "所选目录不在Git工作区内")?;
    let scope_path = if relative.as_os_str().is_empty() {
        "."
    } else {
        relative.to_str().ok_or("目录路径不是UTF-8")?
    };
    let status = git(
        &root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
            "--",
            scope_path,
        ],
    )?;
    let mut records = status.split(|b| *b == 0).filter(|r| !r.is_empty());
    let mut files = Vec::new();
    while let Some(record) = records.next() {
        if record.len() < 4 || record[2] != b' ' {
            return Err("无法解析 Git 状态记录".into());
        }
        let path = utf8(record[3..].to_vec())?;
        let old_path = if record[..2].iter().any(|c| *c == b'R' || *c == b'C') {
            Some(utf8(
                records.next().ok_or("Git 重命名记录缺少源路径")?.to_vec(),
            )?)
        } else {
            None
        };
        if &record[..2] == b"??" {
            files.push(ChangedFile {
                path,
                old_path,
                area: ChangeArea::Untracked,
                status: "?".into(),
            });
        } else {
            for (index, area) in [(0, ChangeArea::Staged), (1, ChangeArea::Unstaged)] {
                if record[index] != b' ' && record[index] != b'!' {
                    files.push(ChangedFile {
                        path: path.clone(),
                        old_path: if record[index] == b'R' || record[index] == b'C' {
                            old_path.clone()
                        } else {
                            None
                        },
                        area,
                        status: (record[index] as char).to_string(),
                    });
                }
            }
        }
        if files.len() > MAX_FILES {
            return Err("变更超过 20000 项安全显示上限；请选择更小的仓库。".into());
        }
    }
    Ok(ChangeSet { root, scope, files })
}

fn safe_path(path: &str) -> Result<(), String> {
    if path.is_empty()
        || Path::new(path)
            .components()
            .any(|p| !matches!(p, std::path::Component::Normal(_)))
    {
        return Err("变更文件路径必须为仓库内相对路径".into());
    }
    Ok(())
}

fn worktree_bytes(root: &Path, path: &str) -> Result<Vec<u8>, String> {
    let path = root.join(path);
    let metadata = path
        .symlink_metadata()
        .map_err(|e| format!("无法读取文件：{e}"))?;
    let parent = path
        .parent()
        .ok_or("文件无父目录")?
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let canonical_root = root.canonicalize().map_err(|e| e.to_string())?;
    if !parent.starts_with(canonical_root) {
        return Err("文件父目录指向仓库外，未读取".into());
    }
    if metadata.file_type().is_symlink() {
        return Ok(std::fs::read_link(path)
            .map_err(|e| e.to_string())?
            .as_os_str()
            .to_string_lossy()
            .as_bytes()
            .to_vec());
    }
    if !metadata.is_file() {
        return Err("此项目不是常规文件（可能为子模块），请在其仓库中查看完整 Diff。".into());
    }
    if metadata.len() > MAX_DIFF_BYTES as u64 {
        return Err("文件超过 8 MiB 安全显示上限；未截断展示。".into());
    }
    let bytes = bounded_read(std::fs::File::open(path).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_DIFF_BYTES {
        return Err("文件超过 8 MiB 安全显示上限；未截断展示。".into());
    }
    Ok(bytes)
}

fn parse_patch(text: &str) -> Result<Vec<DiffLine>, String> {
    let mut lines = Vec::new();
    let (mut old, mut new) = (0usize, 0usize);
    let mut in_hunk = false;
    for line in text.split_terminator('\n') {
        let (kind, old_line, new_line, content) = if line.starts_with("@@ ") {
            let mut parts = line.split_whitespace();
            parts.next();
            let start = |part: Option<&str>| -> Result<usize, String> {
                part.and_then(|p| p.get(1..))
                    .and_then(|p| p.split(',').next())
                    .and_then(|p| p.parse().ok())
                    .ok_or("无法解析 Diff hunk 行号".into())
            };
            old = start(parts.next())?;
            new = start(parts.next())?;
            in_hunk = true;
            (LineKind::Hunk, None, None, line)
        } else if in_hunk && line.starts_with('+') {
            let n = new;
            new += 1;
            (LineKind::Addition, None, Some(n), &line[1..])
        } else if in_hunk && line.starts_with('-') {
            let n = old;
            old += 1;
            (LineKind::Deletion, Some(n), None, &line[1..])
        } else if in_hunk && line.starts_with(' ') {
            let (o, n) = (old, new);
            old += 1;
            new += 1;
            (LineKind::Context, Some(o), Some(n), &line[1..])
        } else {
            if line.starts_with("diff --git") {
                in_hunk = false;
            }
            (LineKind::Meta, None, None, line)
        };
        lines.push(DiffLine {
            kind,
            old_line,
            new_line,
            text: content.to_string(),
        });
    }
    Ok(lines)
}

pub fn load_diff(
    root: &Path,
    file: &ChangedFile,
    full_context: bool,
) -> Result<DiffDocument, String> {
    safe_path(&file.path)?;
    if let Some(old) = &file.old_path {
        safe_path(old)?;
    }
    let mut doc = DiffDocument {
        file: file.clone(),
        raw_patch: String::new(),
        lines: Vec::new(),
        binary: false,
        notice: None,
        additions: 0,
        deletions: 0,
    };
    if file.status == "U" {
        doc.notice = Some("存在合并冲突：请先在编辑器处理冲突；此视图不执行解决或回滚。".into());
    }
    if file.area == ChangeArea::Untracked {
        let bytes = worktree_bytes(root, &file.path)?;
        doc.binary = bytes.contains(&0);
        if doc.binary {
            doc.notice = Some("二进制文件：不进行文本 Diff。".into());
        }
        let patch = checked_text(git(
            root,
            &[
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--",
                NULL_DEVICE,
                &file.path,
            ],
        )?)?;
        doc.binary |= patch
            .lines()
            .any(|line| line.starts_with("Binary files ") || line == "GIT binary patch");
        if doc.binary {
            doc.notice = Some("二进制文件：不进行文本 Diff。".into());
        }
        doc.lines = parse_patch(&patch)?;
        doc.raw_patch = patch;
    } else {
        let mut args = vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--find-renames",
            "--submodule=short",
            "--ignore-submodules=none",
            if full_context {
                "--unified=1000000"
            } else {
                "--unified=3"
            },
        ];
        if file.area == ChangeArea::Staged {
            args.push("--cached");
        }
        args.push("--");
        args.push(&file.path);
        if let Some(old) = &file.old_path {
            args.push(old);
        }
        let patch = checked_text(git(root, &args)?)?;
        if patch.lines().any(|line| line.starts_with("@@@")) {
            return Err("此文件存在合并冲突，尚不支持多父 combined Diff；请在编辑器查看。".into());
        }
        doc.binary = patch
            .lines()
            .any(|l| l.starts_with("Binary files ") || l == "GIT binary patch");
        doc.lines = parse_patch(&patch)?;
        doc.raw_patch = patch;
        if doc.binary {
            doc.notice = Some("二进制内容已变更；不能以文本显示。".into());
        }
        // A pure rename/mode change has no hunk; full context still exposes its complete text.
        if full_context
            && !doc.binary
            && !doc.lines.iter().any(|l| l.kind == LineKind::Hunk)
            && file.status != "D"
        {
            let bytes = if file.area == ChangeArea::Staged {
                git(
                    root,
                    &[
                        "show",
                        "--no-ext-diff",
                        "--no-textconv",
                        &format!(":{}", file.path),
                    ],
                )?
            } else {
                worktree_bytes(root, &file.path)?
            };
            if bytes.contains(&0) {
                doc.binary = true;
                doc.notice = Some("二进制文件：不进行文本展示。".into());
            } else {
                let text = checked_text(bytes)?;
                doc.lines.push(DiffLine {
                    kind: LineKind::Meta,
                    old_line: None,
                    new_line: None,
                    text: "完整文件 · 内容未变（路径或文件模式变更）".into(),
                });
                for (index, line) in text.split_terminator('\n').enumerate() {
                    doc.lines.push(DiffLine {
                        kind: LineKind::Context,
                        old_line: Some(index + 1),
                        new_line: Some(index + 1),
                        text: line.into(),
                    });
                }
            }
        }
    }
    doc.additions = doc
        .lines
        .iter()
        .filter(|l| l.kind == LineKind::Addition)
        .count();
    doc.deletions = doc
        .lines
        .iter()
        .filter(|l| l.kind == LineKind::Deletion)
        .count();
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};
    struct Fixture(std::path::PathBuf);
    impl Fixture {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("modu-diff-{name}-{}", std::process::id()));
            fs::create_dir(&path).unwrap();
            let f = Self(path);
            f.git(&["init", "-q"]);
            f.git(&["config", "user.email", "qa@invalid.test"]);
            f.git(&["config", "user.name", "Modu QA"]);
            f
        }
        fn git(&self, args: &[&str]) {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&self.0)
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn distinguishes_staged_unstaged_untracked_and_preserves_unicode_paths() {
        let f = Fixture::new("areas");
        fs::write(f.0.join("中文 space.txt"), "one\ntwo\nthree\n").unwrap();
        f.git(&["add", "."]);
        f.git(&["commit", "-qm", "baseline"]);
        fs::write(f.0.join("中文 space.txt"), "one\nstaged\nthree\n").unwrap();
        f.git(&["add", "."]);
        fs::write(f.0.join("中文 space.txt"), "one\nworking\nthree\n").unwrap();
        fs::write(f.0.join("--untracked 中文.txt"), "new\n").unwrap();
        let changes = load_changes(&f.0).unwrap();
        assert_eq!(changes.files.len(), 3);
        let staged = changes
            .files
            .iter()
            .find(|x| x.area == ChangeArea::Staged)
            .unwrap();
        let diff = load_diff(&changes.root, staged, false).unwrap();
        assert!(
            diff.lines.iter().any(|l| l.kind == LineKind::Addition
                && l.text == "staged"
                && l.new_line == Some(2))
        );
        let working = changes
            .files
            .iter()
            .find(|x| x.area == ChangeArea::Unstaged)
            .unwrap();
        assert!(
            load_diff(&changes.root, working, false)
                .unwrap()
                .lines
                .iter()
                .any(|l| l.kind == LineKind::Deletion && l.text == "staged")
        );
        let untracked = changes
            .files
            .iter()
            .find(|x| x.area == ChangeArea::Untracked)
            .unwrap();
        assert_eq!(
            load_diff(&changes.root, untracked, false)
                .unwrap()
                .additions,
            1
        );
    }
    #[test]
    fn rename_delete_binary_and_full_context_are_real_git_results() {
        let f = Fixture::new("variants");
        fs::write(f.0.join("old.txt"), "same\n").unwrap();
        fs::write(f.0.join("gone.txt"), "gone\n").unwrap();
        fs::write(
            f.0.join("large.txt"),
            (1..=100).map(|n| format!("line {n}\n")).collect::<String>(),
        )
        .unwrap();
        f.git(&["add", "."]);
        f.git(&["commit", "-qm", "baseline"]);
        f.git(&["mv", "old.txt", "new 中文.txt"]);
        fs::remove_file(f.0.join("gone.txt")).unwrap();
        fs::write(f.0.join("binary.bin"), [0u8, 1, 2]).unwrap();
        fs::write(
            f.0.join("large.txt"),
            (1..=100)
                .map(|n| {
                    if n == 50 {
                        "CHANGED\n".into()
                    } else {
                        format!("line {n}\n")
                    }
                })
                .collect::<String>(),
        )
        .unwrap();
        let changes = load_changes(&f.0).unwrap();
        let rename = changes.files.iter().find(|x| x.status == "R").unwrap();
        assert_eq!(rename.old_path.as_deref(), Some("old.txt"));
        assert!(
            load_diff(&changes.root, rename, true)
                .unwrap()
                .lines
                .iter()
                .any(|l| l.text == "same")
        );
        let deleted = changes.files.iter().find(|x| x.status == "D").unwrap();
        assert_eq!(
            load_diff(&changes.root, deleted, false).unwrap().deletions,
            1
        );
        let binary = changes
            .files
            .iter()
            .find(|x| x.path == "binary.bin")
            .unwrap();
        assert!(load_diff(&changes.root, binary, false).unwrap().binary);
        let large = changes
            .files
            .iter()
            .find(|x| x.path == "large.txt")
            .unwrap();
        let compact = load_diff(&changes.root, large, false).unwrap();
        let full = load_diff(&changes.root, large, true).unwrap();
        assert!(compact.lines.len() < full.lines.len());
        assert!(
            full.lines
                .iter()
                .any(|l| l.old_line == Some(100) && l.new_line == Some(100))
        );
    }
    #[test]
    fn git_helpers_are_disabled_and_no_project_files_are_written() {
        let f = Fixture::new("helpers");
        fs::write(f.0.join(".gitattributes"), "*.txt filter=qa diff=qa\n").unwrap();
        fs::write(f.0.join("code.txt"), "before\n").unwrap();
        f.git(&["add", "."]);
        f.git(&["commit", "-qm", "baseline"]);
        f.git(&["config", "filter.qa.clean", "touch clean-executed"]);
        f.git(&["config", "diff.qa.textconv", "touch textconv-executed"]);
        f.git(&["config", "diff.external", "touch external-executed"]);
        fs::write(f.0.join("code.txt"), "after\n").unwrap();
        let changes = load_changes(&f.0).unwrap();
        let file = changes.files.iter().find(|f| f.path == "code.txt").unwrap();
        assert!(
            load_diff(&changes.root, file, false)
                .unwrap()
                .raw_patch
                .contains("+after")
        );
        for marker in ["clean-executed", "textconv-executed", "external-executed"] {
            assert!(!f.0.join(marker).exists(), "helper executed: {marker}");
        }
    }
    #[test]
    fn scope_never_lists_sibling_project_and_patch_keeps_original_metadata() {
        let f = Fixture::new("scope");
        fs::create_dir(f.0.join("project")).unwrap();
        fs::create_dir(f.0.join("private")).unwrap();
        fs::write(f.0.join("project/code.txt"), "old").unwrap();
        fs::write(f.0.join("private/secret.txt"), "outside").unwrap();
        f.git(&["add", "."]);
        f.git(&["commit", "-qm", "baseline"]);
        fs::write(f.0.join("project/code.txt"), "new").unwrap();
        fs::write(f.0.join("private/secret.txt"), "private update").unwrap();
        let changes = load_changes(&f.0.join("project")).unwrap();
        assert_eq!(changes.files.len(), 1);
        assert_eq!(changes.files[0].path, "project/code.txt");
        let doc = load_diff(&changes.root, &changes.files[0], false).unwrap();
        let expected = utf8(
            git(
                &changes.root,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--find-renames",
                    "--submodule=short",
                    "--ignore-submodules=none",
                    "--unified=3",
                    "--",
                    "project/code.txt",
                ],
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(doc.raw_patch, expected);
        assert!(doc.raw_patch.contains("\\ No newline at end of file"));
    }
    #[test]
    fn line_limits_and_invalid_encoding_are_explicit_not_truncated() {
        assert!(
            checked_text(vec![b'x'; MAX_LINE_BYTES + 1])
                .unwrap_err()
                .contains("32 KiB")
        );
        assert!(
            checked_text(vec![b'\n'; MAX_LINES + 1])
                .unwrap_err()
                .contains("100000")
        );
        assert!(checked_text(vec![0xff]).unwrap_err().contains("UTF-8"));
        let rows = parse_patch(
            "@@ -8,2 +9,3 @@\n context\n-old\n+new\n+++code\n\\ No newline at end of file\n",
        )
        .unwrap();
        assert_eq!(rows[1].old_line, Some(8));
        assert_eq!(rows[1].new_line, Some(9));
        assert_eq!(rows[4].text, "++code");
        assert_eq!(rows[4].new_line, Some(11));
        assert_eq!(rows[5].kind, LineKind::Meta);
    }
    #[test]
    #[cfg(unix)]
    fn symlink_is_shown_as_link_not_followed_outside_workspace() {
        let f = Fixture::new("symlink");
        std::os::unix::fs::symlink("/etc/hosts", f.0.join("link.txt")).unwrap();
        let changes = load_changes(&f.0).unwrap();
        let doc = load_diff(&changes.root, &changes.files[0], true).unwrap();
        assert!(doc.raw_patch.contains("new file mode 120000"));
        assert!(doc.lines.iter().any(|l| l.text == "/etc/hosts"));
        assert!(!doc.raw_patch.contains("localhost"));
    }
    #[test]
    fn non_git_and_oversized_files_fail_explicitly() {
        let f = Fixture::new("limits");
        let file = fs::File::create(f.0.join("huge.txt")).unwrap();
        file.set_len(MAX_DIFF_BYTES as u64 + 1).unwrap();
        let changes = load_changes(&f.0).unwrap();
        assert!(
            load_diff(&changes.root, &changes.files[0], true)
                .unwrap_err()
                .contains("8 MiB")
        );
        assert!(load_changes(Path::new("/")).is_err());
    }
}
