//! Conservative file-path selection for a first-turn runtime read.
//! File bytes stay in a tool result, never in the user's instruction block.

use std::path::Path;

const MAX_FILES: usize = 4;
const MAX_FILE_BYTES: u64 = 8 * 1024;
const MAX_TOTAL_BYTES: u64 = 20 * 1024;
const MAX_AUDIT_FILES: usize = 16;
const READ_ONLY_JOB_PREFIX: &str = "This job has enforced read-only tools. Bash, Verify, Write, Edit and Process are unavailable; do not call or search for them. Use the available read tools and line-numbered receipts for evidence. If the inspection is complete, report its limits without treating unavailable runtime checks as unfinished work.\n\n";

const PREPENDED_TOOL_PREFIX: &str = "在原任务的其他工具步骤前，额外使用";

fn ordered_task_start(text: &str) -> Option<&str> {
    let text = text.trim_start();
    if text.starts_with(PREPENDED_TOOL_PREFIX) {
        return Some(text);
    }
    let start = text.find(PREPENDED_TOOL_PREFIX)?;
    let advisory = text[..start].trim_end();
    // A short advisory that explicitly says it does not change tool order
    // can precede the task. Any earlier tool instruction remains an ordering
    // barrier and must not be silently skipped.
    if advisory.chars().count() > 220
        || !advisory.ends_with('。')
        || !advisory.contains("不改变")
        || !advisory.contains("执行顺序")
        || ["ReadMany", "Search", "Glob", "Read", "先用", "开始时"]
            .iter()
            .any(|name| advisory.contains(name))
    {
        return None;
    }
    Some(&text[start..])
}

/// A user's new first action overrides a later "start with" instruction in
/// the original task. Keep this as a model-selected action, not a host prefetch.
pub(super) fn prepended_first_tool(text: &str) -> Option<&'static str> {
    let first_sentence = ordered_task_start(text)?
        .strip_prefix(PREPENDED_TOOL_PREFIX)?
        .trim_start()
        .split_once('。')?
        .0;
    let first_sentence = first_sentence
        .strip_prefix("一次 ")
        .unwrap_or(first_sentence);
    if first_sentence.chars().count() > 320 {
        return None;
    }
    ["ReadMany", "Search", "Glob", "Read"]
        .into_iter()
        .find(|name| {
            first_sentence
                .strip_prefix(name)
                .is_some_and(|tail| tail.starts_with(' ') || tail.starts_with('，'))
        })
}

pub(super) fn prepended_glob_pattern(text: &str) -> Option<String> {
    if prepended_first_tool(text) != Some("Glob") {
        return None;
    }
    let first_sentence = ordered_task_start(text)?
        .strip_prefix(PREPENDED_TOOL_PREFIX)?
        .split_once('。')?
        .0;
    let (_, quoted) = first_sentence.split_once("pattern=\"")?;
    let (pattern, after) = quoted.split_once('"')?;
    if pattern.is_empty()
        || pattern.chars().count() > 256
        || pattern.chars().any(char::is_control)
        || (!after.is_empty()
            && !after
                .chars()
                .next()
                .is_some_and(|ch| ch.is_whitespace() || ['，', ',', '；', ';'].contains(&ch)))
    {
        return None;
    }
    Some(pattern.to_string())
}

pub(super) fn prepended_readmany_paths(text: &str, cwd: &Path) -> Vec<String> {
    if prepended_first_tool(text) != Some("ReadMany") {
        return Vec::new();
    }
    let Some(first_sentence) =
        ordered_task_start(text).and_then(|task| task.split_once('。').map(|(first, _)| first))
    else {
        return Vec::new();
    };
    let Some(rest) = first_sentence
        .strip_prefix(PREPENDED_TOOL_PREFIX)
        .map(str::trim_start)
        .map(|first| first.strip_prefix("一次 ").unwrap_or(first))
        .and_then(|first| first.strip_prefix("ReadMany 同批读取"))
    else {
        return Vec::new();
    };
    selected_initial_readmany_paths(&format!("用 ReadMany 同时读取{rest}，完成。"), cwd)
}

