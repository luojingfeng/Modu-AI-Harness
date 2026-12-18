//! Explicit verification recipes. Ordinary Bash is never cached. Locks are
//! cancellation-safe; no detached build survives its last caller.
use crate::{ToolContext, exec};
use modu_core::{ToolCall, ToolOutcome};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};
#[derive(Default)]
struct Scheduler {
    locks: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    results: Mutex<HashMap<String, Verified>>,
}
#[derive(Clone)]
struct Verified {
    outcome: ToolOutcome,
    outputs: String,
}
static SCHEDULER: OnceLock<Scheduler> = OnceLock::new();
static BUILDS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
fn lock_for(key: String) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = SCHEDULER
        .get_or_init(Default::default)
        .locks
        .lock()
        .unwrap();
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}
fn strings(args: &serde_json::Value, name: &str, default: &[&str]) -> Result<Vec<String>, String> {
    match args.get(name) {
        None => Ok(default.iter().map(|s| s.to_string()).collect()),
        Some(v) => v
            .as_array()
            .ok_or_else(|| format!("{name} must be an array"))?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("{name} contains non-string"))
            })
            .collect(),
    }
}
fn resolve(cwd: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_owned()
    } else {
        cwd.join(path)
    }
}

/// A child already runs inside its isolated checkout. Models sometimes repeat
/// that checkout's `.modu/worktrees/<name>/` prefix in file tools or Verify.
/// Correct only the exact current checkout alias; never redirect another one.
fn current_checkout_alias(ctx: &ToolContext) -> Option<PathBuf> {
    let name = ctx.cwd.file_name()?;
    let parent = ctx.cwd.parent()?;
    if parent.file_name() != Some(std::ffi::OsStr::new("worktrees"))
        || parent.parent().and_then(Path::file_name) != Some(std::ffi::OsStr::new(".modu"))
    {
        return None;
    }
    Some(Path::new(".modu/worktrees").join(name))
}

pub(crate) fn current_checkout_suffix<'a>(ctx: &ToolContext, path: &'a Path) -> Option<&'a Path> {
    if path.is_absolute() {
        return None;
    }
    let alias = current_checkout_alias(ctx)?;
    let suffix = path.strip_prefix(&alias).ok()?;
    if suffix.as_os_str().is_empty()
        || suffix
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(suffix)
}

/// Verify may receive an abbreviated generated checkout name such as the last
/// process/sequence components of `task-session-...-51096-0-1`. Only correct a
/// unique suffix of this checkout; an existing sibling always keeps its own
/// meaning, and file tools retain their stricter exact-alias rule.
fn abbreviated_checkout_suffix<'a>(ctx: &ToolContext, path: &'a Path) -> Option<&'a Path> {
    if path.is_absolute() || current_checkout_alias(ctx).is_none() {
        return None;
    }
    let tail = path.strip_prefix(".modu/worktrees").ok()?;
    let mut parts = tail.components();
    let std::path::Component::Normal(short_name) = parts.next()? else {
        return None;
    };
    let short_name = short_name.to_str()?;
    let current_name = ctx.cwd.file_name()?.to_str()?;
    if short_name.len() < 8 || !current_name.ends_with(&format!("-{short_name}")) {
        return None;
    }
    if ctx
        .cwd
        .parent()?
        .join(short_name)
        .symlink_metadata()
        .is_ok()
    {
        return None;
    }
    let suffix = tail.strip_prefix(short_name).ok()?;
    if suffix
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(suffix)
}

