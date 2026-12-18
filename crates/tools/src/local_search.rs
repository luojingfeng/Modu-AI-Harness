//! Structured local discovery: never turns a model-provided pattern into shell
//! code. Every traversed directory and opened file passes the read policy.
use crate::ToolContext;
use modu_core::{ToolCall, ToolOutcome};
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

const MAX_ENTRIES: usize = 100_000;
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SCAN_BYTES: u64 = 256 * 1024 * 1024;

pub async fn run(
    call: &ToolCall,
    args: &serde_json::Value,
    ctx: &ToolContext,
    search: bool,
) -> ToolOutcome {
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = CancelOnDrop(cancelled.clone());
    let (owned_call, owned_args, owned_ctx) = (call.clone(), args.clone(), ctx.clone());
    match tokio::task::spawn_blocking(move || {
        scan(&owned_call, &owned_args, &owned_ctx, search, &cancelled)
    })
    .await
    {
        Ok(out) => out,
        Err(e) => ToolOutcome::error(call.id.clone(), format!("file scan failed: {e}")),
    }
}

fn matcher(pattern: &str) -> Result<globset::GlobMatcher, String> {
    if pattern.len() > 4096 {
        return Err("glob exceeds 4096 bytes".into());
    }
    globset::GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| format!("invalid glob: {e}"))
}

