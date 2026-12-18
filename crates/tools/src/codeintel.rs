//! Session-owned LSP services. Server selection is explicit; no installation.
use crate::ToolContext;
use modu_core::{ToolCall, ToolOutcome};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
};

const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;
const MAX_OPEN_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_OPEN_DOCUMENTS: usize = 16;
const MAX_WORKSPACE_PATHS: usize = 4096;
const MAX_WORKSPACE_BYTES: u64 = 32 * 1024 * 1024;

struct Server {
    child: tokio::process::Child,
    pgid: u32,
}
impl Drop for Server {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.pgid != 0 {
            unsafe {
                libc::kill(-(self.pgid as i32), libc::SIGKILL);
            }
        }
        let _ = self.child.start_kill();
    }
}

#[derive(Debug)]
struct Entry {
    sender: mpsc::Sender<Query>,
    abort: tokio::task::AbortHandle,
    active: Arc<AtomicUsize>,
    used: Instant,
}
impl Drop for Entry {
    fn drop(&mut self) {
        self.abort.abort();
    }
}
/// A context owns this pool; actors deliberately do not retain ToolContext/Pool.
/// Thus dropping the last session owner cancels and reaps all owned services.
#[derive(Debug)]
pub(crate) struct Pool {
    entries: Mutex<HashMap<String, Entry>>,
    max_servers: usize,
    idle: Duration,
}
impl Default for Pool {
    fn default() -> Self {
        Self::with_limits(4, Duration::from_secs(90))
    }
}
impl Pool {
    fn with_limits(max_servers: usize, idle: Duration) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            max_servers: max_servers.max(1),
            idle,
        }
    }
    fn connection(&self, key: String, init: Init) -> Result<(mpsc::Sender<Query>, Lease), String> {
        let mut entries = self.entries.lock().map_err(|_| "LSP pool poisoned")?;
        entries.retain(|_, e| !e.sender.is_closed());
        if !entries.contains_key(&key) {
            if entries.len() >= self.max_servers {
                let oldest = entries
                    .iter()
                    .filter(|(_, e)| e.active.load(Ordering::SeqCst) == 0)
                    .min_by_key(|(_, e)| e.used)
                    .map(|(k, _)| k.clone());
                if let Some(oldest) = oldest {
                    entries.remove(&oldest);
                } else {
                    return Err(
                        "LSP service capacity busy; retry after an active request completes".into(),
                    );
                }
            }
            let (sender, receiver) = mpsc::channel(16);
            let active = Arc::new(AtomicUsize::new(0));
            let idle = self.idle;
            let handle = tokio::spawn(serve(init, receiver, idle));
            entries.insert(
                key.clone(),
                Entry {
                    sender,
                    abort: handle.abort_handle(),
                    active,
                    used: Instant::now(),
                },
            );
        }
        let entry = entries.get_mut(&key).unwrap();
        entry.used = Instant::now();
        entry.active.fetch_add(1, Ordering::SeqCst);
        Ok((entry.sender.clone(), Lease(entry.active.clone())))
    }
}
struct Lease(Arc<AtomicUsize>);
impl Drop for Lease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct Init {
    cwd: PathBuf,
    argv: Vec<String>,
}
struct Query {
    permissions: modu_core::Permissions,
    path: PathBuf,
    uri: String,
    language: String,
    action: String,
    params: Value,
    reply: oneshot::Sender<Result<Value, String>>,
}
struct Document {
    path: PathBuf,
    language: String,
    hash: [u8; 32],
    version: i64,
    diagnostic_epoch: u64,
    bytes: usize,
    used: Instant,
    diagnostics: Option<Value>,
}
struct Session {
    _server: Server,
    writer: mpsc::Sender<Value>,
    writer_task: tokio::task::AbortHandle,
    messages: mpsc::Receiver<Result<Value, String>>,
    reader: tokio::task::AbortHandle,
    next_id: i64,
    next_version: i64,
    diagnostic_epoch: u64,
    pull_diagnostics: bool,
    documents: HashMap<String, Document>,
}
impl Drop for Session {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer_task.abort();
    }
}

pub(crate) fn configured_command(args: &Value) -> Option<String> {
    let config: Value = serde_json::from_str(&std::env::var("MODU_LSP_SERVERS").ok()?).ok()?;
    let argv = config
        .get(args.get("language")?.as_str()?)?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    (!argv.is_empty()).then(|| argv.iter().map(|s| quote(s)).collect::<Vec<_>>().join(" "))
}
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
pub async fn run(call: &ToolCall, args: &Value, ctx: &ToolContext) -> ToolOutcome {
    if args.get("action").and_then(Value::as_str) == Some("outline") {
        return match outline_query(args, ctx).await {
            Ok(value) => {
                let (text, _) = ctx.truncation.apply(&value.to_string());
                ToolOutcome::ok(call.id.clone(), text)
            }
            Err(e) => ToolOutcome::error(call.id.clone(), e),
        };
    }
    let config = std::env::var("MODU_LSP_SERVERS")
        .ok()
        .and_then(|v| serde_json::from_str::<Value>(&v).ok());
    let argv = config
        .as_ref()
        .and_then(|v| v.get(args["language"].as_str().unwrap_or("")))
        .and_then(Value::as_array)
        .and_then(|v| {
            v.iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        });
    let Some(argv) = argv.filter(|v| !v.is_empty()) else {
        return ToolOutcome::error(
            call.id.clone(),
            "No installed LSP server configured for this language. Set MODU_LSP_SERVERS to a JSON object mapping language names to executable argument arrays (or use action=\"outline\" for zero-config signature indexing); no installation was attempted.",
        );
    };
    run_configured(call, args, ctx, &argv).await
}

/// Zero-config structural signature outline for a source file (no LSP required).
async fn outline_query(args: &Value, ctx: &ToolContext) -> Result<Value, String> {
    let raw = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or("path required")?;
    let path = crate::builtin::resolve(ctx, raw);
    if let Some(reason) = ctx.permissions.check_read(&path).block_reason() {
        return Err(reason);
    }
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    if let Some(reason) = ctx.permissions.check_read(&path).block_reason() {
        return Err(reason);
    }
    let text = document(&path).await?;
    let language = args
        .get("language")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let symbols = extract_signature_outline(&text, &language);
    Ok(json!({
        "path": path.to_string_lossy(),
        "language": language,
        "count": symbols.len(),
        "symbols": symbols,
    }))
}