pub(crate) fn normalize_checkout_recipe(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> (serde_json::Value, bool) {
    let mut effective = args.clone();
    let mut changed = false;
    // A JSON-rendered command can be copied with one quote pair around the
    // whole line. Unwrap only a plain argv for the sole declared absolute
    // executable; never turn quoted shell syntax into executable syntax.
    if let (Some(command), Some(toolchain)) = (
        effective.get("command").and_then(serde_json::Value::as_str),
        effective
            .get("toolchain")
            .and_then(serde_json::Value::as_array)
            .filter(|items| items.len() == 1)
            .and_then(|items| items[0].as_str()),
    ) && Path::new(toolchain).is_absolute()
        && let Some(inner) = command.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
        && let Some(tail) = inner.strip_prefix(toolchain)
        && tail.starts_with(' ')
        && !tail.trim().is_empty()
        && inner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b" /._-=: +".contains(&byte))
    {
        effective["command"] = inner.to_owned().into();
        changed = true;
    }
    let Some(alias) = current_checkout_alias(ctx) else {
        return (effective, changed);
    };
    for field in ["inputs", "outputs"] {
        if let Some(paths) = effective
            .get_mut(field)
            .and_then(serde_json::Value::as_array_mut)
        {
            for value in paths {
                let Some(raw) = value.as_str() else { continue };
                let path = Path::new(raw);
                let Some(suffix) = current_checkout_suffix(ctx, path).or_else(|| {
                    abbreviated_checkout_suffix(ctx, path).filter(|s| !s.as_os_str().is_empty())
                }) else {
                    continue;
                };
                *value = suffix.to_string_lossy().into_owned().into();
                changed = true;
            }
        }
    }
    if let Some(command) = effective.get("command").and_then(serde_json::Value::as_str)
        && let Some(after_cd) = command.strip_prefix("cd ")
        && let Some((directory, rest)) = after_cd.split_once(" && ")
        && !rest.is_empty()
    {
        let directory = directory.trim();
        let directory = directory
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| {
                directory
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
            })
            .unwrap_or(directory);
        let same_checkout = directory == alias.to_string_lossy()
            || abbreviated_checkout_suffix(ctx, Path::new(directory))
                .is_some_and(|suffix| suffix.as_os_str().is_empty())
            || (Path::new(directory).is_absolute()
                && Path::new(directory).canonicalize().ok() == ctx.cwd.canonicalize().ok());
        if same_checkout {
            effective["command"] = rest.to_owned().into();
            changed = true;
        }
    }
    (effective, changed)
}
/// Explicit toolchain entries may be paths or executable names. Names use the
/// same PATH as the verification process; symlinks are resolved, never guessed.
fn toolchain_paths(args: &serde_json::Value, ctx: &ToolContext) -> Result<Vec<PathBuf>, String> {
    toolchain_paths_with_search_path(args, ctx, &std::env::var_os("PATH").unwrap_or_default())
}
fn toolchain_paths_with_search_path(
    args: &serde_json::Value,
    ctx: &ToolContext,
    search_path: &std::ffi::OsStr,
) -> Result<Vec<PathBuf>, String> {
    strings(args, "toolchain", &[])?.into_iter().map(|entry| {
        let local = resolve(&ctx.cwd, &entry);
        let found = if Path::new(&entry).is_absolute()
            || Path::new(&entry).components().count() > 1
            || entry.contains(std::path::MAIN_SEPARATOR)
        {
            local
        } else {
            std::env::split_paths(search_path)
                .map(|directory| resolve(&ctx.cwd, &directory.join(&entry).to_string_lossy()))
                .find(|p| {
                    let Ok(meta) = p.metadata() else { return false; };
                    if !meta.is_file() { return false; }
                    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; meta.permissions().mode() & 0o111 != 0 }
                    #[cfg(not(unix))] { true }
                }).ok_or_else(|| format!("toolchain executable {entry:?} not found on PATH; declare its installed path"))?
        };
        found.canonicalize().map_err(|e| format!("toolchain {entry:?}: {e}"))
    }).collect()
}
/// A version-manager dispatcher is not evidence for the compiler it later
/// selects. In particular rustup installs hard links as well as symlinks.
fn is_dispatcher(path: &Path) -> bool {
    if path.file_stem().is_some_and(|name| {
        ["rustup", "pyenv", "asdf", "mise"]
            .iter()
            .any(|known| name == *known)
    }) {
        return true;
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(executable), Ok(rustup)) = (path.metadata(), parent.join("rustup").metadata()) {
            return executable.dev() == rustup.dev() && executable.ino() == rustup.ino();
        }
    }
    false
}
pub(crate) fn check_inputs(args: &serde_json::Value, ctx: &ToolContext) -> modu_core::Verdict {
    use modu_core::Verdict;
    let (effective, _) = normalize_checkout_recipe(args, ctx);
    let args = &effective;
    let mut paths = strings(args, "inputs", &["."]).unwrap_or_default();
    let tools = match toolchain_paths(args, ctx) {
        Ok(paths) => paths,
        Err(reason) => return Verdict::Deny { reason },
    };
    paths.extend(tools.iter().map(|p| p.to_string_lossy().into_owned()));
    paths.push("/bin/sh".into());
    let outputs: Vec<_> = strings(args, "outputs", &[])
        .unwrap_or_default()
        .iter()
        .map(|p| resolve(&ctx.cwd, p))
        .collect();
    let mut pending: Vec<_> = paths.iter().map(|p| resolve(&ctx.cwd, p)).collect();
    let mut visited = std::collections::HashSet::new();
    while let Some(path) = pending.pop() {
        if outputs.iter().any(|o| path.starts_with(o))
            || path.file_name().is_some_and(|n| n == ".git")
            || path.ends_with(".modu/worktrees")
        {
            continue;
        }
        let verdict = ctx.permissions.check_read(&path);
        if !matches!(verdict, Verdict::Allow) {
            return verdict;
        }
        if let Ok(canonical) = path.canonicalize() {
            if !visited.insert(canonical) {
                continue;
            }
            if visited.len() > 100_000 {
                return Verdict::Deny {
                    reason: "verification inputs exceed 100000 paths".into(),
                };
            }
        }
        if path.is_dir()
            && let Ok(entries) = std::fs::read_dir(&path)
        {
            pending.extend(entries.filter_map(Result::ok).map(|e| e.path()));
        }
    }
    Verdict::Allow
}
fn field(hash: &mut Sha256, value: &[u8]) {
    hash.update((value.len() as u64).to_le_bytes());
    hash.update(value);
}
fn contract(args: &serde_json::Value, ctx: &ToolContext) -> Sha256 {
    let mut hash = Sha256::new();
    // Reuse is execution policy, not part of the verification recipe. An
    // omitted flag and explicit `reuse:true` must address the same evidence.
    let mut recipe = args.clone();
    if let Some(fields) = recipe.as_object_mut() {
        fields.remove("reuse");
    }
    field(&mut hash, recipe.to_string().as_bytes());
    field(&mut hash, format!("{:?}", ctx.sandbox).as_bytes());
    field(&mut hash, format!("{:?}", ctx.permissions).as_bytes());
    field(&mut hash, ctx.cwd.to_string_lossy().as_bytes());
    let env: BTreeMap<_, _> = std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    for (key, value) in env {
        field(&mut hash, key.as_bytes());
        field(&mut hash, value.as_bytes());
    }
    hash
}
fn recipe_id(args: &serde_json::Value, ctx: &ToolContext) -> String {
    format!("{:x}", contract(args, ctx).finalize())
}
fn fingerprint(args: &serde_json::Value, ctx: &ToolContext) -> Result<String, String> {
    let mut hash = contract(args, ctx);
    let cwd = ctx.cwd.canonicalize().map_err(|e| e.to_string())?;
    let outputs: Vec<_> = strings(args, "outputs", &[])?
        .into_iter()
        .map(|p| resolve(&cwd, &p))
        .collect();
    for path in &outputs {
        if !path.starts_with(&cwd)
            || path == &cwd
            || path
                .components()
                .any(|p| matches!(p, std::path::Component::ParentDir))
        {
            return Err("outputs must be child paths inside cwd".into());
        }
    }
    let defaulted_inputs = args.get("inputs").is_none();
    // Default inputs (the whole cwd): directories the repository ignores
    // (`target/`, `node_modules/`, `dist/`…) are build output, not sources.
    // Walking them made a default Verify hash gigabytes or hit the 512 MiB
    // cap. Individually ignored *files* (`.env`) still count.
    let mut ignored_dirs = defaulted_inputs.then(|| IgnoreStack::new(&cwd));
    let mut paths = strings(args, "inputs", &["."])?;
    paths.extend(
        toolchain_paths(args, ctx)?
            .iter()
            .map(|p| p.to_string_lossy().into_owned()),
    );
    paths.push("/bin/sh".into());
    let mut pending: Vec<_> = paths.iter().map(|p| resolve(&cwd, p)).collect();
    // Git index and reference state are inputs even when no working file changes.
    // Keep object databases out of the source walk: refs identify their contents.
    let git = std::process::Command::new("git")
        .current_dir(&cwd)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if git.status.success() {
        for directory in String::from_utf8_lossy(&git.stdout).lines() {
            for name in [
                "HEAD",
                "index",
                "config",
                "config.worktree",
                "packed-refs",
                "refs",
                "shallow",
                "info",
            ] {
                let path = Path::new(directory).join(name);
                if path.exists() {
                    pending.push(path);
                }
            }
        }
        if let Some(index) = std::env::var_os("GIT_INDEX_FILE") {
            let index = PathBuf::from(index);
            let index = if index.is_absolute() {
                index
            } else {
                cwd.join(index)
            };
            if index.exists() {
                pending.push(index);
            }
        }
    }
    pending.sort();
    let mut visited = std::collections::HashSet::new();
    let mut count = 0usize;
    let mut bytes = 0u64;
    while let Some(path) = pending.pop() {
        if outputs.iter().any(|o| path.starts_with(o)) {
            continue;
        }
        if path.file_name().is_some_and(|n| n == ".git") || path.ends_with(".modu/worktrees") {
            continue;
        }
        if let Some(reason) = ctx.permissions.check_read(&path).block_reason() {
            return Err(reason);
        }
        let canonical = path
            .canonicalize()
            .map_err(|e| format!("fingerprint {}: {e}", path.display()))?;
        field(
            &mut hash,
            path.strip_prefix(&cwd)
                .unwrap_or(&path)
                .to_string_lossy()
                .as_bytes(),
        );
        field(&mut hash, canonical.to_string_lossy().as_bytes());
        if !visited.insert(canonical.clone()) {
            continue;
        }
        count += 1;
        if count > 100_000 {
            return Err(
                "verification fingerprint exceeds 100000 files; narrow complete inputs".into(),
            );
        }
        let meta = std::fs::metadata(&canonical).map_err(|e| e.to_string())?;
        if meta.is_dir() {
            if canonical != cwd
                && let Some(ignores) = ignored_dirs.as_mut()
                && canonical.starts_with(&cwd)
                && ignores.ignores_dir(&canonical)
            {
                continue;
            }
            let mut children = std::fs::read_dir(&canonical)
                .map_err(|e| e.to_string())?
                .map(|e| e.map(|e| e.path()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            children.sort();
            pending.extend(children);
            continue;
        }
        if !meta.is_file() {
            return Err("verification inputs must be regular files/directories".into());
        }
        if bytes.saturating_add(meta.len()) > 512 * 1024 * 1024 {
            return Err("verification fingerprint exceeds 512 MiB; declare complete source inputs and generated outputs".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            field(&mut hash, &meta.permissions().mode().to_le_bytes());
        }
        bytes = bytes.saturating_add(meta.len());
        hash.update(file_digest(&canonical, &meta)?);
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// What identifies an unchanged file without reading it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    ino: u64,
    dev: u64,
    mode: u32,
}

fn stamp(meta: &std::fs::Metadata) -> Stamp {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Stamp {
            len: meta.len(),
            mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
            ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
            ino: meta.ino(),
            dev: meta.dev(),
            mode: meta.mode(),
        }
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as i128);
        Stamp {
            len: meta.len(),
            mtime_ns,
            ctime_ns: 0,
            ino: 0,
            dev: 0,
            mode: 0,
        }
    }
}

/// Content digests by path, reused while a file's stamp is unchanged.
///
/// Every Verify used to read and hash every input byte, at least twice per
/// call (before and after the command) and again whenever a child's receipt
/// was checked for currency — seconds per call on a mid-sized repository.
/// Now an unchanged file costs one `stat`.
type DigestCache = Mutex<HashMap<PathBuf, (Stamp, [u8; 32])>>;
static DIGESTS: std::sync::OnceLock<DigestCache> = std::sync::OnceLock::new();
const MAX_CACHED_DIGESTS: usize = 200_000;
/// A file modified this recently is hashed but not remembered: a second
/// write inside the same timestamp tick, with the same size, would otherwise
/// leave a stale digest looking current (git's "racy" problem).
const RACY_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

fn file_digest(path: &Path, meta: &std::fs::Metadata) -> Result<[u8; 32], String> {
    let current = stamp(meta);
    let cache = DIGESTS.get_or_init(Default::default);
    if let Some((seen, digest)) = cache.lock().unwrap().get(path)
        && *seen == current
    {
        return Ok(*digest);
    }
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut content = Sha256::new();
    let mut buffer = [0u8; 65536];
    let mut read = 0u64;
    loop {
        use std::io::Read;
        let n = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        read = read.saturating_add(n as u64);
        if read > 512 * 1024 * 1024 {
            return Err("verification inputs grew beyond 512 MiB".into());
        }
        content.update(&buffer[..n]);
    }
    let digest: [u8; 32] = content.finalize().into();
    // Re-stat: the file may have changed while it was being read.
    let after = std::fs::metadata(path).map(|m| stamp(&m)).ok();
    let settled = meta
        .modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age >= RACY_WINDOW);
    if after == Some(current) && settled {
        let mut map = cache.lock().unwrap();
        if map.len() >= MAX_CACHED_DIGESTS {
            map.clear();
        }
        map.insert(path.to_path_buf(), (current, digest));
    }
    Ok(digest)
}

/// The repository's ignore rules as git applies them to directories:
/// every `.gitignore` from the repository root down to the directory in
/// question (the nearest one decides, `!` re-includes), then
/// `.git/info/exclude`. Matchers are built once per directory.
///
/// Reading only the working directory's own `.gitignore` missed the common
/// layouts — a monorepo whose root file says `target/`, a nested app with its
/// own `/target/` — and a default Verify then hashed gigabytes of build output.
struct IgnoreStack {
    /// The repository root (or the working directory outside a repository).
    top: PathBuf,
    matchers: HashMap<PathBuf, Option<ignore::gitignore::Gitignore>>,
    exclude: Option<ignore::gitignore::Gitignore>,
}

impl IgnoreStack {
    fn new(cwd: &Path) -> Self {
        let top = cwd
            .ancestors()
            .find(|dir| dir.join(".git").exists())
            .unwrap_or(cwd)
            .to_path_buf();
        let exclude = {
            let file = top.join(".git/info/exclude");
            file.is_file()
                .then(|| {
                    let mut builder = ignore::gitignore::GitignoreBuilder::new(&top);
                    builder.add(file);
                    builder.build().ok()
                })
                .flatten()
        };
        Self {
            top,
            matchers: HashMap::new(),
            exclude,
        }
    }

    fn matcher(&mut self, dir: &Path) -> Option<&ignore::gitignore::Gitignore> {
        self.matchers
            .entry(dir.to_path_buf())
            .or_insert_with(|| {
                let file = dir.join(".gitignore");
                file.is_file()
                    .then(|| {
                        let mut builder = ignore::gitignore::GitignoreBuilder::new(dir);
                        builder.add(file);
                        builder.build().ok()
                    })
                    .flatten()
            })
            .as_ref()
    }

    fn ignores_dir(&mut self, dir: &Path) -> bool {
        if !dir.starts_with(&self.top) {
            return false;
        }
        let ancestors: Vec<PathBuf> = dir
            .ancestors()
            .skip(1)
            .take_while(|a| a.starts_with(&self.top))
            .map(Path::to_path_buf)
            .collect();
        for ancestor in ancestors {
            if let Some(matcher) = self.matcher(&ancestor) {
                match matcher.matched(dir, true) {
                    ignore::Match::Ignore(_) => return true,
                    ignore::Match::Whitelist(_) => return false,
                    ignore::Match::None => {}
                }
            }
        }
        self.exclude
            .as_ref()
            .is_some_and(|m| m.matched(dir, true).is_ignore())
    }
}
async fn key(args: &serde_json::Value, ctx: &ToolContext) -> Result<String, String> {
    let (args, ctx) = (args.clone(), ctx.clone());
    crate::blocking::run(move || fingerprint(&args, &ctx)).await?
}
/// Output evidence is independent of source evidence: a build may create its
/// outputs while source inputs must remain unchanged. Missing/oversized outputs
/// disable reuse without changing the actual command's success status.
fn output_fingerprint(args: &serde_json::Value, ctx: &ToolContext) -> Result<String, String> {
    use std::io::Read;
    let cwd = ctx.cwd.canonicalize().map_err(|e| e.to_string())?;
    let mut pending: Vec<_> = strings(args, "outputs", &[])?
        .iter()
        .map(|p| resolve(&cwd, p))
        .collect();
    pending.sort();
    let mut hash = Sha256::new();
    let mut visited = std::collections::HashSet::new();
    let mut bytes = 0u64;
    while let Some(path) = pending.pop() {
        if !path.starts_with(&cwd)
            || path == cwd
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err("outputs must be child paths inside cwd".into());
        }
        if let Some(reason) = ctx.permissions.check_read(&path).block_reason() {
            return Err(reason);
        }
        let canonical = path.canonicalize().map_err(|e| e.to_string())?;
        if !canonical.starts_with(&cwd) {
            return Err("output resolves outside cwd".into());
        }
        field(
            &mut hash,
            path.strip_prefix(&cwd)
                .unwrap()
                .to_string_lossy()
                .as_bytes(),
        );
        field(&mut hash, canonical.to_string_lossy().as_bytes());
        if !visited.insert(canonical.clone()) {
            continue;
        }
        if visited.len() > 100_000 {
            return Err("verification outputs exceed 100000 paths".into());
        }
        let meta = canonical.metadata().map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            field(&mut hash, &meta.permissions().mode().to_le_bytes());
        }
        if meta.is_dir() {
            field(&mut hash, b"directory");
            let mut children = std::fs::read_dir(&canonical)
                .map_err(|e| e.to_string())?
                .map(|e| e.map(|e| e.path()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            children.sort();
            pending.extend(children);
            continue;
        }
        if !meta.is_file() {
            return Err("verification outputs must be regular files/directories".into());
        }
        field(&mut hash, b"file");
        field(&mut hash, &meta.len().to_le_bytes());
        if bytes.saturating_add(meta.len()) > 512 * 1024 * 1024 {
            return Err("verification outputs exceed 512 MiB; reuse disabled".into());
        }
        let mut file = std::fs::File::open(canonical).map_err(|e| e.to_string())?;
        let mut buffer = [0u8; 65536];
        loop {
            let n = file.read(&mut buffer).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            bytes += n as u64;
            if bytes > 512 * 1024 * 1024 {
                return Err("verification outputs grew beyond 512 MiB".into());
            }
            hash.update(&buffer[..n]);
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}
async fn outputs_key(args: &serde_json::Value, ctx: &ToolContext) -> Result<String, String> {
    let (args, ctx) = (args.clone(), ctx.clone());
    crate::blocking::run(move || output_fingerprint(&args, &ctx)).await?
}
pub async fn run(call: &ToolCall, args: &serde_json::Value, ctx: &ToolContext) -> ToolOutcome {
    let (effective, normalized) = normalize_checkout_recipe(args, ctx);
    match execute(call, &effective, ctx).await {
        Ok(mut out) => {
            if normalized {
                let content = out.content.to_string();
                if let Some((header, rest)) = content.split_once('\n')
                    && (header.starts_with("[verification ")
                        || header.starts_with("[reused verification "))
                {
                    out.content = format!(
                        "{header}\n[normalized Verify recipe: {}]\n{rest}",
                        effective
                    )
                    .into();
                }
            }
            out
        }
        Err(e) => ToolOutcome::error(call.id.clone(), e),
    }
}
/// Validate an existing successful receipt against its complete current recipe.
/// This never runs the command and never creates new verification evidence.
pub async fn verification_is_current(
    args: &serde_json::Value,
    ctx: &ToolContext,
    id: &str,
) -> Result<bool, String> {
    let (effective, _) = normalize_checkout_recipe(args, ctx);
    let args = &effective;
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(false);
    }
    let command = args
        .get("command")
        .and_then(|v| v.as_str())
        .ok_or("command is required")?;
    if let Some(reason) = ctx
        .permissions
        .check_command(command, &ctx.cwd)
        .block_reason()
    {
        return Err(reason);
    }
    let recipe_lock = lock_for(format!("recipe:{}", recipe_id(args, ctx)));
    let _recipe = recipe_lock.lock().await;
    let resource = std::env::var("CARGO_TARGET_DIR")
        .map(|p| resolve(&ctx.cwd, &p))
        .unwrap_or_else(|_| ctx.cwd.clone());
    let workspace_lock = lock_for(format!("workspace:{}", resource.display()));
    let _workspace = workspace_lock.lock().await;
    let cached = SCHEDULER
        .get()
        .unwrap()
        .results
        .lock()
        .unwrap()
        .get(id)
        .cloned();
    let Some(cached) = cached else {
        return Ok(false);
    };
    if !outputs_key(args, ctx)
        .await
        .is_ok_and(|outputs| outputs == cached.outputs)
    {
        return Ok(false);
    }
    Ok(key(args, ctx).await.is_ok_and(|current| current == id))
}
async fn execute(
    call: &ToolCall,
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> Result<ToolOutcome, String> {
    let command = args
        .get("command")
        .and_then(|v| v.as_str())
        .ok_or("command is required")?;
    if let Some(reason) = ctx
        .permissions
        .check_command(command, &ctx.cwd)
        .block_reason()
    {
        return Err(reason);
    }
    // Serialize the recipe before any content scan. All admission waits happen
    // before the authoritative source snapshot, including coalesced callers.
    let recipe_lock = lock_for(format!("recipe:{}", recipe_id(args, ctx)));
    let _recipe = recipe_lock.lock().await;
    let resource = std::env::var("CARGO_TARGET_DIR")
        .map(|p| resolve(&ctx.cwd, &p))
        .unwrap_or_else(|_| ctx.cwd.clone());
    let workspace_lock = lock_for(format!("workspace:{}", resource.display()));
    let _workspace = workspace_lock.lock().await;
    let _global = BUILDS
        .get_or_init(|| {
            Arc::new(tokio::sync::Semaphore::new(
                std::env::var("MODU_VERIFY_CONCURRENCY")
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(2)
                    .clamp(1, 32),
            ))
        })
        .clone()
        .acquire_owned()
        .await
        .map_err(|e| e.to_string())?;
    // Inputs may have changed while queued behind another build. Never attach
    // success to the old fingerprint; no speculative result reuse after a wait.
    // Resolve dispatchers after the same waits: a queued symlink/PATH change
    // must not inherit the previous executable's eligibility for reuse.
    let resolved_tools = toolchain_paths(args, ctx)?;
    let dispatcher = resolved_tools.iter().any(|path| is_dispatcher(path));
    let evidence_supported = !resolved_tools.is_empty() && !dispatcher;
    let allow_reuse =
        args.get("reuse").and_then(|v| v.as_bool()).unwrap_or(true) && evidence_supported;
    let observed_outputs = if allow_reuse {
        outputs_key(args, ctx).await.ok()
    } else {
        None
    };
    let admitted = key(args, ctx).await?;
    if allow_reuse {
        let cached = SCHEDULER
            .get()
            .unwrap()
            .results
            .lock()
            .unwrap()
            .get(&admitted)
            .cloned();
        if let Some(cached) = cached
            && observed_outputs
                .as_ref()
                .is_some_and(|outputs| *outputs == cached.outputs)
        {
            let mut out = cached.outcome;
            out.call_id = call.id.clone();
            out.content = format!("[reused verification {admitted}]\n{}", out.content).into();
            return Ok(out);
        }
    }

    // A fresh attempt supersedes the old receipt even if it fails or is canceled.
    // `reuse:false` forces execution; it does not discard fresh successful evidence
    // needed by TaskResult to certify unchanged inputs and outputs.
    SCHEDULER
        .get()
        .unwrap()
        .results
        .lock()
        .unwrap()
        .remove(&admitted);

    let timeout = args
        .get("timeout_seconds")
        .and_then(|v| v.as_u64())
        .map(|v| Duration::from_secs(v.clamp(1, 86400)))
        .unwrap_or(ctx.timeout);
    let output = exec::run_shell_sandboxed(
        command,
        &ctx.cwd,
        timeout,
        ctx.truncation,
        ctx.sandbox.as_ref(),
    )
    .await
    .map_err(|e| e.to_string())?;
    let success = output.is_success();
    let mut output_evidence = if evidence_supported && success {
        outputs_key(args, ctx).await.ok()
    } else {
        None
    };
    let unchanged = key(args, ctx).await.is_ok_and(|after| after == admitted);
    if !unchanged {
        output_evidence = None;
    }
    let toolchain_note = if dispatcher {
        "dispatcher present; reuse disabled: declare the actual compiler/linker and its configuration instead of version-manager shims"
    } else {
        "resolved declared toolchain; undeclared dependencies are not certified"
    };
    let body = format!(
        "[verification {admitted}; exit_code={:?}; timed_out={}; reusable={}]\n[toolchain: {}; {toolchain_note}]\n{}",
        output.exit_code,
        output.timed_out,
        output_evidence.is_some(),
        serde_json::to_string(&resolved_tools).map_err(|e| e.to_string())?,
        output.content
    );
    let out = if success {
        ToolOutcome::ok(call.id.clone(), body)
    } else {
        ToolOutcome::error(call.id.clone(), body)
    };
    if let Some(outputs) = output_evidence {
        let mut cache = SCHEDULER.get().unwrap().results.lock().unwrap();
        if cache.len() >= 128 {
            cache.clear();
        }
        cache.insert(
            admitted,
            Verified {
                outcome: out.clone(),
                outputs,
            },
        );
    }
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn verify_unwraps_a_simple_whole_command_quote_for_declared_toolchain() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "input\n").unwrap();
        let ctx = ToolContext::new(&temp.0);
        let args = serde_json::json!({
            "command":"\"/bin/sh -c true\"",
            "inputs":["source"],
            "outputs":[],
            "toolchain":["/bin/sh"]
        });
        let call = ToolCall {
            id: "whole-quote".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        let first = run(&call, &args, &ctx).await;
        assert!(!first.is_error, "{}", first.content);
        assert!(first.content.contains("[normalized Verify recipe:"));
        let second = run(&call, &args, &ctx).await;
        assert!(!second.is_error, "{}", second.content);
        assert!(second.content.starts_with("[reused verification "));

        let unsafe_command = serde_json::json!({
            "command":"\"/bin/sh -c true; touch marker\"", "toolchain":["/bin/sh"]
        });
        assert!(!normalize_checkout_recipe(&unsafe_command, &ctx).1);
        assert!(!temp.0.join("marker").exists());
    }
    #[tokio::test]
    async fn verify_corrects_redundant_current_worktree_prefix_once() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        let cwd = temp.0.join(".modu/worktrees/task-1");
        std::fs::create_dir_all(cwd.join("app")).unwrap();
        std::fs::create_dir_all(cwd.join("reports")).unwrap();
        std::fs::write(cwd.join("app/input.txt"), "input\n").unwrap();
        let ctx = ToolContext::new(&cwd);
        let args = serde_json::json!({
            "command":"cd .modu/worktrees/task-1 && cat app/input.txt",
            "inputs":[".modu/worktrees/task-1/app/input.txt"],
            "outputs":[".modu/worktrees/task-1/reports"],
            "toolchain":["/bin/sh"]
        });
        let call = ToolCall {
            id: "normalized".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        let outcome = run(&call, &args, &ctx).await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.contains("[normalized Verify recipe:"));
        assert!(outcome.content.contains("input\n"));
        let absolute = serde_json::json!({
            "command":format!("cd {} && cat app/input.txt", cwd.display()),
            "inputs":[".modu/worktrees/task-1/app/input.txt"],
            "outputs":[".modu/worktrees/task-1/reports"],
            "toolchain":["/bin/sh"]
        });
        assert!(!run(&call, &absolute, &ctx).await.is_error);
        let other = serde_json::json!({
            "command":"cat app/input.txt",
            "inputs":[".modu/worktrees/task-2/app/input.txt"],
            "toolchain":["/bin/sh"]
        });
        assert!(!normalize_checkout_recipe(&other, &ctx).1);
        assert!(run(&call, &other, &ctx).await.is_error);
    }
    #[tokio::test]
    async fn verify_corrects_unambiguous_current_worktree_suffix_but_not_a_sibling() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        let cwd = temp
            .0
            .join(".modu/worktrees/task-session-1790471424711-51096-0-1");
        std::fs::create_dir_all(cwd.join("app")).unwrap();
        std::fs::write(cwd.join("app/input.txt"), "isolated input\n").unwrap();
        let ctx = ToolContext::new(&cwd);
        let short = serde_json::json!({
            "command":"cd .modu/worktrees/51096-0-1 && cat app/input.txt",
            "inputs":[".modu/worktrees/51096-0-1/app/input.txt"],
            "outputs":[".modu/worktrees/51096-0-1/reports"],
            "toolchain":["/bin/sh"]
        });
        let call = ToolCall {
            id: "short-current".into(),
            name: "Verify".into(),
            arguments: short.to_string().into(),
        };
        let corrected = run(&call, &short, &ctx).await;
        assert!(!corrected.is_error, "{}", corrected.content);
        assert!(corrected.content.contains("isolated input"));
        assert!(corrected.content.contains("[normalized Verify recipe:"));
        let traversal = serde_json::json!({
            "command":"cat app/input.txt",
            "inputs":[".modu/worktrees/51096-0-1/../other/app/input.txt"],
            "toolchain":["/bin/sh"]
        });
        assert!(!normalize_checkout_recipe(&traversal, &ctx).1);

        let sibling = temp.0.join(".modu/worktrees/51096-0-1");
        std::fs::create_dir_all(sibling.join("app")).unwrap();
        std::fs::write(sibling.join("app/input.txt"), "sibling input\n").unwrap();
        assert!(!normalize_checkout_recipe(&short, &ctx).1);
        let refused = run(&call, &short, &ctx).await;
        assert!(refused.is_error, "{}", refused.content);
        assert!(!refused.content.contains("isolated input"));
    }
    #[tokio::test]
    async fn receipt_validation_is_read_only_and_rejects_unknown_or_stale_evidence() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "input").unwrap();
        let ctx = ToolContext::new(&temp.0);
        let args = serde_json::json!({"command":"cat source > artifact; echo ran >> executions","inputs":["source"],"outputs":["artifact","executions"],"toolchain":["/bin/sh"]});
        let call = ToolCall {
            id: "receipt".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        assert!(!run(&call, &args, &ctx).await.is_error);
        let id = key(&args, &ctx).await.unwrap();
        assert!(verification_is_current(&args, &ctx, &id).await.unwrap());
        assert!(
            !verification_is_current(&args, &ctx, &"0".repeat(64))
                .await
                .unwrap()
        );
        std::fs::write(temp.0.join("source"), "other").unwrap();
        assert!(!verification_is_current(&args, &ctx, &id).await.unwrap());
        std::fs::write(temp.0.join("source"), "input").unwrap();
        std::fs::remove_file(temp.0.join("artifact")).unwrap();
        assert!(!verification_is_current(&args, &ctx, &id).await.unwrap());
        assert!(!temp.0.join("artifact").exists());
        assert_eq!(
            std::fs::read_to_string(temp.0.join("executions")).unwrap(),
            "ran\n"
        );
    }
    #[tokio::test]
    async fn changes_during_build_do_not_become_reusable_evidence() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "old").unwrap();
        let ctx = ToolContext::new(&temp.0);
        let args = serde_json::json!({"command":"echo started > started; sleep 0.15; cat source","inputs":["source"],"outputs":["started"],"toolchain":["/bin/sh"]});
        let call = ToolCall {
            id: "during".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        let (c, a, x) = (call.clone(), args.clone(), ctx.clone());
        let running = tokio::spawn(async move { run(&c, &a, &x).await });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !temp.0.join("started").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        std::fs::write(temp.0.join("source"), "new").unwrap();
        let result = running.await.unwrap();
        assert!(
            !result.is_error && result.content.contains("reusable=false"),
            "{}",
            result.content
        );
        assert!(
            !run(&call, &args, &ctx)
                .await
                .content
                .contains("reused verification")
        );
    }
    #[tokio::test]
    async fn cancelled_coalesced_waiter_does_not_cancel_build_owner() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "input").unwrap();
        let ctx = ToolContext::new(&temp.0);
        let args = serde_json::json!({"command":"echo started > started; sleep 0.15; echo done > artifact","inputs":["source"],"outputs":["started","artifact"],"toolchain":["/bin/sh"]});
        let call = ToolCall {
            id: "owner".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        let (c, a, x) = (call.clone(), args.clone(), ctx.clone());
        let owner = tokio::spawn(async move { run(&c, &a, &x).await });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !temp.0.join("started").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let (c, a, x) = (call.clone(), args.clone(), ctx.clone());
        let waiter = tokio::spawn(async move { run(&c, &a, &x).await });
        tokio::task::yield_now().await;
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert!(!owner.await.unwrap().is_error);
        assert_eq!(
            std::fs::read_to_string(temp.0.join("artifact")).unwrap(),
            "done\n"
        );
        assert!(
            run(&call, &args, &ctx)
                .await
                .content
                .contains("reused verification")
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn rustup_hardlink_is_not_certified_as_the_actual_compiler() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "input").unwrap();
        std::fs::write(temp.0.join("rustup"), "dispatcher fixture").unwrap();
        std::fs::hard_link(temp.0.join("rustup"), temp.0.join("rustc")).unwrap();
        let ctx = ToolContext::new(&temp.0);
        let args =
            serde_json::json!({"command":"echo pass","inputs":["source"],"toolchain":["./rustc"]});
        let call = ToolCall {
            id: "shim".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        let result = run(&call, &args, &ctx).await;
        assert!(
            !result.is_error
                && result.content.contains("dispatcher present")
                && result.content.contains("reusable=false"),
            "{}",
            result.content
        );
        assert!(
            !run(&call, &args, &ctx)
                .await
                .content
                .contains("reused verification")
        );
    }
    #[tokio::test]
    async fn deleted_or_modified_outputs_must_be_generated_again() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "input").unwrap();
        let ctx = ToolContext::new(&temp.0);
        let args = serde_json::json!({"command":"cat source > artifact","inputs":["source"],"outputs":["artifact"],"toolchain":["/bin/sh"]});
        let call = ToolCall {
            id: "outputs".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        assert!(!run(&call, &args, &ctx).await.is_error);
        std::fs::remove_file(temp.0.join("artifact")).unwrap();
        let missing = run(&call, &args, &ctx).await;
        assert!(
            !missing.content.contains("reused verification"),
            "{}",
            missing.content
        );
        assert_eq!(
            std::fs::read_to_string(temp.0.join("artifact")).unwrap(),
            "input"
        );
        std::fs::write(temp.0.join("artifact"), "tampered").unwrap();
        assert!(
            !run(&call, &args, &ctx)
                .await
                .content
                .contains("reused verification")
        );
        assert_eq!(
            std::fs::read_to_string(temp.0.join("artifact")).unwrap(),
            "input"
        );
    }
    #[tokio::test]
    async fn explicit_executable_names_resolve_from_path() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "input").unwrap();
        let ctx = ToolContext::new(&temp.0);
        let args =
            serde_json::json!({"command":"echo pass","inputs":["source"],"toolchain":["sh"]});
        let call = ToolCall {
            id: "names".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        let out = run(&call, &args, &ctx).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            run(&call, &args, &ctx)
                .await
                .content
                .contains("reused verification")
        );
    }
    #[cfg(unix)]
    #[test]
    fn bare_toolchain_names_ignore_cwd_shadow_files_but_explicit_paths_do_not() {
        use std::os::unix::fs::PermissionsExt;
        let temp = crate::snapshot::TempDir::new().unwrap();
        let bin = temp.0.join("bin");
        let workspace = temp.0.join("workspace");
        std::fs::create_dir(&bin).unwrap();
        std::fs::create_dir(&workspace).unwrap();
        for directory in [&bin, &workspace] {
            std::fs::write(directory.join("compiler"), "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(
                directory.join("compiler"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let ctx = ToolContext::new(&workspace);
        let bare = serde_json::json!({"toolchain":["compiler"]});
        assert_eq!(
            toolchain_paths_with_search_path(&bare, &ctx, bin.as_os_str()).unwrap(),
            vec![bin.join("compiler").canonicalize().unwrap()]
        );
        let explicit = serde_json::json!({"toolchain":["./compiler"]});
        assert_eq!(
            toolchain_paths_with_search_path(&explicit, &ctx, bin.as_os_str()).unwrap(),
            vec![workspace.join("compiler").canonicalize().unwrap()]
        );
    }
    #[tokio::test]
    async fn explicit_default_reuse_keeps_the_same_recipe_and_cached_success() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "input").unwrap();
        let ctx = ToolContext::new(&temp.0);
        let implicit = serde_json::json!({"command":"echo ran >> results", "inputs":["source"],
            "outputs":["results"], "toolchain":["/bin/sh"]});
        let mut explicit = implicit.clone();
        explicit["reuse"] = true.into();
        assert_eq!(recipe_id(&implicit, &ctx), recipe_id(&explicit, &ctx));
        assert_eq!(fingerprint(&implicit, &ctx), fingerprint(&explicit, &ctx));

        let first = ToolCall {
            id: "implicit".into(),
            name: "Verify".into(),
            arguments: implicit.to_string().into(),
        };
        let second = ToolCall {
            id: "explicit".into(),
            name: "Verify".into(),
            arguments: explicit.to_string().into(),
        };
        assert!(!run(&first, &implicit, &ctx).await.is_error);
        let reused = run(&second, &explicit, &ctx).await;
        assert!(
            !reused.is_error && reused.content.contains("reused verification"),
            "{}",
            reused.content
        );
        assert_eq!(
            std::fs::read_to_string(temp.0.join("results")).unwrap(),
            "ran\n"
        );

        explicit["reuse"] = false.into();
        let forced = run(&second, &explicit, &ctx).await;
        assert!(
            !forced.is_error && !forced.content.contains("reused verification"),
            "{}",
            forced.content
        );
        assert_eq!(
            std::fs::read_to_string(temp.0.join("results")).unwrap(),
            "ran\nran\n"
        );
    }

    #[tokio::test]
    async fn forced_verification_keeps_fresh_evidence_without_skipping_execution() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "input").unwrap();
        let ctx = ToolContext::new(&temp.0);
        let args = serde_json::json!({"command":"echo ran >> results", "inputs":["source"],
            "outputs":["results"], "toolchain":["/bin/sh"], "reuse":false});
        let call = ToolCall {
            id: "forced".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        for expected in ["ran\n", "ran\nran\n"] {
            let out = run(&call, &args, &ctx).await;
            assert!(!out.is_error, "{}", out.content);
            assert!(!out.content.contains("reused verification"));
            let id = out
                .content
                .strip_prefix("[verification ")
                .unwrap()
                .split(';')
                .next()
                .unwrap();
            assert!(
                verification_is_current(&args, &ctx, id).await.unwrap(),
                "{}",
                out.content
            );
            assert_eq!(
                std::fs::read_to_string(temp.0.join("results")).unwrap(),
                expected
            );
        }
        let id = key(&args, &ctx).await.unwrap();
        std::fs::write(temp.0.join("results"), "changed output").unwrap();
        assert!(!verification_is_current(&args, &ctx, &id).await.unwrap());
        std::fs::write(temp.0.join("results"), "ran\nran\n").unwrap();
        std::fs::write(temp.0.join("source"), "changed input").unwrap();
        assert!(!verification_is_current(&args, &ctx, &id).await.unwrap());
    }

    #[tokio::test]
    async fn forced_verification_failure_invalidates_previous_success() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "input").unwrap();
        let ctx = ToolContext::new(&temp.0);
        let mut args = serde_json::json!({"command":"test ! -e result && printf ok > result",
            "inputs":["source"], "outputs":["result"], "toolchain":["/bin/sh"]});
        let call = ToolCall {
            id: "first".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        let first = run(&call, &args, &ctx).await;
        assert!(!first.is_error, "{}", first.content);
        let id = first
            .content
            .strip_prefix("[verification ")
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        assert!(verification_is_current(&args, &ctx, id).await.unwrap());
        args["reuse"] = false.into();
        let forced = run(&call, &args, &ctx).await;
        assert!(forced.is_error, "{}", forced.content);
        assert_eq!(
            std::fs::read_to_string(temp.0.join("result")).unwrap(),
            "ok"
        );
        assert!(!verification_is_current(&args, &ctx, id).await.unwrap());
    }

    #[tokio::test]
    async fn reuse_requires_unchanged_source_and_toolchain_and_keeps_call_id() {
        let root = std::env::temp_dir().join(format!(
            "modu-verify-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("source"), "one").unwrap();
        let ctx = ToolContext::new(&root);
        let args = serde_json::json!({"command":"echo pass; echo ran >> results","inputs":["source"],"outputs":["results"],"toolchain":["/bin/sh"]});
        let call = ToolCall {
            id: "one".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        assert!(!run(&call, &args, &ctx).await.is_error);
        let second = ToolCall {
            id: "two".into(),
            ..call.clone()
        };
        let out = run(&second, &args, &ctx).await;
        assert!(out.content.contains("reused verification"));
        assert_eq!(out.call_id.as_ref(), "two");
        std::fs::write(root.join("source"), "two").unwrap();
        assert!(
            !run(&call, &args, &ctx)
                .await
                .content
                .contains("reused verification")
        );
        assert_eq!(
            std::fs::read_to_string(root.join("results"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        let _ = std::fs::remove_dir_all(root);
    }
    #[tokio::test]
    async fn concurrent_recipes_share_one_successful_execution() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "source").unwrap();
        let ctx = ToolContext::new(&temp.0);
        let args = serde_json::json!({"command":"sleep 0.1; echo ran >> results", "inputs":["source"], "outputs":["results"], "toolchain":["/bin/sh"]});
        let one = ToolCall {
            id: "first".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        let two = ToolCall {
            id: "second".into(),
            ..one.clone()
        };
        let (a, b) = tokio::join!(run(&one, &args, &ctx), run(&two, &args, &ctx));
        assert!(!a.is_error && !b.is_error, "{} {}", a.content, b.content);
        assert_eq!(
            std::fs::read_to_string(temp.0.join("results")).unwrap(),
            "ran\n"
        );
        assert_eq!(b.call_id.as_ref(), "second");
    }
    #[tokio::test]
    async fn cache_cannot_reuse_source_changed_while_waiting_for_recipe() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "old").unwrap();
        let ctx = ToolContext::new(&temp.0);
        let args = serde_json::json!({"command":"cat source", "inputs":["source"], "toolchain":["/bin/sh"]});
        let call = ToolCall {
            id: "race".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        assert!(run(&call, &args, &ctx).await.content.contains("old"));
        let old_key = recipe_id(&args, &ctx);
        let lock = lock_for(format!("recipe:{old_key}"));
        let guard = lock.lock().await;
        let (c, a, x) = (call.clone(), args.clone(), ctx.clone());
        let worker = tokio::spawn(async move { run(&c, &a, &x).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        std::fs::write(temp.0.join("source"), "new").unwrap();
        drop(guard);
        let out = worker.await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(!out.content.contains("reused verification"));
        assert!(out.content.contains("new"));
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn toolchain_switch_to_dispatcher_while_queued_cannot_create_reusable_evidence() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "input").unwrap();
        std::fs::write(temp.0.join("compiler-real"), "real compiler").unwrap();
        std::fs::write(temp.0.join("rustup"), "dispatcher").unwrap();
        std::os::unix::fs::symlink("compiler-real", temp.0.join("compiler")).unwrap();
        let ctx = ToolContext::new(&temp.0);
        let args = serde_json::json!({"command":"echo pass","inputs":["source"],"toolchain":["./compiler"]});
        let call = ToolCall {
            id: "queued-dispatcher".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        let lock = lock_for(format!("recipe:{}", recipe_id(&args, &ctx)));
        let guard = lock.lock().await;
        let (c, a, x) = (call.clone(), args.clone(), ctx.clone());
        let worker = tokio::spawn(async move { run(&c, &a, &x).await });
        tokio::time::timeout(Duration::from_secs(3), async {
            while Arc::strong_count(&lock) == 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        std::fs::remove_file(temp.0.join("compiler")).unwrap();
        std::os::unix::fs::symlink("rustup", temp.0.join("compiler")).unwrap();
        drop(guard);
        let out = worker.await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("reusable=false") && out.content.contains("dispatcher present"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("compiler-real"), "{}", out.content);
        assert!(
            !verification_is_current(&args, &ctx, &key(&args, &ctx).await.unwrap())
                .await
                .unwrap()
        );
    }
    #[tokio::test]
    async fn staging_without_worktree_changes_invalidates_git_verification() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .current_dir(&temp.0)
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        };
        git(&["init", "-q"]);
        std::fs::write(temp.0.join("a"), "old").unwrap();
        git(&["add", "a"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "initial",
        ]);
        std::fs::write(temp.0.join("a"), "new").unwrap();
        let ctx = ToolContext::new(&temp.0);
        let args = serde_json::json!({"command":"git diff --cached --quiet", "inputs":["."], "toolchain":["/usr/bin/git"]});
        let call = ToolCall {
            id: "git-state".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        assert!(!run(&call, &args, &ctx).await.is_error);
        git(&["add", "a"]);
        let changed = run(&call, &args, &ctx).await;
        assert!(changed.is_error, "{}", changed.content);
        assert!(!changed.content.contains("reused verification"));
    }
    #[tokio::test]
    async fn sandbox_contract_changes_invalidate_verification() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source"), "same").unwrap();
        let mut ctx = ToolContext::new(&temp.0);
        let args = serde_json::json!({"command":"echo pass", "inputs":["source"], "toolchain":["/bin/sh"]});
        let call = ToolCall {
            id: "boundary".into(),
            name: "Verify".into(),
            arguments: args.to_string().into(),
        };
        assert!(!run(&call, &args, &ctx).await.is_error);
        ctx.sandbox = Some(crate::sandbox::Sandbox::new(&temp.0, Vec::new()).unwrap());
        let changed = run(&call, &args, &ctx).await;
        assert!(!changed.content.contains("reused verification"));
    }

    #[test]
    fn default_inputs_skip_ignored_directories_but_keep_ignored_files() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        let root = temp.0.canonicalize().unwrap();
        std::fs::write(root.join(".gitignore"), "target/\n.env\n").unwrap();
        std::fs::write(root.join("src.rs"), "fn main() {}").unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::write(root.join("target/debug/out"), "build 1").unwrap();
        std::fs::write(root.join(".env"), "A=1").unwrap();
        let ctx = ToolContext::new(&root);
        let default = serde_json::json!({"command":"true","toolchain":["/bin/sh"]});
        let explicit = serde_json::json!({"command":"true","toolchain":["/bin/sh"],"inputs":["."]});
        let before = fingerprint(&default, &ctx).unwrap();
        let before_explicit = fingerprint(&explicit, &ctx).unwrap();
        std::fs::write(root.join("target/debug/out"), "build 2 (longer)").unwrap();
        assert_eq!(
            fingerprint(&default, &ctx).unwrap(),
            before,
            "build output is not a source"
        );
        assert_ne!(
            fingerprint(&explicit, &ctx).unwrap(),
            before_explicit,
            "declared inputs are honoured as given"
        );
        std::fs::write(root.join(".env"), "A=2").unwrap();
        assert_ne!(
            fingerprint(&default, &ctx).unwrap(),
            before,
            "an ignored file still counts"
        );
    }

    #[test]
    fn cached_digests_never_hide_a_content_change() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        let root = temp.0.canonicalize().unwrap();
        let file = root.join("input");
        std::fs::write(&file, "aaaa").unwrap();
        // Age the file past the racy window so its digest is cached.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let ctx = ToolContext::new(&root);
        let args = serde_json::json!({"command":"true","toolchain":["/bin/sh"],"inputs":["input"]});
        let first = fingerprint(&args, &ctx).unwrap();
        assert_eq!(fingerprint(&args, &ctx).unwrap(), first);
        // Same size, then the same old mtime restored: ctime still moves.
        std::fs::write(&file, "bbbb").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_ne!(fingerprint(&args, &ctx).unwrap(), first);
    }

    #[test]
    fn ignore_rules_from_the_repository_root_and_nested_files_both_apply() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        let repo = temp.0.canonicalize().unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        let cwd = repo.join("project");
        std::fs::create_dir_all(cwd.join("target")).unwrap();
        std::fs::create_dir_all(cwd.join("app/build")).unwrap();
        std::fs::create_dir_all(cwd.join("app/keep")).unwrap();
        std::fs::write(cwd.join("app/.gitignore"), "/build/\n").unwrap();
        std::fs::write(cwd.join("src.rs"), "x").unwrap();
        let mut stack = IgnoreStack::new(&cwd);
        assert!(
            stack.ignores_dir(&cwd.join("target")),
            "root .gitignore above cwd"
        );
        assert!(
            stack.ignores_dir(&cwd.join("app/build")),
            "nested .gitignore"
        );
        assert!(!stack.ignores_dir(&cwd.join("app/keep")));
        let ctx = ToolContext::new(&cwd);
        let args = serde_json::json!({"command":"true","toolchain":["/bin/sh"]});
        let before = fingerprint(&args, &ctx).unwrap();
        std::fs::write(cwd.join("app/build/out.bin"), "changed").unwrap();
        std::fs::write(cwd.join("target/out.bin"), "changed").unwrap();
        assert_eq!(fingerprint(&args, &ctx).unwrap(), before);
    }
}