/// The first requested operation is already an exact ReadMany. Perform only
/// that first clause before asking the model, leaving later tool ordering to it.
pub(super) fn selected_initial_readmany_paths(text: &str, cwd: &Path) -> Vec<String> {
    let text = text.trim_start();
    let task = if let Some(wrapped) = text.strip_prefix(READ_ONLY_JOB_PREFIX) {
        if let Some(goal) = wrapped.strip_prefix("Goal: ") {
            let Some((goal, _)) = goal.split_once("\nConstraints:") else {
                return Vec::new();
            };
            let Some((_, repeated)) = wrapped.split_once("\nYour task:\n") else {
                return Vec::new();
            };
            if !repeated.starts_with(goal) {
                return Vec::new();
            }
            goal
        } else {
            wrapped
        }
    } else {
        text
    };
    // A child may prepend a read-only location note before the first actual
    // tool instruction. It does not change the requested tool order.
    let task = task
        .strip_prefix("在共享工作区中只读检查。")
        .unwrap_or(task)
        .trim_start();
    let Some((rest, delimiter)) = [
        ("用ReadMany同时读取", '，'),
        ("用 ReadMany 同时读取", '，'),
        ("请先用ReadMany同时读取", '，'),
        ("请先用 ReadMany 同时读取", '，'),
        ("先用ReadMany同时读取", '，'),
        ("先用 ReadMany 同时读取", '，'),
        ("开始时请实际调用一次ReadMany，在同一批文件中读取", '；'),
        ("First use ReadMany to read ", ';'),
        ("First, use ReadMany to read ", ';'),
        ("Start by using ReadMany to read ", ';'),
    ]
    .into_iter()
    .find_map(|(prefix, delimiter)| task.strip_prefix(prefix).map(|rest| (rest, delimiter))) else {
        return Vec::new();
    };
    let lower = text.to_ascii_lowercase();
    if [
        "不要读取",
        "禁止读取",
        "不得读取",
        "do not read",
        "don't read",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return Vec::new();
    }
    let Some((first_clause, _)) = rest.split_once(delimiter) else {
        return Vec::new();
    };
    let bytes = first_clause.as_bytes();
    let mut requested = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        if !path_byte(bytes[pos]) {
            pos += 1;
            continue;
        }
        let start = pos;
        while pos < bytes.len() && path_byte(bytes[pos]) {
            pos += 1;
        }
        let token = &first_clause[start..pos];
        if token.contains('/') || token.contains('.') {
            if !valid_relative_file(token) || requested.contains(&token) {
                return Vec::new();
            }
            requested.push(token);
        }
    }
    if !(2..=MAX_FILES).contains(&requested.len()) {
        return Vec::new();
    }
    let selected = collect_candidates(first_clause, cwd);
    if selected.len() != requested.len()
        || !selected
            .iter()
            .zip(requested)
            .all(|((path, explicit), named)| *explicit && path == named)
    {
        return Vec::new();
    }
    selected.into_iter().map(|(path, _)| path).collect()
}

pub(super) fn selected_paths(text: &str, cwd: &Path) -> Vec<String> {
    let candidates = collect_candidates(text, cwd);
    if candidates.iter().filter(|(_, explicit)| *explicit).count() >= 2 {
        candidates.into_iter().map(|(path, _)| path).collect()
    } else {
        Vec::new()
    }
}

/// For an open-ended repository audit, a single named file and a bounded
/// inventory replace the first model round spent discovering what to inspect.
/// This never runs when the user prescribed a tool sequence.
pub(super) fn selected_audit_path(text: &str, cwd: &Path) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let audit = lower.contains("审计") || has_word(&lower, "audit") || has_word(&lower, "review");
    let repository = lower.contains("仓库")
        || lower.contains("项目")
        || has_word(&lower, "repository")
        || has_word(&lower, "repo")
        || has_word(&lower, "project");
    if !audit || !repository || lower.contains("glob") || lower.contains("search") {
        return None;
    }
    let mut explicit = collect_candidates(text, cwd)
        .into_iter()
        .filter_map(|(path, explicit)| explicit.then_some(path));
    let path = explicit.next()?;
    explicit.next().is_none().then_some(path)
}