fn extract_signature_outline(text: &str, language: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let max_symbols = 512;
    for (idx, raw_line) in text.lines().enumerate() {
        if out.len() >= max_symbols {
            break;
        }
        let trimmed = raw_line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
        {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start().len();
        let kind = classify_signature_line(trimmed, language);
        if let Some(kind) = kind {
            let sig = trimmed
                .split('{')
                .next()
                .unwrap_or(trimmed)
                .trim_end()
                .chars()
                .take(160)
                .collect::<String>();
            out.push(json!({
                "line": idx + 1,
                "indent": indent,
                "kind": kind,
                "signature": sig,
            }));
        }
    }
    out
}

fn classify_signature_line(line: &str, language: &str) -> Option<&'static str> {
    let lang = language.to_ascii_lowercase();
    if matches!(lang.as_str(), "rust" | "rs" | "") {
        let rest = strip_rust_vis(line);
        if rest.starts_with("fn ")
            || rest.starts_with("async fn ")
            || rest.starts_with("unsafe fn ")
            || rest.starts_with("const fn ")
        {
            return Some("fn");
        }
        if rest.starts_with("struct ") {
            return Some("struct");
        }
        if rest.starts_with("enum ") {
            return Some("enum");
        }
        if rest.starts_with("trait ") || rest.starts_with("unsafe trait ") {
            return Some("trait");
        }
        if rest.starts_with("impl ")
            || rest.starts_with("impl<")
            || rest.starts_with("unsafe impl ")
        {
            return Some("impl");
        }
        if rest.starts_with("mod ") {
            return Some("mod");
        }
        if rest.starts_with("type ") {
            return Some("type");
        }
    }
    if matches!(lang.as_str(), "python" | "py" | "") {
        if line.starts_with("def ") || line.starts_with("async def ") {
            return Some("fn");
        }
        if line.starts_with("class ") {
            return Some("class");
        }
    }
    if matches!(lang.as_str(), "go" | "golang" | "") {
        if line.starts_with("func ") {
            return Some("fn");
        }
        if line.starts_with("type ") && (line.contains(" struct") || line.contains(" interface")) {
            return Some("type");
        }
    }
    if matches!(
        lang.as_str(),
        "typescript" | "ts" | "tsx" | "javascript" | "js" | "jsx" | ""
    ) {
        let rest = line
            .strip_prefix("export default ")
            .or_else(|| line.strip_prefix("export "))
            .unwrap_or(line);
        if rest.starts_with("function ") || rest.starts_with("async function ") {
            return Some("fn");
        }
        if rest.starts_with("class ") || rest.starts_with("abstract class ") {
            return Some("class");
        }
        if rest.starts_with("interface ") {
            return Some("interface");
        }
        if rest.starts_with("type ") && rest.contains('=') {
            return Some("type");
        }
    }
    None
}