fn scan(
    call: &ToolCall,
    args: &serde_json::Value,
    ctx: &ToolContext,
    search: bool,
    cancelled: &AtomicBool,
) -> ToolOutcome {
    let fail = |message: String| ToolOutcome::error(call.id.clone(), message);
    let Some(pattern) = args.get("pattern").and_then(|v| v.as_str()) else {
        return fail("missing string argument `pattern`".into());
    };
    if pattern.len() > 4096 {
        return fail("pattern exceeds 4096 bytes".into());
    }
    let root = crate::builtin::resolve(
        ctx,
        args.get("path").and_then(|v| v.as_str()).unwrap_or("."),
    );
    if let Some(reason) = ctx.permissions.check_read(&root).block_reason() {
        return fail(reason);
    }
    if !root.exists() {
        return fail(format!("path does not exist: {}", root.display()));
    }
    let max_results = match args.get("max_results") {
        None => 200,
        Some(value) => match value.as_u64().filter(|v| (1..=2000).contains(v)) {
            Some(v) => v as usize,
            None => return fail("max_results must be an integer from 1 to 2000".into()),
        },
    };
    let glob = if search {
        args.get("glob").and_then(|v| v.as_str())
    } else {
        Some(pattern)
    };
    let glob = match glob.map(matcher).transpose() {
        Ok(g) => g,
        Err(e) => return fail(e),
    };
    let regex = if search {
        let pattern = if args
            .get("literal")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            regex::escape(pattern)
        } else {
            pattern.to_string()
        };
        match regex::RegexBuilder::new(&pattern)
            .case_insensitive(
                !args
                    .get("case_sensitive")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
            )
            .size_limit(1024 * 1024)
            .build()
        {
            Ok(r) => Some(r),
            Err(e) => return fail(format!("invalid search pattern: {e}")),
        }
    } else {
        None
    };
    let hidden = args
        .get("hidden")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let deadline = Instant::now() + ctx.timeout.min(Duration::from_secs(10));

    // Parallel, ignore-aware walk (the ripgrep engine): `.gitignore`,
    // `.ignore` and `.git/info/exclude` are honoured, so build output and
    // vendored trees are not scanned. It used to be a single-threaded walk
    // that only knew four hard-coded directory names, and in a large
    // repository it hit its entry cap and returned silently partial results.
    let visited = AtomicUsize::new(0);
    let skipped = AtomicUsize::new(0);
    let bytes = AtomicU64::new(0);
    let found = AtomicUsize::new(0);
    let capped = AtomicBool::new(false);
    type FileHits = (String, Vec<(usize, String)>);
    let hits: Mutex<Vec<FileHits>> = Mutex::new(Vec::new());
    let permissions = ctx.permissions.clone();
    let seen = ctx.seen.clone();
    let mut walker = ignore::WalkBuilder::new(&root);
    walker
        .hidden(!hidden)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(false)
        .ignore(true)
        .parents(true)
        .require_git(false)
        .follow_links(false)
        .max_depth(Some(64))
        .threads(std::thread::available_parallelism().map_or(4, |n| n.get().min(8)));
    walker.filter_entry(move |entry| {
        let name = entry.file_name().to_string_lossy();
        let generated = entry.depth() > 0
            && matches!(
                name.as_ref(),
                ".git" | "node_modules" | "target" | "__pycache__"
            );
        !generated
            && permissions
                .check_read(entry.path())
                .block_reason()
                .is_none()
    });
    // Rough per-search work budget: walking stops once enough matching lines
    // exist to fill the answer several times over.
    let enough = max_results.saturating_mul(4).max(64);
    walker.build_parallel().run(|| {
        let (visited, skipped, bytes, found, capped, hits) =
            (&visited, &skipped, &bytes, &found, &capped, &hits);
        let (glob, regex, root, seen) = (&glob, &regex, &root, &seen);
        Box::new(move |entry| {
            use ignore::WalkState;
            if cancelled.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            if Instant::now() >= deadline
                || visited.fetch_add(1, Ordering::Relaxed) >= MAX_ENTRIES
                || bytes.load(Ordering::Relaxed) >= MAX_SCAN_BYTES
                || found.load(Ordering::Relaxed) >= enough
            {
                capped.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            let Ok(entry) = entry else {
                skipped.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            };
            let Some(kind) = entry.file_type() else {
                skipped.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            };
            if kind.is_symlink() {
                skipped.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            }
            if !kind.is_file() {
                return WalkState::Continue;
            }
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .ok()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| path.file_name().map(Path::new).unwrap_or(path));
            if glob.as_ref().is_some_and(|g| !g.is_match(relative)) {
                return WalkState::Continue;
            }
            let shown = relative.to_string_lossy().into_owned();
            let Some(regex) = regex else {
                found.fetch_add(1, Ordering::Relaxed);
                hits.lock().unwrap().push((shown, Vec::new()));
                return WalkState::Continue;
            };
            let len = entry.metadata().map(|m| m.len()).unwrap_or(u64::MAX);
            if len > MAX_FILE_BYTES {
                skipped.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            }
            let mut content = Vec::new();
            if std::fs::File::open(path)
                .and_then(|f| f.take(MAX_FILE_BYTES + 1).read_to_end(&mut content))
                .is_err()
            {
                skipped.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            }
            bytes.fetch_add(content.len() as u64, Ordering::Relaxed);
            if content.len() as u64 > MAX_FILE_BYTES || content.iter().take(8192).any(|b| *b == 0) {
                skipped.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            }
            let text = String::from_utf8_lossy(&content);
            let mut lines = Vec::new();
            for (line_number, line) in text.lines().enumerate() {
                if regex.is_match(line) {
                    let clipped = line.chars().count() > 1000;
                    let mut line: String = line.chars().take(1000).collect();
                    if clipped {
                        line.push_str(" [line truncated]");
                    }
                    if lines.len() >= max_results {
                        // More matches than can be shown from this file.
                        capped.store(true, Ordering::Relaxed);
                        break;
                    }
                    lines.push((line_number + 1, line));
                }
            }
            if !lines.is_empty() {
                if let Some(seen) = seen {
                    seen.note_content(path, &content);
                }
                found.fetch_add(lines.len(), Ordering::Relaxed);
                hits.lock().unwrap().push((shown, lines));
            }
            WalkState::Continue
        })
    });
    if cancelled.load(Ordering::Relaxed) {
        return fail("file scan cancelled".into());
    }
    // Deterministic answer whatever order the threads finished in.
    let mut hits = hits.into_inner().unwrap_or_default();
    hits.sort_by(|a, b| a.0.cmp(&b.0));
    let mut capped = capped.into_inner();
    let mut matches = 0;
    let mut body = String::new();
    'emit: for (shown, lines) in &hits {
        if regex.is_none() {
            let _ = writeln!(body, "{shown}");
            matches += 1;
        } else {
            for (number, line) in lines {
                let _ = writeln!(body, "{shown}:{number}:{line}");
                matches += 1;
                if matches >= max_results {
                    break;
                }
            }
        }
        if matches >= max_results
            || body.len()
                > (ctx.truncation.head_bytes + ctx.truncation.tail_bytes).saturating_mul(4)
        {
            capped |= found.load(Ordering::Relaxed) > matches;
            break 'emit;
        }
    }
    let visited = visited.into_inner().min(MAX_ENTRIES);
    let skipped = skipped.into_inner();
    if matches == 0 {
        body.push_str("No matches in scanned files.\n");
    }
    let _ = writeln!(
        body,
        "[matches: {matches}; entries visited: {visited}; skipped hidden/generated/symlink/binary/oversized/unreadable: {skipped}; scan capped: {capped}]"
    );
    if capped {
        body.push_str("Narrow path/pattern to inspect remaining files.\n");
    }
    let (body, _) = ctx.truncation.apply(&body);
    ToolOutcome::ok(call.id.clone(), body)
}