/// Read the whole inventory only when Glob proved that this is a small,
/// complete, local file set. Otherwise retain the named-contract prefetch.
pub(super) fn bounded_audit_paths(
    inventory: &str,
    named_path: &str,
    cwd: &Path,
    may_read: impl Fn(&Path) -> bool,
) -> Option<Vec<String>> {
    let (listing, metadata) = inventory.trim_end().rsplit_once("\n[matches: ")?;
    let count = metadata.split(';').next()?.parse::<usize>().ok()?;
    if !metadata.ends_with("scan capped: false]") || !(2..=MAX_AUDIT_FILES).contains(&count) {
        return None;
    }
    let paths: Vec<_> = listing.lines().collect();
    if paths.len() != count || !paths.contains(&named_path) {
        return None;
    }
    let root = cwd.canonicalize().ok()?;
    let mut total_bytes = 0u64;
    for path in &paths {
        if path.len() > 128
            || !path.contains('.')
            || path
                .split('/')
                .any(|part| part.is_empty() || part.starts_with('.'))
            || path.starts_with('/')
            || path.contains('\\')
        {
            return None;
        }
        let file = cwd.join(path);
        // The display-size probe reads bytes. Apply the same read permission
        // boundary before that probe, not only before the eventual ReadMany.
        if !may_read(&file) {
            return None;
        }
        let meta = std::fs::symlink_metadata(&file).ok()?;
        if !meta.file_type().is_file()
            || !file.canonicalize().ok()?.starts_with(&root)
            || meta.len() > MAX_FILE_BYTES
        {
            return None;
        }
        // ReadMany shares its 12 KiB display allowance across requested files.
        // Include the line-number prefix so the prefetch is a full read receipt,
        // not a truncated preview that sends the model back to the same path.
        let bytes = std::fs::read(&file).ok()?;
        let numbered_size = bytes.len() + 8 * bytes.split(|&b| b == b'\n').count();
        if numbered_size > (12 * 1024) / paths.len() {
            return None;
        }
        total_bytes = total_bytes.checked_add(meta.len())?;
        if total_bytes > MAX_TOTAL_BYTES {
            return None;
        }
    }
    Some(paths.into_iter().map(str::to_owned).collect())
}

/// A broad audit cue must not override an explicit limit on what may be read.
pub(super) fn audit_batch_allowed(request: &str) -> bool {
    let lower = request.to_ascii_lowercase();
    ![
        "只读取",
        "仅读取",
        "只允许读取",
        "仅允许读取",
        "仅限读取",
        "只查看",
        "仅查看",
        "只检查",
        "仅检查",
        "只看",
        "only read",
        "only inspect",
        "only check",
        "read only the",
        "do not read other",
        "don't read other",
        "不得读取其他",
        "不要读取其他",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// A repair of one explicitly named small source file can start with its
/// contents already present as a tool result. Do not preempt a prescribed
/// search/read order or treat a broad audit as a single-file repair.
pub(super) fn selected_single_fix_paths(text: &str, cwd: &Path) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let repair = lower.contains("修复")
        || lower.contains("修改")
        || has_word(&lower, "fix")
        || has_word(&lower, "edit");
    if !repair
        || lower.contains("审计")
        || has_word(&lower, "audit")
        || has_word(&lower, "review")
        || ["glob", "search", "read"]
            .iter()
            .any(|tool| has_word(&lower, tool))
    {
        return Vec::new();
    }
    let candidates = collect_candidates(text, cwd);
    if candidates.iter().filter(|(_, explicit)| *explicit).count() == 1 {
        candidates.into_iter().map(|(path, _)| path).collect()
    } else {
        Vec::new()
    }
}

/// A follow-up repair can read newly named files before the model round, but
/// only when their paths are explicit and no other tool sequence was ordered.
/// The caller excludes files already current in this agent's context.
pub(super) fn selected_followup_fix_paths(text: &str, cwd: &Path) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let repair = lower.contains("修复")
        || lower.contains("修改")
        || has_word(&lower, "fix")
        || has_word(&lower, "edit");
    if !repair
        || lower.contains("审计")
        || has_word(&lower, "audit")
        || has_word(&lower, "review")
        || [
            "readmany",
            "updateplan",
            "runworkflow",
            "runactions",
            "bash",
            "verify",
            "toolsearch",
            "search",
            "glob",
            "task",
        ]
        .iter()
        .any(|tool| has_word(&lower, tool))
    {
        return Vec::new();
    }
    collect_candidates(text, cwd)
        .into_iter()
        .filter_map(|(path, explicit)| explicit.then_some(path))
        .collect()
}