fn strip_rust_vis(line: &str) -> &str {
    if let Some(rest) = line.strip_prefix("pub(")
        && let Some((_, after)) = rest.split_once(')')
    {
        return after.trim_start();
    }
    line.strip_prefix("pub ").unwrap_or(line)
}
async fn run_configured(
    call: &ToolCall,
    args: &Value,
    ctx: &ToolContext,
    argv: &[String],
) -> ToolOutcome {
    let timeout = args
        .get("timeout_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 60);
    match tokio::time::timeout(Duration::from_secs(timeout), query(args, ctx, argv)).await {
        Ok(Ok(value)) => {
            let (text, _) = ctx.truncation.apply(&value.to_string());
            ToolOutcome::ok(call.id.clone(), text)
        }
        Ok(Err(e)) => ToolOutcome::error(call.id.clone(), e),
        Err(_) => ToolOutcome::error(
            call.id.clone(),
            "LSP request timed out; this request was cancelled, shared service retained",
        ),
    }
}
async fn document(path: &Path) -> Result<String, String> {
    let metadata = tokio::fs::metadata(path).await.map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Err("LSP document must be a regular file".into());
    }
    if metadata.len() > MAX_DOCUMENT_BYTES as u64 {
        return Err("LSP document exceeds 1 MiB".into());
    }
    let mut text = String::new();
    tokio::fs::File::open(path)
        .await
        .map_err(|e| e.to_string())?
        .take((MAX_DOCUMENT_BYTES + 1) as u64)
        .read_to_string(&mut text)
        .await
        .map_err(|e| e.to_string())?;
    if text.len() > MAX_DOCUMENT_BYTES {
        return Err("LSP document exceeds 1 MiB".into());
    }
    Ok(text)
}
fn hash(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}
async fn query(args: &Value, ctx: &ToolContext, argv: &[String]) -> Result<Value, String> {
    let raw = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or("path required")?;
    let path = crate::builtin::resolve(ctx, raw);
    if let Some(reason) = ctx.permissions.check_read(&path).block_reason() {
        return Err(reason);
    }
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    if let Some(reason) = ctx.permissions.check_read(&path).block_reason() {
        return Err(reason);
    }
    let uri = reqwest::Url::from_file_path(&path)
        .map_err(|_| "invalid file URI")?
        .to_string();
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or("action required")?;
    if !matches!(
        action,
        "definition"
            | "references"
            | "diagnostics"
            | "hover"
            | "document_symbol"
            | "workspace_symbol"
    ) {
        return Err("action must be definition, references, diagnostics, hover, document_symbol, workspace_symbol, or outline".into());
    }
    let mut params = if action == "workspace_symbol" {
        let q = args.get("query").and_then(Value::as_str).unwrap_or("");
        json!({"query": q})
    } else {
        json!({"textDocument":{"uri":uri}})
    };
    if matches!(action, "definition" | "references" | "hover") {
        let line = args
            .get("line")
            .and_then(Value::as_u64)
            .ok_or("line is required")?;
        let character = args
            .get("character")
            .and_then(Value::as_u64)
            .ok_or("character is required")?;
        params["position"] = json!({"line":line,"character":character});
        if action == "references" {
            params["context"] = json!({"includeDeclaration":true});
        }
    }
    let command = argv.iter().map(|s| quote(s)).collect::<Vec<_>>().join(" ");
    if let Some(reason) = ctx
        .permissions
        .check_command(&command, &ctx.cwd)
        .block_reason()
    {
        return Err(reason);
    }
    let cwd = ctx.cwd.canonicalize().map_err(|e| e.to_string())?;
    let env: BTreeMap<_, _> = std::env::vars_os().collect();
    let key = format!(
        "{:x}",
        Sha256::digest(
            format!(
                "{cwd:?}|{argv:?}|{:?}|{:?}|{env:?}|{}",
                ctx.permissions, ctx.sandbox, args["language"]
            )
            .as_bytes()
        )
    );
    let wrapped = ctx
        .sandbox
        .as_ref()
        .map(|s| s.wrap(argv))
        .unwrap_or_else(|| argv.to_vec());
    let (sender, _lease) = ctx.lsp.connection(key, Init { cwd, argv: wrapped })?;
    let (reply, result) = oneshot::channel();
    sender
        .send(Query {
            permissions: ctx.permissions.clone(),
            path: path.clone(),
            uri,
            language: args["language"].as_str().unwrap_or("").into(),
            action: action.into(),
            params,
            reply,
        })
        .await
        .map_err(|_| "LSP service stopped; retry request")?;
    let result = result
        .await
        .map_err(|_| "LSP service stopped; retry request")??;
    if let Some(seen) = &ctx.seen {
        seen.note(&path);
    }
    Ok(result)
}
async fn serve(init: Init, mut queries: mpsc::Receiver<Query>, idle: Duration) {
    let mut session: Option<Session> = None;
    let mut witness = None;
    while let Ok(Some(mut query)) = tokio::time::timeout(idle, queries.recv()).await {
        if query.reply.is_closed() {
            continue;
        }
        // Every file can be a dependency, including unopened and ignored files.
        // Never certify reuse using document hashes or modification times alone.
        let before = match workspace_witness(&init.cwd, &query.permissions).await {
            Ok(value) if query.path.starts_with(&init.cwd) => value,
            Ok(_) => None,
            Err(error) => {
                session = None;
                let _ = query.reply.send(Err(error));
                continue;
            }
        };
        let mut tracked = Vec::new();
        if (before.is_none() || before != witness)
            && let Some(previous) = session.take()
        {
            tracked = previous
                .documents
                .values()
                .map(|doc| (doc.path.clone(), doc.language.clone()))
                .collect();
        }
        if session.is_none() {
            match tokio::time::timeout(Duration::from_secs(20), Session::start(init.clone())).await
            {
                Ok(Ok(mut started)) => {
                    let mut error = None;
                    for (path, language) in tracked {
                        if path.exists() {
                            let uri = reqwest::Url::from_file_path(&path).unwrap().to_string();
                            if let Err(reason) = started
                                .sync(&query.permissions, &path, &uri, &language)
                                .await
                            {
                                error = Some(reason);
                                break;
                            }
                        }
                    }
                    if let Some(error) = error {
                        let _ = query.reply.send(Err(error));
                        continue;
                    }
                    session = Some(started);
                    witness = before;
                }
                other => {
                    let error = match other {
                        Ok(Err(error)) => error,
                        _ => "LSP initialization timed out".into(),
                    };
                    let _ = query.reply.send(Err(error));
                    continue;
                }
            }
        }
        let current = session.as_mut().unwrap();
        let result = tokio::select! {
            _ = query.reply.closed() => None,
            result = current.execute(&query.permissions, &query.path, &query.uri, &query.language, &query.action, query.params.clone()) => Some(result),
        };
        if let Some(mut result) = result {
            let mut retire = before.is_none()
                || current.reader.is_finished()
                || current.writer_task.is_finished();
            if before.is_some() {
                match workspace_witness(&init.cwd, &query.permissions).await {
                    Ok(after) if after == before => {}
                    Ok(_) => {
                        retire = true;
                        result = Err(
                            "LSP workspace changed during query; retry against current content"
                                .into(),
                        );
                    }
                    Err(error) => {
                        retire = true;
                        result = Err(error);
                    }
                }
            }
            let _ = query.reply.send(result);
            if retire {
                session = None;
            }
        } else {
            // The independent reader always finishes frames; dropping this waiter
            // cannot corrupt framing or kill another caller's service.
            let id = current.next_id - 1;
            // Best effort: a saturated queue must not turn cancellation of
            // one waiter into termination of the shared service.
            let _ = write_message(
                &mut current.writer,
                &json!({"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":id}}),
            )
            .await;
            if before.is_none() {
                session = None;
            }
        }
    }
}
/// A missing witness means a fresh one-shot server, never reuse. No ignore
/// rules apply: hidden files, build metadata and ignored dependencies matter.
/// Symlinks, special files and oversized trees cannot prove the dependency set.
async fn workspace_witness(
    cwd: &Path,
    permissions: &modu_core::Permissions,
) -> Result<Option<[u8; 32]>, String> {
    let (cwd, permissions) = (cwd.to_owned(), permissions.clone());
    crate::blocking::run(move || workspace_witness_sync(&cwd, &permissions)).await?
}
fn should_skip_witness_dir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        name,
        ".git"
            | "target"
            | "node_modules"
            | ".modu"
            | "dist"
            | "build"
            | "__pycache__"
            | ".venv"
            | ".next"
            | ".nuxt"
            | ".cache"
    )
}

fn workspace_witness_sync(
    cwd: &Path,
    permissions: &modu_core::Permissions,
) -> Result<Option<[u8; 32]>, String> {
    let mut pending = vec![cwd.to_owned()];
    let mut paths = 0;
    let mut bytes = 0;
    let mut digest = Sha256::new();
    while let Some(path) = pending.pop() {
        paths += 1;
        if paths > MAX_WORKSPACE_PATHS {
            return Ok(None);
        }
        if let Some(reason) = permissions.check_read(&path).block_reason() {
            return Err(format!("LSP workspace fingerprint denied: {reason}"));
        }
        let metadata = std::fs::symlink_metadata(&path)
            .map_err(|error| format!("LSP workspace fingerprint: {error}"))?;
        if metadata.file_type().is_symlink() || (!metadata.is_dir() && !metadata.is_file()) {
            return Ok(None);
        }
        let relative = path.strip_prefix(cwd).map_err(|error| error.to_string())?;
        let name = relative.as_os_str().as_encoded_bytes();
        digest.update((name.len() as u64).to_le_bytes());
        digest.update(name);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            digest.update(metadata.permissions().mode().to_le_bytes());
        }
        if metadata.is_dir() {
            digest.update(b"directory");
            let mut children = Vec::new();
            for entry in std::fs::read_dir(&path)
                .map_err(|error| format!("LSP workspace fingerprint: {error}"))?
            {
                let child = entry.map_err(|error| error.to_string())?.path();
                if should_skip_witness_dir(&child) {
                    continue;
                }
                children.push(child);
                if paths + pending.len() + children.len() > MAX_WORKSPACE_PATHS {
                    return Ok(None);
                }
            }
            children.sort();
            pending.extend(children);
        } else {
            if metadata.len() > MAX_WORKSPACE_BYTES - bytes {
                return Ok(None);
            }
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let file = options
                .open(&path)
                .map_err(|error| format!("LSP workspace fingerprint: {error}"))?;
            if !file
                .metadata()
                .map_err(|error| error.to_string())?
                .is_file()
            {
                return Ok(None);
            }
            let mut content = Vec::new();
            std::io::Read::read_to_end(
                &mut std::io::Read::take(file, MAX_WORKSPACE_BYTES - bytes + 1),
                &mut content,
            )
            .map_err(|error| format!("LSP workspace fingerprint: {error}"))?;
            bytes += content.len() as u64;
            if bytes > MAX_WORKSPACE_BYTES {
                return Ok(None);
            }
            digest.update(b"file");
            digest.update((content.len() as u64).to_le_bytes());
            digest.update(&content);
        }
    }
    Ok(Some(digest.finalize().into()))
}
impl Session {
    async fn start(init: Init) -> Result<Self, String> {
        let mut cmd = tokio::process::Command::new(&init.argv[0]);
        cmd.args(&init.argv[1..])
            .current_dir(&init.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let child = cmd
            .spawn()
            .map_err(|e| format!("could not start configured LSP server: {e}"))?;
        let pgid = child.id().unwrap_or(0);
        let mut server = Server { child, pgid };
        let mut stdin = server.child.stdin.take().ok_or("missing LSP stdin")?;
        // Enough for one bounded document refresh batch. Enqueueing never
        // waits for this queue: a server publishing diagnostics while reading
        // changes can fill stdout, so waiting for stdin capacity before reading
        // those diagnostics would deadlock the two bounded pipes.
        let (writer, mut writes) = mpsc::channel(32);
        let writer_task = tokio::spawn(async move {
            while let Some(value) = writes.recv().await {
                if write_frame(&mut stdin, &value).await.is_err() {
                    break;
                }
            }
        });
        let mut reader = BufReader::new(server.child.stdout.take().ok_or("missing LSP stdout")?);
        let (tx, messages) = mpsc::channel(8);
        let reader_task = tokio::spawn(async move {
            loop {
                let value = read_message(&mut reader).await;
                let failed = value.is_err();
                if tx.send(value).await.is_err() || failed {
                    break;
                }
            }
        });
        let mut session = Self {
            _server: server,
            writer,
            writer_task: writer_task.abort_handle(),
            messages,
            reader: reader_task.abort_handle(),
            next_id: 2,
            next_version: 1,
            diagnostic_epoch: 0,
            pull_diagnostics: false,
            documents: HashMap::new(),
        };
        let root =
            reqwest::Url::from_directory_path(&init.cwd).map_err(|_| "invalid workspace URI")?;
        write_message(&mut session.writer, &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"processId":std::process::id(),"rootUri":root.as_str(),"capabilities":{"textDocument":{"diagnostic":{},"publishDiagnostics":{"versionSupport":true}}}}})).await?;
        let initialized = session.response(1, None).await?;
        session.pull_diagnostics = initialized["capabilities"]
            .get("diagnosticProvider")
            .is_some();
        write_message(
            &mut session.writer,
            &json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
        )
        .await?;
        Ok(session)
    }
    async fn sync(
        &mut self,
        permissions: &modu_core::Permissions,
        path: &Path,
        uri: &str,
        language: &str,
    ) -> Result<[u8; 32], String> {
        if let Some(reason) = permissions.check_read(path).block_reason() {
            return Err(reason);
        }
        let text = document(path).await?;
        let digest = hash(&text);
        let changed = self.documents.get(uri).is_none_or(|doc| doc.hash != digest);
        if !changed {
            let current = self.documents.get_mut(uri).unwrap();
            if current.diagnostic_epoch == self.diagnostic_epoch {
                current.used = Instant::now();
                return Ok(digest);
            }
        } else {
            self.invalidate_diagnostics();
        }
        while (!self.documents.contains_key(uri) && self.documents.len() >= MAX_OPEN_DOCUMENTS)
            || self
                .documents
                .iter()
                .filter(|(key, _)| key.as_str() != uri)
                .map(|(_, d)| d.bytes)
                .sum::<usize>()
                + text.len()
                > MAX_OPEN_DOCUMENT_BYTES
        {
            let oldest = self
                .documents
                .iter()
                .filter(|(key, _)| key.as_str() != uri)
                .min_by_key(|(_, d)| d.used)
                .map(|(uri, _)| uri.clone())
                .ok_or("LSP document budget exhausted")?;
            write_message(&mut self.writer, &json!({"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":oldest}}})).await?;
            self.documents.remove(&oldest);
            self.invalidate_diagnostics();
        }
        let version = self.next_version;
        self.next_version += 1;
        let event = if !self.documents.contains_key(uri) {
            json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":uri,"languageId":language,"version":version,"text":text}}})
        } else {
            json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{"textDocument":{"uri":uri,"version":version},"contentChanges":[{"text":text}]}})
        };
        write_message(&mut self.writer, &event).await?;
        self.documents.insert(
            uri.into(),
            Document {
                path: path.to_owned(),
                language: language.into(),
                hash: digest,
                version,
                diagnostic_epoch: self.diagnostic_epoch,
                bytes: text.len(),
                used: Instant::now(),
                diagnostics: None,
            },
        );
        Ok(digest)
    }
    fn invalidate_diagnostics(&mut self) {
        self.diagnostic_epoch += 1;
        for document in self.documents.values_mut() {
            document.diagnostics = None;
        }
    }
    async fn execute(
        &mut self,
        permissions: &modu_core::Permissions,
        path: &Path,
        uri: &str,
        language: &str,
        action: &str,
        params: Value,
    ) -> Result<Value, String> {
        // Resynchronize tracked files, including files changed by an external editor.
        let tracked: Vec<_> = self
            .documents
            .iter()
            .filter(|(key, _)| key.as_str() != uri)
            .map(|(key, doc)| (key.clone(), doc.path.clone(), doc.language.clone()))
            .collect();
        for (other_uri, other_path, other_language) in tracked {
            if other_path.exists() {
                self.sync(permissions, &other_path, &other_uri, &other_language)
                    .await?;
            } else {
                write_message(&mut self.writer, &json!({"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":other_uri}}})).await?;
                self.documents.remove(&other_uri);
                self.invalidate_diagnostics();
            }
        }
        let before = self.sync(permissions, path, uri, language).await?;
        let id = self.next_id;
        self.next_id += 1;
        let value = if action == "diagnostics" && !self.pull_diagnostics {
            if let Some(cached) = self.documents.get(uri).and_then(|d| d.diagnostics.clone()) {
                cached
            } else {
                self.response(id, Some(uri)).await?
            }
        } else {
            let method = match action {
                "definition" => "textDocument/definition",
                "references" => "textDocument/references",
                "hover" => "textDocument/hover",
                "document_symbol" => "textDocument/documentSymbol",
                "workspace_symbol" => "workspace/symbol",
                _ => "textDocument/diagnostic",
            };
            write_message(
                &mut self.writer,
                &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            )
            .await?;
            self.response(id, None).await?
        };
        if let Some(reason) = permissions.check_read(path).block_reason() {
            return Err(reason);
        }
        if hash(&document(path).await?) != before {
            return Err(
                "LSP document changed during query; retry against its current content".into(),
            );
        }
        for document_state in self.documents.values() {
            if let Some(reason) = permissions.check_read(&document_state.path).block_reason() {
                return Err(reason);
            }
            if hash(&document(&document_state.path).await?) != document_state.hash {
                return Err("LSP tracked document changed during query; retry against current workspace content".into());
            }
        }
        Ok(value)
    }
    async fn response(&mut self, id: i64, diagnostics: Option<&str>) -> Result<Value, String> {
        loop {
            let value = self
                .messages
                .recv()
                .await
                .ok_or("LSP server closed its output")??;
            if value["method"] == "textDocument/publishDiagnostics" {
                let uri = value["params"]["uri"].as_str().unwrap_or("");
                if let Some(doc) = self.documents.get_mut(uri) {
                    // Another tracked file may invalidate this document's
                    // diagnostics without changing its text. Require a fresh
                    // didChange version in the current workspace epoch; a
                    // queued notification for the old version cannot certify it.
                    if doc.diagnostic_epoch != self.diagnostic_epoch {
                        continue;
                    }
                    let version = value["params"]["version"].as_i64();
                    if version == Some(doc.version) {
                        doc.diagnostics = Some(value["params"]["diagnostics"].clone());
                        if diagnostics == Some(uri) {
                            return Ok(value["params"]["diagnostics"].clone());
                        }
                    } else if diagnostics == Some(uri) && version.is_none() {
                        return Err("LSP server omitted the diagnostic document version; use a server with pull diagnostics or versioned publishDiagnostics".into());
                    }
                }
                continue;
            }
            if value.get("method").is_some()
                && let Some(request_id) = value.get("id")
            {
                write_message(
                    &mut self.writer,
                    &json!({"jsonrpc":"2.0","id":request_id,"result":null}),
                )
                .await?;
                continue;
            }
            if diagnostics.is_none() && value["id"] == id {
                if let Some(error) = value.get("error") {
                    return Err(format!("LSP request failed: {error}"));
                }
                return Ok(value["result"].clone());
            }
        }
    }
}
async fn write_message(writer: &mut mpsc::Sender<Value>, value: &Value) -> Result<(), String> {
    writer.try_send(value.clone()).map_err(|error| match error {
        mpsc::error::TrySendError::Full(_) => {
            "LSP writer queue is full; retry after pending document updates finish".into()
        }
        mpsc::error::TrySendError::Closed(_) => "LSP writer stopped".into(),
    })
}
async fn write_frame(writer: &mut tokio::process::ChildStdin, value: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    writer
        .write_all(format!("Content-Length: {}\r\n\r\n", bytes.len()).as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    writer.write_all(&bytes).await.map_err(|e| e.to_string())?;
    writer.flush().await.map_err(|e| e.to_string())
}
async fn read_message(
    reader: &mut BufReader<tokio::process::ChildStdout>,
) -> Result<Value, String> {
    let mut size = None;
    let mut header_bytes = 0;
    loop {
        let mut line = String::new();
        let n = (&mut *reader)
            .take((8193 - header_bytes) as u64)
            .read_line(&mut line)
            .await
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("LSP server closed its output".into());
        }
        header_bytes += n;
        if header_bytes > 8192 {
            return Err("LSP header exceeds 8 KiB".into());
        }
        if line.trim().is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("Content-Length")
        {
            size = value.trim().parse::<usize>().ok();
        }
    }
    let n = size
        .filter(|n| *n <= 8 * 1024 * 1024)
        .ok_or("missing/oversized LSP Content-Length")?;
    let mut bytes = vec![0; n];
    reader
        .read_exact(&mut bytes)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid LSP JSON: {e}"))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn workspace_witness_covers_ignored_content_and_has_a_byte_bound() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        let permissions = modu_core::Permissions::new(&temp.0);
        std::fs::create_dir(temp.0.join("generated")).unwrap();
        std::fs::write(temp.0.join(".gitignore"), "generated/\n").unwrap();
        std::fs::write(temp.0.join("generated/dependency"), "old").unwrap();
        let first = workspace_witness_sync(&temp.0, &permissions)
            .unwrap()
            .unwrap();
        std::fs::write(temp.0.join("generated/dependency"), "new").unwrap();
        let second = workspace_witness_sync(&temp.0, &permissions)
            .unwrap()
            .unwrap();
        assert_ne!(first, second);
        std::fs::File::create(temp.0.join("oversized"))
            .unwrap()
            .set_len(MAX_WORKSPACE_BYTES + 1)
            .unwrap();
        assert_eq!(workspace_witness_sync(&temp.0, &permissions).unwrap(), None);
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_dependencies_use_fresh_one_shot_servers() {
        let (temp, argv, mut args, call) = fixture();
        std::fs::write(temp.state("external.rs"), "external_old").unwrap();
        std::os::unix::fs::symlink(temp.state("external.rs"), temp.0.join("dependency.rs"))
            .unwrap();
        let script = std::fs::read_to_string(temp.0.join("server.py"))
            .unwrap()
            .replace(
                "docs={}",
                "docs={}\ndependency_index=open('dependency.rs').read()",
            )
            .replace(
                "(d['version'],text)",
                "(d['version'],text+'|'+dependency_index)",
            );
        std::fs::write(temp.0.join("server.py"), script).unwrap();
        let ctx = ToolContext::new(&temp.0);
        args["action"] = json!("diagnostics");
        let before = run_configured(&call, &args, &ctx, &argv).await;
        assert!(
            !before.is_error && before.content.contains("external_old"),
            "{}",
            before.content
        );
        std::fs::write(temp.state("external.rs"), "external_new").unwrap();
        let after = run_configured(&call, &args, &ctx, &argv).await;
        assert!(
            !after.is_error && after.content.contains("external_new"),
            "{}",
            after.content
        );
        assert_eq!(
            std::fs::read_to_string(temp.state("starts"))
                .unwrap()
                .lines()
                .count(),
            2
        );
    }
    #[tokio::test]
    async fn dependency_changes_during_a_query_fail_closed() {
        let (temp, argv, mut args, call) = fixture();
        std::fs::write(temp.0.join("dependency.rs"), "old").unwrap();
        let script = std::fs::read_to_string(temp.0.join("server.py")).unwrap()
            .replace("import sys,json,os", "import sys,json,os,time")
            .replace("  if p.get('position',{}).get('line')==99:", "  if p.get('position',{}).get('line')==98:\n   with open(os.path.join(sys.argv[1],'waiting'),'w') as f:f.write('waiting')\n   while not os.path.exists(os.path.join(sys.argv[1],'release')):time.sleep(0.005)\n  if p.get('position',{}).get('line')==99:");
        std::fs::write(temp.0.join("server.py"), script).unwrap();
        let ctx = ToolContext::new(&temp.0);
        args["line"] = json!(98);
        let pending = tokio::spawn(async move { run_configured(&call, &args, &ctx, &argv).await });
        wait_file(&temp.state("waiting")).await;
        std::fs::write(temp.0.join("dependency.rs"), "new").unwrap();
        std::fs::write(temp.state("release"), "release").unwrap();
        let out = pending.await.unwrap();
        assert!(
            out.is_error && out.content.contains("workspace changed during query"),
            "{}",
            out.content
        );
    }
    #[tokio::test]
    async fn unopened_dependency_changes_restart_the_server_before_returning_diagnostics() {
        let (temp, argv, mut args, call) = fixture();
        std::fs::write(temp.0.join("dependency.rs"), "unopened_old").unwrap();
        let script = std::fs::read_to_string(temp.0.join("server.py"))
            .unwrap()
            .replace(
                "docs={}",
                "docs={}\ndependency_index=open('dependency.rs').read()",
            )
            .replace(
                "(d['version'],text)",
                "(d['version'],text+'|'+dependency_index)",
            );
        std::fs::write(temp.0.join("server.py"), script).unwrap();
        let ctx = ToolContext::new(&temp.0);
        args["action"] = json!("diagnostics");
        let before = run_configured(&call, &args, &ctx, &argv).await;
        assert!(
            !before.is_error && before.content.contains("unopened_old"),
            "{}",
            before.content
        );
        std::fs::write(temp.0.join("dependency.rs"), "unopened_new").unwrap();
        let after = run_configured(&call, &args, &ctx, &argv).await;
        assert!(
            !after.is_error
                && after.content.contains("unopened_new")
                && !after.content.contains("unopened_old"),
            "{}",
            after.content
        );
        assert_eq!(
            std::fs::read_to_string(temp.state("starts"))
                .unwrap()
                .lines()
                .count(),
            2
        );
    }
    #[tokio::test]
    async fn a_full_document_refresh_does_not_deadlock_on_diagnostic_backpressure() {
        let (temp, argv, mut args, call) = fixture();
        let ctx = ToolContext::new(&temp.0);
        for index in 0..16 {
            let path = format!("large-{index}.rs");
            std::fs::write(temp.0.join(&path), "small").unwrap();
            args["path"] = json!(path);
            let out = run_configured(&call, &args, &ctx, &argv).await;
            assert!(!out.is_error, "{}", out.content);
        }
        for index in 0..16 {
            std::fs::write(
                temp.0.join(format!("large-{index}.rs")),
                "x".repeat(64 * 1024),
            )
            .unwrap();
        }
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            run_configured(&call, &args, &ctx, &argv),
        )
        .await
        .expect("document refresh blocked on framed-pipe backpressure");
        assert!(!out.is_error, "{}", out.content);
    }
    #[tokio::test]
    async fn changing_a_dependency_invalidates_cached_diagnostics_and_old_queued_versions() {
        let (temp, argv, mut args, call) = fixture();
        std::fs::write(temp.0.join("dependency.rs"), "dependency_old").unwrap();
        let script=std::fs::read_to_string(temp.0.join("server.py")).unwrap()
            .replace("(d['version'],text)","(d['version'],'|'.join(v[0] for v in docs.values()))")
            .replace("  d=p['textDocument'];text=", "  if method=='textDocument/didChange' and p['textDocument']['uri'].endswith('dependency.rs'):\n   for old_uri,(old_text,old_version) in list(docs.items()):\n    send({'jsonrpc':'2.0','method':'textDocument/publishDiagnostics','params':{'uri':old_uri,'version':old_version,'diagnostics':[{'message':'queued_old_workspace'}]}})\n  d=p['textDocument'];text=");
        std::fs::write(temp.0.join("server.py"), script).unwrap();
        let ctx = ToolContext::new(&temp.0);
        args["path"] = json!("dependency.rs");
        assert!(!run_configured(&call, &args, &ctx, &argv).await.is_error);
        args["path"] = json!("source.rs");
        args["action"] = json!("diagnostics");
        let initial = run_configured(&call, &args, &ctx, &argv).await;
        assert!(
            !initial.is_error && initial.content.contains("dependency_old"),
            "{}",
            initial.content
        );
        std::fs::write(temp.0.join("dependency.rs"), "dependency_new").unwrap();
        let fresh = run_configured(&call, &args, &ctx, &argv).await;
        assert!(
            !fresh.is_error
                && fresh.content.contains("dependency_new")
                && !fresh.content.contains("dependency_old"),
            "{}",
            fresh.content
        );
    }
    #[tokio::test]
    async fn bounded_pool_does_not_evict_active_request_and_caps_open_documents() {
        let (temp, argv, mut args, call) = fixture();
        let mut ctx = ToolContext::new(&temp.0);
        ctx.lsp = Arc::new(Pool::with_limits(1, Duration::from_secs(10)));
        args["line"] = json!(99);
        let (c, a, x, v) = (call.clone(), args.clone(), ctx.clone(), argv.clone());
        let pending = tokio::spawn(async move { run_configured(&c, &a, &x, &v).await });
        wait_file(&temp.state("waiting")).await;
        let mut alternate = argv.clone();
        alternate.push("different config".into());
        args["line"] = json!(0);
        let busy = run_configured(&call, &args, &ctx, &alternate).await;
        assert!(
            busy.is_error && busy.content.contains("capacity busy"),
            "{}",
            busy.content
        );
        pending.abort();
        let _ = pending.await;
        for index in 0..20 {
            let path = format!("source-{index}.rs");
            std::fs::write(temp.0.join(&path), format!("file {index}")).unwrap();
            args["path"] = json!(path);
            let out = run_configured(&call, &args, &ctx, &argv).await;
            assert!(!out.is_error, "{}", out.content);
            let result: Value = serde_json::from_str(&out.content).unwrap();
            assert!(result["open"].as_u64().unwrap() <= MAX_OPEN_DOCUMENTS as u64);
        }
    }
    #[tokio::test]
    async fn unversioned_push_diagnostics_fail_closed() {
        let (temp, argv, mut args, call) = fixture();
        let script = std::fs::read_to_string(temp.0.join("server.py"))
            .unwrap()
            .replace("'version':v,", "");
        std::fs::write(temp.0.join("server.py"), script).unwrap();
        args["action"] = json!("diagnostics");
        let out = run_configured(&call, &args, &ToolContext::new(&temp.0), &argv).await;
        assert!(
            out.is_error
                && out
                    .content
                    .contains("omitted the diagnostic document version"),
            "{}",
            out.content
        );
    }
    struct FixtureDirectory(PathBuf, crate::snapshot::TempDir);
    impl FixtureDirectory {
        fn state(&self, name: &str) -> PathBuf {
            self.1.0.join(name)
        }
    }
    fn fixture() -> (FixtureDirectory, Vec<String>, Value, ToolCall) {
        let root = crate::snapshot::TempDir::new().unwrap();
        let workspace = root.0.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let temp = FixtureDirectory(workspace, root);
        std::fs::write(temp.0.join("source.rs"), "old").unwrap();
        std::fs::write(temp.0.join("server.py"), r#"import sys,json,os
docs={}
def send(m):
 data=json.dumps(m).encode();sys.stdout.buffer.write(('Content-Length: %d\r\n\r\n'%len(data)).encode()+data);sys.stdout.buffer.flush()
while True:
 h={}
 while True:
  line=sys.stdin.buffer.readline()
  if not line: sys.exit(0)
  if line in (b'\n',b'\r\n'): break
  k,v=line.decode().split(':',1);h[k.lower()]=v.strip()
 m=json.loads(sys.stdin.buffer.read(int(h['content-length'])))
 method=m['method'];p=m.get('params',{})
 if method=='initialize':
  with open(os.path.join(sys.argv[1],'starts'),'a') as f:f.write(str(os.getpid())+'\n')
  send({'jsonrpc':'2.0','id':m['id'],'result':{'capabilities':{}}})
 elif method in ('textDocument/didOpen','textDocument/didChange'):
  d=p['textDocument'];text=d.get('text',p.get('contentChanges',[{}])[0].get('text'));docs[d['uri']]=(text,d['version'])
  for v,msg in [(d['version']-1,'stale'),(d['version'],text)]:
   send({'jsonrpc':'2.0','method':'textDocument/publishDiagnostics','params':{'uri':d['uri'],'version':v,'diagnostics':[{'message':msg}]}})
 elif method=='textDocument/didClose':docs.pop(p['textDocument']['uri'],None)
 elif method=='$/cancelRequest':
  with open(os.path.join(sys.argv[1],'cancelled'),'a') as f:f.write(str(p['id'])+'\n')
 elif 'id' in m:
  if p.get('position',{}).get('line')==99:
   with open(os.path.join(sys.argv[1],'waiting'),'w') as f:f.write('waiting')
   continue
  send({'jsonrpc':'2.0','id':m['id'],'result':{'text':docs[p['textDocument']['uri']][0],'open':len(docs)}})
"#).unwrap();
        let argv = vec![
            "python3".into(),
            temp.0.join("server.py").display().to_string(),
            temp.1.0.display().to_string(),
        ];
        let args = json!({"action":"definition","path":"source.rs","language":"rust","line":0,"character":0});
        let call = ToolCall {
            id: "fixture".into(),
            name: "CodeIntel".into(),
            arguments: args.to_string().into(),
        };
        (temp, argv, args, call)
    }
    async fn wait_file(path: &Path) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn parallel_start_document_updates_and_versioned_diagnostics() {
        let (temp, argv, mut args, call) = fixture();
        let ctx = ToolContext::new(&temp.0);
        let (one, two) = tokio::join!(
            run_configured(&call, &args, &ctx, &argv),
            run_configured(&call, &args, &ctx, &argv)
        );
        assert!(
            !one.is_error && !two.is_error,
            "{} {}",
            one.content,
            two.content
        );
        assert_eq!(
            std::fs::read_to_string(temp.state("starts"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        std::fs::write(temp.0.join("source.rs"), "new").unwrap();
        let changed = run_configured(&call, &args, &ctx, &argv).await;
        assert!(changed.content.contains("new"), "{}", changed.content);
        args["action"] = json!("diagnostics");
        let diag = run_configured(&call, &args, &ctx, &argv).await;
        assert!(
            !diag.is_error && diag.content.contains("new") && !diag.content.contains("stale"),
            "{}",
            diag.content
        );
    }
    #[tokio::test]
    async fn cancelled_request_preserves_service_and_other_queued_caller() {
        let (temp, argv, mut args, call) = fixture();
        let ctx = ToolContext::new(&temp.0);
        let regular = args.clone();
        args["line"] = json!(99);
        let (c, a, x, v) = (call.clone(), args, ctx.clone(), argv.clone());
        let pending = tokio::spawn(async move { run_configured(&c, &a, &x, &v).await });
        wait_file(&temp.state("waiting")).await;
        let (c, a, x, v) = (call.clone(), regular, ctx.clone(), argv.clone());
        let next = tokio::spawn(async move { run_configured(&c, &a, &x, &v).await });
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        let result = tokio::time::timeout(Duration::from_secs(3), next)
            .await
            .unwrap()
            .unwrap();
        assert!(!result.is_error, "{}", result.content);
        wait_file(&temp.state("cancelled")).await;
        assert_eq!(
            std::fs::read_to_string(temp.state("starts"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
    #[cfg(unix)]
    async fn wait_dead(pid: i32) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn idle_ttl_and_last_context_drop_reap_services() {
        let (temp, argv, args, call) = fixture();
        let mut ctx = ToolContext::new(&temp.0);
        ctx.lsp = Arc::new(Pool::with_limits(1, Duration::from_millis(50)));
        assert!(!run_configured(&call, &args, &ctx, &argv).await.is_error);
        let pid = std::fs::read_to_string(temp.state("starts"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        wait_dead(pid).await;
        assert!(!run_configured(&call, &args, &ctx, &argv).await.is_error);
        let pid = std::fs::read_to_string(temp.state("starts"))
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .parse()
            .unwrap();
        drop(ctx);
        wait_dead(pid).await;
    }
    #[tokio::test]
    async fn workspace_and_permission_contracts_never_share_services() {
        let (temp, argv, args, call) = fixture();
        let ctx = ToolContext::new(&temp.0);
        assert!(!run_configured(&call, &args, &ctx, &argv).await.is_error);
        let mut changed = ctx.clone();
        changed.permissions = modu_core::Permissions::new(&temp.0).unrestricted();
        assert!(!run_configured(&call, &args, &changed, &argv).await.is_error);
        assert_eq!(
            std::fs::read_to_string(temp.state("starts"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        let (other, other_argv, other_args, other_call) = fixture();
        let other_ctx = ToolContext::new(&other.0).inherit_session_state_from(&ctx);
        assert!(
            !run_configured(&other_call, &other_args, &other_ctx, &other_argv)
                .await
                .is_error
        );
        assert_eq!(
            std::fs::read_to_string(other.state("starts"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
    #[tokio::test]
    async fn consecutive_queries_initialize_one_server() {
        let (temp, argv, args, call) = fixture();
        let ctx = ToolContext::new(&temp.0);
        for _ in 0..10 {
            let out = run_configured(&call, &args, &ctx, &argv).await;
            assert!(!out.is_error, "{}", out.content);
        }
        assert_eq!(
            std::fs::read_to_string(temp.state("starts"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
    #[tokio::test]
    async fn real_framed_jsonrpc_definition_references_and_diagnostics() {
        let root = std::env::temp_dir().join(format!(
            "modu-lsp-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("source.rs"), "fn main() {}\n").unwrap();
        let script = r#"import sys,json
while True:
 h={}
 while True:
  line=sys.stdin.buffer.readline()
  if not line: sys.exit(0)
  if line in (b'\n',b'\r\n'): break
  k,v=line.decode().split(':',1);h[k.lower()]=v.strip()
 m=json.loads(sys.stdin.buffer.read(int(h['content-length'])))
 if 'id' not in m: continue
 if m['method']=='initialize': result={'capabilities':{'diagnosticProvider':{}}}
 elif m['method']=='textDocument/diagnostic': result={'kind':'full','items':[{'message':'mock diagnostic'}]}
 else: result=[{'uri':m['params']['textDocument']['uri'],'range':{'start':{'line':0,'character':3},'end':{'line':0,'character':7}}}]
 data=json.dumps({'jsonrpc':'2.0','id':m['id'],'result':result}).encode();sys.stdout.buffer.write(('Content-Length: %d\r\n\r\n'%len(data)).encode()+data);sys.stdout.buffer.flush()
"#;
        std::fs::write(root.join("server.py"), script).unwrap();
        let ctx = ToolContext::new(&root);
        for action in ["definition", "references", "diagnostics"] {
            let args = json!({"action":action,"path":"source.rs","language":"rust","line":0,"character":3});
            let call = ToolCall {
                id: "lsp".into(),
                name: "CodeIntel".into(),
                arguments: args.to_string().into(),
            };
            let out = run_configured(
                &call,
                &args,
                &ctx,
                &[
                    "python3".into(),
                    root.join("server.py").display().to_string(),
                ],
            )
            .await;
            assert!(!out.is_error, "{action}: {}", out.content);
            assert!(out.content.contains(if action == "diagnostics" {
                "mock diagnostic"
            } else {
                "source.rs"
            }));
        }
        let _ = std::fs::remove_dir_all(root);
    }
    #[tokio::test]
    async fn misbehaving_servers_have_bounded_headers_and_deadlines() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        std::fs::write(temp.0.join("source.rs"), "fn main() {}").unwrap();
        let ctx = ToolContext::new(&temp.0);
        let args = json!({"action":"diagnostics","path":"source.rs","language":"rust","timeout_seconds":1});
        let call = ToolCall {
            id: "bounded".into(),
            name: "CodeIntel".into(),
            arguments: args.to_string().into(),
        };
        let oversized = run_configured(
            &call,
            &args,
            &ctx,
            &[
                "python3".into(),
                "-c".into(),
                "import sys,time;sys.stdout.write('x'*9000);sys.stdout.flush();time.sleep(10)"
                    .into(),
            ],
        )
        .await;
        assert!(oversized.is_error);
        assert!(
            oversized.content.contains("header exceeds"),
            "{}",
            oversized.content
        );
        let hung = run_configured(
            &call,
            &args,
            &ctx,
            &[
                "python3".into(),
                "-c".into(),
                "import time;time.sleep(10)".into(),
            ],
        )
        .await;
        assert!(hung.is_error);
        assert!(hung.content.contains("timed out"), "{}", hung.content);
    }
}