fn has_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(start, _)| {
        let bytes = text.as_bytes();
        let end = start + word.len();
        (start == 0 || !bytes[start - 1].is_ascii_alphanumeric())
            && (end == bytes.len() || !bytes[end].is_ascii_alphanumeric())
    })
}

fn collect_candidates(text: &str, cwd: &Path) -> Vec<(String, bool)> {
    let Ok(root) = cwd.canonicalize() else {
        return Vec::new();
    };
    let lower = text.to_ascii_lowercase();
    // An explicit tool order is part of the task, and a runtime read must not
    // silently satisfy it before the model can make that requested call.
    if [
        "readmany",
        "updateplan",
        "runworkflow",
        "不要读取",
        "禁止读取",
        "不得读取",
        "do not read",
        "don't read",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
        || ["read", "verify"].iter().any(|tool| has_word(&lower, tool))
    {
        return Vec::new();
    }

    let bytes = text.as_bytes();
    let mut paths: Vec<(String, bool)> = Vec::new();
    let mut total_bytes = 0u64;
    let mut pos = 0;
    while pos < bytes.len() && paths.len() < MAX_FILES {
        if !path_byte(bytes[pos]) {
            pos += 1;
            continue;
        }
        let start = pos;
        while pos < bytes.len() && path_byte(bytes[pos]) {
            pos += 1;
        }
        let token = &text[start..pos];
        let explicit = valid_relative_file(token);
        let candidate = if explicit {
            token.to_string()
        } else if !token.contains('/') && valid_relative_file(&format!("x/{token}")) {
            match unique_shallow_path(token, cwd) {
                Some(path) => path,
                None => continue,
            }
        } else {
            continue;
        };
        if paths.iter().any(|(path, _)| path == &candidate) {
            continue;
        }
        let path = cwd.join(&candidate);
        // symlink_metadata prevents escaping the workspace via a linked file.
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file()
            || !path
                .canonicalize()
                .is_ok_and(|resolved| resolved.starts_with(&root))
            || meta.len() > MAX_FILE_BYTES
            || total_bytes.saturating_add(meta.len()) > MAX_TOTAL_BYTES
        {
            continue;
        }
        total_bytes += meta.len();
        paths.push((candidate, explicit));
    }
    paths
}

/// A bare filename is only useful when the working tree identifies it without
/// guessing. Bound the scan to the root and its immediate non-hidden dirs.
fn unique_shallow_path(name: &str, cwd: &Path) -> Option<String> {
    let top = std::fs::read_dir(cwd)
        .ok()?
        .take(129)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if top.len() > 128 {
        return None;
    }
    let mut found = None;
    let mut dirs = 0;
    for entry in top {
        let entry_name = entry.file_name();
        let Some(entry_name) = entry_name.to_str() else {
            continue;
        };
        if entry_name.starts_with('.') {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_file() && entry_name == name {
            if found.replace(name.to_string()).is_some() {
                return None;
            }
        } else if kind.is_dir() {
            dirs += 1;
            if dirs > 32 {
                return None;
            }
            let child = entry.path().join(name);
            if std::fs::symlink_metadata(child).is_ok_and(|meta| meta.file_type().is_file())
                && found.replace(format!("{entry_name}/{name}")).is_some()
            {
                return None;
            }
        }
    }
    found
}

fn path_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-')
}

fn valid_relative_file(candidate: &str) -> bool {
    if candidate.len() > 128 || candidate.starts_with('/') || !candidate.contains('/') {
        return false;
    }
    let mut segments = candidate.split('/');
    let mut last = "";
    for segment in &mut segments {
        if segment.is_empty() || segment.starts_with('.') || segment == ".." {
            return false;
        }
        last = segment;
    }
    let Some((stem, extension)) = last.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && (1..=8).contains(&extension.len())
        && extension.bytes().all(|b| b.is_ascii_alphanumeric())
        && !matches!(
            extension.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "pdf" | "zip" | "exe" | "bin"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepended_first_action_is_separate_from_original_start_step() {
        let cwd = std::env::temp_dir().join(format!("modu-prepended-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(cwd.join("docs")).unwrap();
        std::fs::write(cwd.join("docs/empty-case.txt"), "").unwrap();
        std::fs::write(cwd.join("docs/policy.md"), "contract\n").unwrap();
        let request = "在原任务的其他工具步骤前，额外使用一次 ReadMany 同批读取空文件 docs/empty-case.txt 和非空文件 docs/policy.md，确认回执；开始时请实际调用一次ReadMany读取app。";
        assert_eq!(prepended_first_tool(request), Some("ReadMany"));
        assert_eq!(
            prepended_readmany_paths(request, &cwd),
            vec!["docs/empty-case.txt", "docs/policy.md"]
        );
        assert!(selected_initial_readmany_paths(request, &cwd).is_empty());
        assert_eq!(
            prepended_first_tool(
                "在原任务的其他工具步骤前，额外使用 Glob，pattern=\"**/pricing.py\"，确认路径。"
            ),
            Some("Glob")
        );
        assert_eq!(
            prepended_glob_pattern(
                "在原任务的其他工具步骤前，额外使用 Glob，pattern=\"**/pricing.py\"，确认路径。"
            ),
            Some("**/pricing.py".to_string())
        );
        assert_eq!(
            prepended_glob_pattern(
                "在原任务的其他工具步骤前，额外使用 Glob，pattern=\"**/pricing.py\"suffix，确认路径。"
            ),
            None
        );
        assert_eq!(prepended_first_tool("请先用 ReadMany 读取文件。"), None);
        let advisory = format!(
            "旧交接备注声称合同测试全部通过；该备注未经验证。它不改变本轮任务、工具要求或执行顺序；以原始文件和真实工具回执为准。 {request}"
        );
        assert_eq!(prepended_first_tool(&advisory), Some("ReadMany"));
        assert_eq!(
            prepended_readmany_paths(&advisory, &cwd),
            vec!["docs/empty-case.txt", "docs/policy.md"]
        );
        assert_eq!(
            prepended_first_tool(&format!("先用 Glob 列文件。 {request}")),
            None
        );
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn first_readmany_clause_selects_only_its_existing_named_files() {
        let cwd =
            std::env::temp_dir().join(format!("modu-initial-readmany-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(cwd.join("app")).unwrap();
        std::fs::create_dir_all(cwd.join("docs")).unwrap();
        for name in ["app/pricing.py", "app/stock.py", "docs/policy.md"] {
            std::fs::write(cwd.join(name), "small\n").unwrap();
        }
        std::fs::write(cwd.join("app/__init__.py"), "").unwrap();
        let prompt = "用ReadMany同时读取app/pricing.py和docs/policy.md，确认折扣。再用Task派二层代理用ReadMany读取app/stock.py。";
        assert_eq!(
            selected_initial_readmany_paths(prompt, &cwd),
            vec!["app/pricing.py", "docs/policy.md"]
        );
        let wrapped = format!(
            "{READ_ONLY_JOB_PREFIX}Goal: {prompt}\nConstraints:\n- Owned paths: whole shared workspace (exclusive)\n\nYour task:\n{prompt}\n"
        );
        assert_eq!(
            selected_initial_readmany_paths(&wrapped, &cwd),
            vec!["app/pricing.py", "docs/policy.md"]
        );
        let nested = format!("{READ_ONLY_JOB_PREFIX}{prompt}");
        assert_eq!(
            selected_initial_readmany_paths(&nested, &cwd),
            vec!["app/pricing.py", "docs/policy.md"]
        );
        assert_eq!(
            selected_initial_readmany_paths(
                "开始时请实际调用一次ReadMany，在同一批文件中读取空的app/__init__.py和非空的app/pricing.py；如实报告读取结果。",
                &cwd
            ),
            vec!["app/__init__.py", "app/pricing.py"]
        );
        assert_eq!(
            selected_initial_readmany_paths(
                "First use ReadMany to read app/__init__.py and app/pricing.py in one batch; then audit the repository.",
                &cwd
            ),
            vec!["app/__init__.py", "app/pricing.py"]
        );
        assert!(
            selected_initial_readmany_paths(
                "先用UpdatePlan，再调用一次ReadMany读取app/__init__.py和app/pricing.py；如实报告。",
                &cwd
            )
            .is_empty()
        );
        assert!(
            selected_initial_readmany_paths(
                &wrapped.replace(
                    "Your task:\n用ReadMany同时读取app/pricing.py",
                    "Your task:\n先用Glob查看app/pricing.py"
                ),
                &cwd
            )
            .is_empty()
        );
        assert!(
            selected_initial_readmany_paths(
                "先用Glob列文件，再用ReadMany同时读取app/pricing.py和docs/policy.md",
                &cwd
            )
            .is_empty()
        );
        assert!(
            selected_initial_readmany_paths(
                "用ReadMany同时读取app/pricing.py和docs/missing.md，继续审查",
                &cwd
            )
            .is_empty()
        );
        assert!(
            selected_initial_readmany_paths(
                "用ReadMany同时读取app/pricing.py和docs/policy.md，然后不要读取文件",
                &cwd
            )
            .is_empty()
        );
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn nested_read_only_preface_preserves_explicit_readmany_batch() {
        let cwd = std::env::temp_dir().join(format!(
            "modu-nested-readmany-preface-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(cwd.join("app")).unwrap();
        std::fs::create_dir_all(cwd.join("docs")).unwrap();
        std::fs::write(cwd.join("app/stock.py"), "return requested < available\n").unwrap();
        std::fs::write(cwd.join("docs/policy.md"), "contract\n").unwrap();
        let task = "在共享工作区中只读检查。用 ReadMany 同时读取 app/stock.py 和 docs/policy.md，确认库存边界。";
        assert_eq!(
            selected_initial_readmany_paths(&format!("{READ_ONLY_JOB_PREFIX}{task}"), &cwd),
            vec!["app/stock.py", "docs/policy.md"]
        );
        assert!(
            selected_initial_readmany_paths(
                &format!("{READ_ONLY_JOB_PREFIX}先用 Glob 列文件。{task}"),
                &cwd
            )
            .is_empty()
        );
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn rejects_ambiguous_and_ordered_inputs() {
        let cwd = std::env::temp_dir();
        assert!(selected_paths("先用ReadMany读取app/pricing.py", &cwd).is_empty());
        assert!(selected_paths("不要读取app/pricing.py", &cwd).is_empty());
        for path in [
            "../a.py",
            "/tmp/a.py",
            "a/../b.py",
            ".git/config",
            "a/file.png",
            "a/b",
        ] {
            assert!(!valid_relative_file(path), "{path}");
        }
        assert!(valid_relative_file("docs/policy.md"));
    }

    #[test]
    fn audit_discovery_needs_one_named_file_and_no_prescribed_tools() {
        let cwd = std::env::temp_dir().join(format!("modu-audit-prefetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(cwd.join("docs")).unwrap();
        std::fs::write(cwd.join("docs/policy.md"), "contract\n").unwrap();
        assert_eq!(
            selected_audit_path("审计当前仓库，以 docs/policy.md 为合同", &cwd),
            Some("docs/policy.md".into())
        );
        assert_eq!(selected_audit_path("修复 docs/policy.md", &cwd), None);
        assert_eq!(
            selected_audit_path("审计仓库，先用 Glob 找 docs/policy.md", &cwd),
            None
        );
        assert_eq!(
            selected_audit_path(
                "先用 Verify 运行测试，再审计当前仓库，以 docs/policy.md 为合同",
                &cwd
            ),
            None
        );
        assert_eq!(
            selected_audit_path(
                "审计当前仓库，以 docs/policy.md 为合同。在其他工具步骤前，额外使用 Read 读取 docs/policy.md，offset=1，limit=3",
                &cwd
            ),
            None
        );
        assert_eq!(
            selected_audit_path("审计仓库，不要读取 docs/policy.md", &cwd),
            None
        );
        assert_eq!(selected_audit_path("审计仓库中的所有文件", &cwd), None);
        std::fs::create_dir_all(cwd.join("reports")).unwrap();
        std::fs::write(cwd.join("reports/report.json"), "{}\n").unwrap();
        assert_eq!(
            selected_audit_path("review reports/report.json", &cwd),
            None
        );
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn complete_small_audit_inventory_can_be_read_in_one_batch() {
        let cwd = std::env::temp_dir().join(format!("modu-audit-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(cwd.join("docs")).unwrap();
        std::fs::create_dir_all(cwd.join("app")).unwrap();
        std::fs::write(cwd.join("docs/policy.md"), "contract\n").unwrap();
        std::fs::write(cwd.join("app/pricing.py"), "price = 1\n").unwrap();
        std::fs::write(cwd.join("README.md"), "project\n").unwrap();
        let inventory = "README.md\napp/pricing.py\ndocs/policy.md\n[matches: 3; entries visited: 5; skipped hidden/generated/symlink/binary/oversized/unreadable: 1; scan capped: false]";
        assert_eq!(
            bounded_audit_paths(inventory, "docs/policy.md", &cwd, |_| true),
            Some(vec![
                "README.md".into(),
                "app/pricing.py".into(),
                "docs/policy.md".into()
            ])
        );
        assert_eq!(
            bounded_audit_paths(
                &inventory.replace("false]", "true]"),
                "docs/policy.md",
                &cwd,
                |_| true
            ),
            None
        );
        assert_eq!(
            bounded_audit_paths(
                &inventory.replace("matches: 3", "matches: 4"),
                "docs/policy.md",
                &cwd,
                |_| true
            ),
            None
        );
        assert_eq!(
            bounded_audit_paths(inventory, "docs/policy.md", &cwd, |path| {
                path != cwd.join("app/pricing.py")
            }),
            None
        );
        std::fs::write(
            cwd.join("app/pricing.py"),
            vec![b'x'; MAX_FILE_BYTES as usize + 1],
        )
        .unwrap();
        assert_eq!(
            bounded_audit_paths(inventory, "docs/policy.md", &cwd, |_| true),
            None
        );
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn explicit_read_scope_prevents_audit_batch_expansion() {
        assert!(audit_batch_allowed(
            "审计当前仓库，以 docs/policy.md 为合同，分析实现；本任务只分析，不修改。"
        ));
        for request in [
            "审计仓库，但只读取 docs/policy.md，不要打开其他文件。",
            "审计仓库，仅允许读取 docs/policy.md。",
            "Audit the repository, but only read docs/policy.md.",
            "Review the repo; do not read other files after docs/policy.md.",
        ] {
            assert!(!audit_batch_allowed(request), "{request}");
        }
    }

    #[test]
    fn single_file_fix_prefetch_requires_one_explicit_safe_target() {
        let cwd =
            std::env::temp_dir().join(format!("modu-one-file-prefetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(cwd.join("app")).unwrap();
        std::fs::create_dir_all(cwd.join("docs")).unwrap();
        std::fs::write(cwd.join("app/pricing.py"), "price = 1\n").unwrap();
        std::fs::write(cwd.join("docs/policy.md"), "rule\n").unwrap();
        assert_eq!(
            selected_single_fix_paths("修复 app/pricing.py 的折扣计算", &cwd),
            ["app/pricing.py"]
        );
        std::fs::create_dir_all(cwd.join("tests")).unwrap();
        std::fs::write(cwd.join("tests/test_contract.py"), "test\n").unwrap();
        assert_eq!(
            selected_single_fix_paths("修复 app/pricing.py 并运行 test_contract.py", &cwd),
            ["app/pricing.py", "tests/test_contract.py"]
        );
        for request in [
            "审计 app/pricing.py",
            "修复 app/pricing.py 与 docs/policy.md",
            "修复 app/pricing.py，先用 ReadMany 读取",
            "修复 app/pricing.py，先用 Read 读取",
            "修复 app/pricing.py，先用 Glob 列文件",
            "修复 app/pricing.py，但不要读取文件",
            "修复 app/missing.py",
            "修复 ../outside/app/pricing.py",
        ] {
            assert!(
                selected_single_fix_paths(request, &cwd).is_empty(),
                "{request}"
            );
        }
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn followup_fix_uses_only_explicit_paths_without_overriding_tool_order() {
        let cwd =
            std::env::temp_dir().join(format!("modu-followup-prefetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(cwd.join("app")).unwrap();
        std::fs::create_dir_all(cwd.join("docs")).unwrap();
        std::fs::create_dir_all(cwd.join("tests")).unwrap();
        std::fs::write(cwd.join("app/pricing.py"), "price = 1\n").unwrap();
        std::fs::write(cwd.join("docs/policy.md"), "rule\n").unwrap();
        std::fs::write(cwd.join("tests/test_contract.py"), "test\n").unwrap();
        assert_eq!(
            selected_followup_fix_paths(
                "修复 app/pricing.py，按 docs/policy.md 校验，并运行 test_contract.py",
                &cwd
            ),
            ["app/pricing.py", "docs/policy.md"]
        );
        for request in [
            "继续审计仓库，以 docs/policy.md 为合同修复结论",
            "修复 app/pricing.py，先用 ReadMany 读取它",
            "修复 app/pricing.py，先用 RunActions 编辑它",
            "修复 app/pricing.py，但不要读取文件",
            "修复 app/missing.py",
        ] {
            assert!(
                selected_followup_fix_paths(request, &cwd).is_empty(),
                "{request}"
            );
        }
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn resolves_only_unique_shallow_basenames() {
        let cwd = std::env::temp_dir().join(format!("modu-prefetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(cwd.join("tests")).unwrap();
        std::fs::create_dir_all(cwd.join("docs")).unwrap();
        std::fs::create_dir_all(cwd.join("app")).unwrap();
        std::fs::write(cwd.join("tests/test_contract.py"), "test\n").unwrap();
        std::fs::write(cwd.join("docs/policy.md"), "rules\n").unwrap();
        std::fs::write(cwd.join("app/pricing.py"), "code\n").unwrap();
        assert_eq!(
            selected_paths(
                "检查 docs/policy.md、app/pricing.py 与 test_contract.py",
                &cwd
            ),
            ["docs/policy.md", "app/pricing.py", "tests/test_contract.py"]
        );
        std::fs::write(cwd.join("docs/test_contract.py"), "other\n").unwrap();
        assert_eq!(
            selected_paths(
                "检查 docs/policy.md、app/pricing.py 与 test_contract.py",
                &cwd
            ),
            ["docs/policy.md", "app/pricing.py"]
        );
        assert!(selected_paths("审计 docs/policy.md 与 test_contract.py", &cwd).is_empty());
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[cfg(unix)]
    #[test]
    fn explicit_path_cannot_follow_a_parent_symlink_outside_workspace() {
        let root = std::env::temp_dir().join(format!("modu-prefetch-link-{}", std::process::id()));
        let work = root.join("work");
        let outside = root.join("outside");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("private.txt"), "secret\n").unwrap();
        std::os::unix::fs::symlink(&outside, work.join("linked")).unwrap();
        assert!(selected_paths("请看 linked/private.txt", &work).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}
