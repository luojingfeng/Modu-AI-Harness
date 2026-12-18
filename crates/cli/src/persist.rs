//! Session persistence: append-only JSONL, recoverable after a crash.
//!
//! # Why the format is a separate layer, not serde on `Turn`
//!
//! On-disk format is a **contract that outlives the in-memory struct**:
//! a session saved today must still load after `Turn` fields change next
//! week. Deriving serde would bind the two — every refactor becomes a
//! silent format break, and the symptom is "old sessions won't open",
//! looking unrelated to that refactor. So there are explicit `WireXxx`
//! types, conversion is concentrated and testable, and a `version` field
//! is there for future migrations.
//!
//! Same reason this layer lives in cli, not core: `modu-core` is
//! **zero-dependency** (see its Cargo.toml), and JSON needs serde.
//!
//! # Why append-only
//!
//! Overwrite means read-all then write-all; any crash in between loses
//! the whole session — and keeping it across a crash is the entire point
//! of persistence. Append has one atomicity requirement: each `write` is
//! one whole line. Worst case, only that last line is lost.
//!
//! # Why restore reads backwards from the end
//!
//! A long-task log can be tens of MB, and Modu's budget is **20MB per
//! task**. Loading the whole history into memory just to restore the
//! last few rounds would eat that budget — trading a persistence problem
//! for a memory problem.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use modu_core::{Block, Plan, PlanItem, PlanStatus, Role, Turn};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug)]
pub(crate) struct OwnedArchive {
    path: PathBuf,
    file: File,
    expected_length: u64,
    digest: Sha256,
}

impl OwnedArchive {
    pub(crate) fn new(path: PathBuf, file: File) -> io::Result<Self> {
        check_owned_file(&path, &file)?;
        if file.metadata()?.len() != 0 {
            return Err(io::Error::other("audit file was not empty"));
        }
        Ok(Self {
            path,
            file,
            expected_length: 0,
            digest: Sha256::new(),
        })
    }
    pub(crate) fn length(&self) -> io::Result<u64> {
        check_owned_file(&self.path, &self.file)?;
        if self.file.metadata()?.len() != self.expected_length {
            return Err(io::Error::other("audit file length changed"));
        }
        Ok(self.expected_length)
    }
    pub(crate) fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.length()?;
        self.file.write_all(bytes)?;
        self.file.sync_data()?;
        self.digest.update(bytes);
        self.expected_length += bytes.len() as u64;
        self.length()?;
        Ok(())
    }
    pub(crate) fn verify(&mut self) -> io::Result<()> {
        self.length()?;
        self.file.seek(SeekFrom::Start(0))?;
        let mut actual = Sha256::new();
        let mut buffer = [0u8; 65536];
        loop {
            let count = self.file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            actual.update(&buffer[..count]);
        }
        self.length()?;
        if actual.finalize() != self.digest.clone().finalize() {
            return Err(io::Error::other("audit file content changed"));
        }
        Ok(())
    }
}

pub(crate) fn check_owned_file(path: &Path, file: &File) -> io::Result<()> {
    let named = std::fs::symlink_metadata(path)?;
    let held = file.metadata()?;
    if !named.is_file() || named.file_type().is_symlink() {
        return Err(io::Error::other("audit path is not an owned regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if named.dev() != held.dev() || named.ino() != held.ino() || held.nlink() != 1 {
            return Err(io::Error::other("audit file identity changed"));
        }
    }
    Ok(())
}

/// On-disk format version.
///
/// A higher version is **refused**, not best-effort parsed: the new
/// version may have semantics this one cannot understand. Something that
/// looks usable but is wrong is more dangerous than a hard refuse.
pub const FORMAT_VERSION: u32 = 1;

/// Snapshot of a session's execution contract.
///
/// The working directory anchors historical paths. Model/protocol identify the
/// original execution; when that profile is no longer available, portable turns
/// can resume with the currently selected model. Provider-native state is bound
/// to its original model/account and is filtered when building a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHeader {
    pub version: u32,
    pub id: String,
    pub created_at_ms: u64,
    /// Working directory when the session was created. Resume elsewhere and paths drift.
    pub cwd: String,
    pub model: String,
    pub protocol: String,
}

impl SessionHeader {
    pub fn new(
        id: impl Into<String>,
        cwd: impl Into<String>,
        model: impl Into<String>,
        protocol: impl Into<String>,
    ) -> Self {
        Self {
            version: FORMAT_VERSION,
            id: id.into(),
            created_at_ms: now_ms(),
            cwd: cwd.into(),
            model: model.into(),
            protocol: protocol.into(),
        }
    }
}

/// Lightweight operational audit event persisted in `.jsonl` for post-mortem
/// diagnostics (model switches, worker rotation, goal reviews, turn failures).
/// Skipped when restoring model conversation history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEvent {
    pub ts_ms: u64,
    pub event: String,
    #[serde(default)]
    pub detail: serde_json::Value,
}

impl SessionEvent {
    pub fn new(event: impl Into<String>, detail: serde_json::Value) -> Self {
        Self {
            ts_ms: now_ms(),
            event: event.into(),
            detail,
        }
    }
}

/// One line in the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Header(SessionHeader),
    Turn(Turn),
    Event(SessionEvent),
}

/// Line parse failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// Not valid JSON.
    Malformed(String),
    /// Valid JSON, but not something this version can read.
    Unsupported(String),
    /// Version newer than this program.
    TooNew(u32),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::Malformed(e) => write!(f, "log line is not valid JSON: {e}"),
            ParseError::Unsupported(e) => {
                write!(f, "log line contains an unrecognised record: {e}")
            }
            ParseError::TooNew(v) => write!(
                f,
                "log format version {v} is newer than {FORMAT_VERSION} this program supports; refusing to parse — \
                 a forced read could yield history that looks usable but has different semantics"
            ),
        }
    }
}

impl std::error::Error for ParseError {}

// ── wire format ──

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireEntry {
    Header(SessionHeader),
    Turn(WireTurn),
    Event(SessionEvent),
}

#[derive(Debug, Serialize, Deserialize)]
struct WireTurn {
    role: WireRole,
    /// Missing or 0: re-estimate from content. Optional so the format
    /// stays robust both for "old records lacked this field" and for
    /// "the estimator has been improved".
    #[serde(default)]
    tokens: u32,
    /// Unix timestamp in milliseconds when this turn was encoded (optional for
    /// backwards compatibility with older v1 logs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ts_ms: Option<u64>,
    blocks: Vec<WireBlock>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireBlock {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    NativeResponse {
        json: String,
    },
    Image {
        media_type: String,
        data: String,
    },
    ToolCall {
        id: String,
        name: String,
        args: String,
    },
    ToolResult {
        call_id: String,
        content: String,
        is_error: bool,
    },
}

impl From<Role> for WireRole {
    fn from(r: Role) -> Self {
        match r {
            Role::System => WireRole::System,
            Role::User => WireRole::User,
            Role::Assistant => WireRole::Assistant,
            Role::Tool => WireRole::Tool,
        }
    }
}

impl From<WireRole> for Role {
    fn from(r: WireRole) -> Self {
        match r {
            WireRole::System => Role::System,
            WireRole::User => Role::User,
            WireRole::Assistant => Role::Assistant,
            WireRole::Tool => Role::Tool,
        }
    }
}

/// Encode one turn as **one line** (including the trailing newline).
pub fn encode_turn(turn: &Turn) -> String {
    let wire = WireTurn {
        role: turn.role().into(),
        tokens: turn.tokens(),
        ts_ms: Some(now_ms()),
        blocks: turn
            .blocks()
            .iter()
            .map(|b| match b {
                Block::Text(t) => WireBlock::Text {
                    text: t.to_string(),
                },
                Block::NativeResponse(t) => WireBlock::NativeResponse {
                    json: t.to_string(),
                },
                Block::Reasoning(t) => WireBlock::Reasoning {
                    text: t.to_string(),
                },
                Block::Image { media_type, data } => WireBlock::Image {
                    media_type: media_type.clone(),
                    data: data.to_string(),
                },
                Block::ToolCall { id, name, args } => WireBlock::ToolCall {
                    id: id.to_string(),
                    name: name.to_string(),
                    args: args.to_string(),
                },
                Block::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => WireBlock::ToolResult {
                    call_id: call_id.to_string(),
                    content: content.to_string(),
                    is_error: *is_error,
                },
            })
            .collect(),
    };
    let mut line = serde_json::to_string(&WireEntry::Turn(wire))
        .expect("turns contain only strings and bools; serialisation cannot fail");
    line.push('\n');
    line
}

/// Encode the session header as one line (including the trailing newline).
pub fn encode_header(header: &SessionHeader) -> String {
    let mut line = serde_json::to_string(&WireEntry::Header(header.clone()))
        .expect("session headers contain only strings and integers; serialisation cannot fail");
    line.push('\n');
    line
}

/// Encode one operational audit event as one line (including the trailing newline).
pub fn encode_event(event: &SessionEvent) -> String {
    let mut line = serde_json::to_string(&WireEntry::Event(event.clone()))
        .expect("session events serialize cleanly");
    line.push('\n');
    line
}

/// Parse one log line.
pub fn parse_line(line: &str) -> Result<Entry, ParseError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(ParseError::Malformed("empty line".into()));
    }
    let wire: WireEntry =
        serde_json::from_str(trimmed).map_err(|e| ParseError::Malformed(e.to_string()))?;

    match wire {
        WireEntry::Header(h) => {
            if h.version > FORMAT_VERSION {
                return Err(ParseError::TooNew(h.version));
            }
            Ok(Entry::Header(h))
        }
        WireEntry::Event(e) => Ok(Entry::Event(e)),
        WireEntry::Turn(t) => {
            let role: Role = t.role.into();
            let blocks: Vec<Block> = t
                .blocks
                .into_iter()
                .map(|b| match b {
                    WireBlock::Text { text } => Block::Text(text.into()),
                    WireBlock::Reasoning { text } => Block::Reasoning(text.into()),
                    WireBlock::NativeResponse { json } => Block::NativeResponse(json.into()),
                    WireBlock::Image { media_type, data } => Block::Image {
                        media_type,
                        data: data.into(),
                    },
                    WireBlock::ToolCall { id, name, args } => Block::ToolCall {
                        id: id.into(),
                        name: name.into(),
                        args: args.into(),
                    },
                    WireBlock::ToolResult {
                        call_id,
                        content,
                        is_error,
                    } => Block::ToolResult {
                        call_id: call_id.into(),
                        content: content.into(),
                        is_error,
                    },
                })
                .collect();

            if blocks.is_empty() {
                return Err(ParseError::Unsupported(
                    "a turn has no content blocks".into(),
                ));
            }
            // Stored token count is the provider's exact figure; prefer it.
            // Fall back to an estimate only when it is missing.
            let tokens = if t.tokens > 0 {
                t.tokens
            } else {
                blocks
                    .iter()
                    .map(|b| match b {
                        Block::Text(t) | Block::Reasoning(t) | Block::NativeResponse(t) => {
                            modu_core::estimate_tokens(t)
                        }
                        Block::Image { .. } => 1024,
                        Block::ToolCall { name, args, .. } => {
                            modu_core::estimate_tokens(name) + modu_core::estimate_tokens(args)
                        }
                        Block::ToolResult { content, .. } => modu_core::estimate_tokens(content),
                    })
                    .sum()
            };
            Ok(Entry::Turn(Turn::new(role, blocks, tokens)))
        }
    }
}

// ── todo list ──

#[derive(Debug, Serialize, Deserialize)]
struct WirePlan {
    version: u32,
    items: Vec<WirePlanItem>,
}

#[derive(Debug, Serialize, Deserialize)]
struct WirePlanItem {
    step: String,
    status: WirePlanStatus,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WirePlanStatus {
    Pending,
    InProgress,
    Completed,
}

impl From<PlanStatus> for WirePlanStatus {
    fn from(s: PlanStatus) -> Self {
        match s {
            PlanStatus::Pending => WirePlanStatus::Pending,
            PlanStatus::InProgress => WirePlanStatus::InProgress,
            PlanStatus::Completed => WirePlanStatus::Completed,
        }
    }
}

impl From<WirePlanStatus> for PlanStatus {
    fn from(s: WirePlanStatus) -> Self {
        match s {
            WirePlanStatus::Pending => PlanStatus::Pending,
            WirePlanStatus::InProgress => PlanStatus::InProgress,
            WirePlanStatus::Completed => PlanStatus::Completed,
        }
    }
}

/// Encode the plan as JSON.
pub fn encode_plan(plan: &Plan) -> String {
    let wire = WirePlan {
        version: FORMAT_VERSION,
        items: plan
            .items()
            .iter()
            .map(|i| WirePlanItem {
                step: i.step.clone(),
                status: i.status.into(),
            })
            .collect(),
    };
    serde_json::to_string_pretty(&wire)
        .expect("plans contain only strings; serialisation cannot fail")
}

/// Parse a plan. Corrupt or invalid content returns `None`.
///
/// **Re-run validation** rather than trusting the file: it may have been
/// hand-edited, or truncated by an interrupted write. Loading a plan
/// with two items both in-progress would make that invariant a no-op.
pub fn parse_plan(text: &str) -> Option<Plan> {
    let wire: WirePlan = serde_json::from_str(text).ok()?;
    if wire.version > FORMAT_VERSION {
        return None;
    }
    let items: Vec<PlanItem> = wire
        .items
        .into_iter()
        .map(|i| PlanItem {
            step: i.step,
            status: i.status.into(),
        })
        .collect();
    Plan::validate(items).ok()
}

// ── workflow progress ──

/// Progress archive for one workflow.
///
/// A workflow finishes inside **one tool call**, so a process crash
/// loses that whole call — without an archive, a workflow that reached
/// phase three (already millions of tokens) can only start over. Saving
/// completed-phase reports lets a same-named workflow resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowCheckpoint {
    pub version: u32,
    /// Workflow name. Same-named workflows do not resume each other — the name is the identity.
    pub name: String,
    /// Completed phase titles, in order.
    pub done: Vec<String>,
    /// Per-phase reports, 1:1 with `done`.
    pub reports: Vec<Vec<String>>,
}

impl WorkflowCheckpoint {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            version: FORMAT_VERSION,
            name: name.into(),
            done: Vec::new(),
            reports: Vec::new(),
        }
    }

    /// Record one phase's result.
    pub fn push_phase(&mut self, title: impl Into<String>, reports: Vec<String>) {
        self.done.push(title.into());
        self.reports.push(reports);
    }

    /// Can this archive resume the phase sequence `titles`? If so, return
    /// the number of completed phases.
    ///
    /// Criterion is **title-by-title prefix match**: a changed order or
    /// title means this is another workflow (the model rewrote it).
    /// Reusing old reports would start later phases on stale input —
    /// worse than starting over, because it looks like it "resumed".
    pub fn resume_point(&self, titles: &[String]) -> Option<usize> {
        if self.done.is_empty() || self.done.len() > titles.len() {
            return None;
        }
        self.done
            .iter()
            .zip(titles)
            .all(|(a, b)| a == b)
            .then_some(self.done.len())
    }
}

/// Progress archive for one goal loop.
///
/// A goal loop spans many execute+review rounds. If the process is
/// killed after a round, completed iterations must not reset the
/// iteration budget — otherwise "at most 50 rounds" becomes 50 again
/// after every crash, and a long task never stops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalCheckpoint {
    pub version: u32,
    pub objective: String,
    /// Rounds that have already finished "execute + review".
    pub iterations: u32,
    /// Most recent independent review reason, so `/goal resume` hands the
    /// executor the exact remaining items instead of losing them across restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reason: Option<String>,
}

impl GoalCheckpoint {
    pub fn new(objective: impl Into<String>, iterations: u32) -> Self {
        Self {
            version: FORMAT_VERSION,
            objective: objective.into(),
            iterations,
            last_reason: None,
        }
    }

    pub fn with_last_reason(mut self, reason: Option<String>) -> Self {
        self.last_reason = reason;
        self
    }
}

// ── disk ──

/// Result of one restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    pub header: Option<SessionHeader>,
    pub turns: Vec<Turn>,
    /// Turns dropped because a tool call was issued with no result.
    ///
    /// Counted separately from `skipped`: that is lines that **cannot be
    /// parsed**; this is turns that **parse, but sending them on would be
    /// rejected by the provider**. Both are crash traces, but different
    /// causes; mixing them makes it look like the log is corrupt.
    pub dangling: usize,
    /// Number of bad lines skipped.
    ///
    /// **This number must be carried out, not swallowed**: non-zero means
    /// the last run aborted, which is the entire reason the restore path
    /// exists — hiding it, the user never knows they lost anything.
    pub skipped: usize,
}

/// Generate a new session id.
///
/// Timestamp first, so ids sort by time (`--sessions` output is readable
/// as-is); pid and a process-local sequence prevent same-millisecond collisions.
pub fn new_session_id() -> String {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("session-{}-{}-{sequence}", now_ms(), std::process::id())
}

/// Default session directory.
pub fn default_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".modu").join("sessions");
    }
    std::env::temp_dir().join("modu-sessions")
}

/// One session's log file.
#[derive(Debug, Clone)]
pub struct SessionLog {
    path: PathBuf,
    id: String,
    owned_file: Option<std::sync::Arc<std::sync::Mutex<OwnedArchive>>>,
    /// Append handle, opened once. Every turn used to reopen the file
    /// (open + write + close per message, and per copied turn on resume).
    appender: std::sync::Arc<std::sync::Mutex<Option<File>>>,
}

/// Active model context at a complete boundary of the append-only archive.
/// Later turns are replayed from that byte offset; old turns remain auditable.
#[derive(Serialize, Deserialize)]
struct ContextCheckpoint {
    version: u32,
    session_id: String,
    archive_bytes: u64,
    turns: Vec<String>,
}

impl SessionLog {
    /// Open a session of the given id under `dir`, writing a header if needed.
    ///
    /// If it exists, **append**, do not overwrite — overwrite would wipe
    /// the previous session, and the caller may simply not have realised
    /// the file was already there.
    pub fn open(dir: &Path, header: SessionHeader) -> io::Result<Self> {
        validate_session_id(&header.id)?;
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("{}.jsonl", header.id));
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(io::Error::other("session log must not be a symlink"));
        }
        let fresh = !path.exists();
        let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
        if fresh {
            f.write_all(encode_header(&header).as_bytes())?;
            f.flush()?;
        }
        Ok(Self {
            path,
            id: header.id,
            owned_file: None,
            appender: std::sync::Arc::new(std::sync::Mutex::new(Some(f))),
        })
    }

    /// Read an existing log without creating or rewriting anything.
    pub fn open_existing(dir: &Path, id: &str) -> io::Result<Self> {
        validate_session_id(id)?;
        let path = dir.join(format!("{id}.jsonl"));
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err(io::Error::other("session log must be a regular file"));
        }
        let header = read_header(&path)?
            .ok_or_else(|| io::Error::other("session header missing or unsupported"))?;
        if header.id != id {
            return Err(io::Error::other("session header ID mismatch"));
        }
        Ok(Self {
            path,
            id: id.into(),
            owned_file: None,
            appender: Default::default(),
        })
    }

    /// Stream the whole persisted history; preserve opaque reasoning and image blocks.
    pub fn load_all(&self) -> io::Result<Restored> {
        let mut out = Restored {
            header: read_header(&self.path)?,
            turns: Vec::new(),
            skipped: 0,
            dangling: 0,
        };
        for line in io::BufReader::new(File::open(&self.path)?).lines() {
            match parse_line(&line?) {
                Ok(Entry::Turn(turn)) => out.turns.push(turn),
                Ok(Entry::Header(_) | Entry::Event(_)) => {}
                Err(_) => out.skipped += 1,
            }
        }
        out.dangling = modu_core::truncate_to_valid_pairing(&mut out.turns);
        Ok(out)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// This session's **own** directory, for artefacts besides the log (snapshots, etc.).
    ///
    /// Must not use the parent of [`Self::path`] — that is `~/.modu/sessions`,
    /// **shared by every session**. Snapshots there would let a new
    /// session's `/undo` see files the previous session changed, and
    /// restore would roll them back to another time.
    ///
    /// Layout is `<dir>/<id>.jsonl`, so stripping the extension is this session's directory.
    pub fn session_dir(&self) -> PathBuf {
        self.path.with_extension("")
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Append one turn. Each write is one whole line — the premise that a crash loses at most one line.
    pub fn append(&self, turn: &Turn) -> io::Result<()> {
        if let Some(file) = &self.owned_file {
            let mut file = file
                .lock()
                .map_err(|_| io::Error::other("audit writer poisoned"))?;
            return file.append(encode_turn(turn).as_bytes());
        }
        self.append_bytes(encode_turn(turn).as_bytes())
    }

    /// Append already-encoded log lines through the cached handle.
    fn append_bytes(&self, bytes: &[u8]) -> io::Result<()> {
        let mut handle = self
            .appender
            .lock()
            .map_err(|_| io::Error::other("session log writer poisoned"))?;
        if handle.is_none() {
            *handle = Some(OpenOptions::new().append(true).open(&self.path)?);
        }
        let file = handle.as_mut().expect("opened above");
        let result = file.write_all(bytes).and_then(|_| file.flush());
        if result.is_err() {
            // Reopen next time rather than keep writing to a broken handle.
            *handle = None;
        }
        result
    }

    /// Append a lightweight operational event (`model_switched`, `worker_rotated`,
    /// `goal_review`, `turn_failed`, ...) without affecting restored model turns.
    pub fn append_event(&self, event: &str, detail: serde_json::Value) -> io::Result<()> {
        let encoded = encode_event(&SessionEvent::new(event, detail));
        if let Some(file) = &self.owned_file {
            let mut file = file
                .lock()
                .map_err(|_| io::Error::other("audit writer poisoned"))?;
            return file.append(encoded.as_bytes());
        }
        self.append_bytes(encoded.as_bytes())
    }

    /// Copy every turn of `source` into this log in one write.
    ///
    /// Resume used to parse each turn and append it separately (one
    /// open/write/close per turn). When the source loaded cleanly — nothing
    /// skipped, no dangling tool call trimmed — its turn lines are exactly
    /// what would be re-encoded, so they are copied byte for byte; otherwise
    /// the restored turns are encoded, still in one write.
    pub fn copy_turns_from(&self, source: &SessionLog, restored: &Restored) -> io::Result<()> {
        let mut out = String::new();
        if restored.skipped == 0 && restored.dangling == 0 {
            for line in io::BufReader::new(File::open(&source.path)?).lines() {
                let line = line?;
                if matches!(parse_line(&line), Ok(Entry::Turn(_))) {
                    out.push_str(&line);
                    out.push('\n');
                }
            }
        } else {
            for turn in &restored.turns {
                out.push_str(&encode_turn(turn));
            }
        }
        if out.is_empty() {
            return Ok(());
        }
        self.append_bytes(out.as_bytes())
    }

    pub(crate) fn from_owned_file(
        path: PathBuf,
        header: SessionHeader,
        file: File,
    ) -> io::Result<Self> {
        validate_session_id(&header.id)?;
        let mut file = OwnedArchive::new(path.clone(), file)?;
        file.append(encode_header(&header).as_bytes())?;
        Ok(Self {
            path,
            id: header.id,
            owned_file: Some(std::sync::Arc::new(std::sync::Mutex::new(file))),
            appender: Default::default(),
        })
    }

    pub(crate) fn archive_bytes(&self) -> io::Result<u64> {
        if let Some(file) = &self.owned_file {
            let file = file
                .lock()
                .map_err(|_| io::Error::other("audit writer poisoned"))?;
            return file.length();
        }
        Ok(self.path.metadata()?.len())
    }

    pub(crate) fn verify_archive(&self) -> io::Result<()> {
        match &self.owned_file {
            Some(file) => file
                .lock()
                .map_err(|_| io::Error::other("audit writer poisoned"))?
                .verify(),
            None => Err(io::Error::other("session is not an owned audit archive")),
        }
    }

    fn context_path(&self) -> PathBuf {
        self.path.with_extension("context.json")
    }

    pub fn save_context<'a>(&self, turns: impl Iterator<Item = &'a Turn>) -> io::Result<()> {
        let path = self.context_path();
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(io::Error::other("context checkpoint must not be a symlink"));
        }
        let checkpoint = ContextCheckpoint {
            version: FORMAT_VERSION,
            session_id: self.id.clone(),
            archive_bytes: std::fs::metadata(&self.path)?.len(),
            turns: turns.map(encode_turn).collect(),
        };
        let temporary = path.with_extension(format!("{}.tmp", new_session_id()));
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let result = (|| {
            serde_json::to_writer(&mut output, &checkpoint)?;
            output.flush()?;
            std::fs::rename(&temporary, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    }

    /// Missing checkpoints use legacy history. Invalid checkpoints are refused,
    /// rather than silently replacing a compacted context with the whole archive.
    pub fn load_context(&self) -> io::Result<Option<Vec<Turn>>> {
        let path = self.context_path();
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(io::Error::other(
                "context checkpoint must be a regular file",
            ));
        }
        let checkpoint: ContextCheckpoint = serde_json::from_reader(File::open(path)?)?;
        if checkpoint.version != FORMAT_VERSION || checkpoint.session_id != self.id {
            return Err(io::Error::other(
                "context checkpoint version or session mismatch",
            ));
        }
        if checkpoint.turns.is_empty() {
            return Err(io::Error::other("context checkpoint has no turns"));
        }
        let mut archive = File::open(&self.path)?;
        if checkpoint.archive_bytes == 0 || checkpoint.archive_bytes > archive.metadata()?.len() {
            return Err(io::Error::other(
                "context checkpoint archive offset is invalid",
            ));
        }
        archive.seek(SeekFrom::Start(checkpoint.archive_bytes - 1))?;
        let mut newline = [0];
        archive.read_exact(&mut newline)?;
        if newline != *b"\n" {
            return Err(io::Error::other(
                "context checkpoint is not at a record boundary",
            ));
        }
        let mut turns = Vec::new();
        for line in checkpoint.turns {
            match parse_line(&line).map_err(io::Error::other)? {
                Entry::Turn(turn) => turns.push(turn),
                Entry::Event(_) => {}
                Entry::Header(_) => return Err(io::Error::other("context contains a header")),
            }
        }
        modu_core::validate_tool_pairing(&turns.iter().collect::<Vec<_>>())
            .map_err(|_| io::Error::other("context checkpoint has unmatched tools"))?;
        for line in io::BufReader::new(archive).lines() {
            match parse_line(&line?).map_err(io::Error::other)? {
                Entry::Turn(turn) => turns.push(turn),
                Entry::Event(_) => {}
                Entry::Header(_) => return Err(io::Error::other("archive tail contains a header")),
            }
        }
        modu_core::truncate_to_valid_pairing(&mut turns);
        Ok(Some(turns))
    }

    /// On-disk path of the plan.
    fn plan_path(&self) -> PathBuf {
        self.path.with_extension("plan.json")
    }

    /// Save the todo list.
    ///
    /// **A separate file, rewritten whole** — the opposite of the
    /// append-only turn log, on purpose: the plan is "current state",
    /// not "history"; every update replaces the whole thing, and a read
    /// only needs the last copy. Scanning tens of MB of log backwards
    /// for the last record costs more than it saves (and that record
    /// may sit outside the "last N lines" window, showing up as "plan
    /// gone after restore").
    ///
    /// Write a temp file then rename rather than overwrite: rename is
    /// atomic on POSIX, so a reader sees either the old complete plan
    /// or the new complete plan, never a half. Worst case only the plan
    /// itself is lost — the real session history is in another file.
    pub fn save_plan(&self, plan: &Plan) -> io::Result<()> {
        let tmp = self.plan_path().with_extension("tmp");
        std::fs::write(&tmp, encode_plan(plan))?;
        std::fs::rename(&tmp, self.plan_path())
    }

    /// Read the todo list back. Missing or unreadable → `None`.
    pub fn load_plan(&self) -> Option<Plan> {
        parse_plan(&std::fs::read_to_string(self.plan_path()).ok()?)
    }

    /// Delete the persisted todo list file (`.plan.json`). Missing file is ok.
    pub fn clear_plan(&self) -> io::Result<()> {
        match std::fs::remove_file(self.plan_path()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Path of the workflow archive.
    fn workflow_path(&self) -> PathBuf {
        self.path.with_extension("workflow.json")
    }

    /// Save workflow progress. Same as the plan: **rewrite whole + atomic replace** —
    /// it is also "current state" not history; a read only needs the last copy.
    pub fn save_workflow(&self, cp: &WorkflowCheckpoint) -> io::Result<()> {
        let tmp = self.workflow_path().with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(cp)?)?;
        std::fs::rename(&tmp, self.workflow_path())
    }

    /// Read workflow progress back. Missing or unreadable → `None`.
    pub fn load_workflow(&self) -> Option<WorkflowCheckpoint> {
        let cp: WorkflowCheckpoint =
            serde_json::from_str(&std::fs::read_to_string(self.workflow_path()).ok()?).ok()?;
        (cp.version <= FORMAT_VERSION).then_some(cp)
    }

    /// Clear the workflow archive. Called when the workflow finishes.
    ///
    /// If left in place, the next same-named workflow would resume from
    /// this **already-finished** archive and skip the whole workflow —
    /// looking done, having done nothing.
    pub fn clear_workflow(&self) -> io::Result<()> {
        match std::fs::remove_file(self.workflow_path()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn goal_path(&self) -> PathBuf {
        self.path.with_extension("goal.json")
    }

    /// Save goal-loop progress. Same rewrite-whole + atomic replace as workflows.
    pub fn save_goal(&self, cp: &GoalCheckpoint) -> io::Result<()> {
        let tmp = self.goal_path().with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(cp)?)?;
        std::fs::rename(&tmp, self.goal_path())
    }

    /// Read goal-loop progress back. Missing or unreadable → `None`.
    pub fn load_goal(&self) -> Option<GoalCheckpoint> {
        let cp: GoalCheckpoint =
            serde_json::from_str(&std::fs::read_to_string(self.goal_path()).ok()?).ok()?;
        (cp.version <= FORMAT_VERSION).then_some(cp)
    }

    /// Clear the goal-loop archive. Called when the loop ends, so the next same objective is not treated as a resume.
    pub fn clear_goal(&self) -> io::Result<()> {
        match std::fs::remove_file(self.goal_path()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Read back the most recent `max_turns` turns.
    ///
    /// Read backwards from the end of the file, **do not load it whole** — see the serverle docs.
    pub fn load_recent(&self, max_turns: usize) -> io::Result<Restored> {
        let lines = read_tail_lines(&self.path, max_turns)?;
        let mut out = Restored {
            header: None,
            turns: Vec::new(),
            skipped: 0,
            dangling: 0,
        };
        // The session header can only be on the first line; a tail read may miss it, so read it from the front separately.
        out.header = read_header(&self.path)?;
        for line in lines {
            match parse_line(&line) {
                Ok(Entry::Turn(t)) => out.turns.push(t),
                // Duplicate headers and operational audit events are not model turns.
                Ok(Entry::Header(_) | Entry::Event(_)) => {}
                Err(_) => out.skipped += 1,
            }
        }
        // Crashes often happen while a tool is running: the assistant turn
        // is on disk, the result is not. Sending a request with an
        // unanswered tool_use is a provider 400, and the message index it
        // names will not match local turns. See
        // [`modu_core::truncate_to_valid_pairing`].
        out.dangling = modu_core::truncate_to_valid_pairing(&mut out.turns);
        Ok(out)
    }
}

/// Read the most recent `want` lines from the end of the file.
fn read_tail_lines(path: &Path, want: usize) -> io::Result<Vec<String>> {
    if want == 0 {
        return Ok(Vec::new());
    }
    let mut f = File::open(path)?;
    let mut pos = f.metadata()?.len();
    let mut buf: Vec<u8> = Vec::new();
    const BLOCK: u64 = 64 * 1024;

    while pos > 0 {
        let step = BLOCK.min(pos);
        pos -= step;
        f.seek(SeekFrom::Start(pos))?;
        let mut chunk = vec![0u8; step as usize];
        f.read_exact(&mut chunk)?;
        // Prepend the previous chunk so we have a continuous suffix.
        chunk.extend_from_slice(&buf);
        buf = chunk;
        // Ask for one extra line of slack: the first line in the buffer
        // is usually a half split by the block boundary, and it would
        // consume a slot.
        if buf.iter().filter(|b| **b == b'\n').count() > want {
            break;
        }
    }

    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() > want {
        lines.drain(..lines.len() - want);
    }
    Ok(lines.into_iter().map(str::to_string).collect())
}

/// Read the session header. It can only be on the first line, so only a small prefix of the file is read.
fn read_header(path: &Path) -> io::Result<Option<SessionHeader>> {
    let mut f = File::open(path)?;
    let mut buf = vec![0u8; 4096];
    let n = f.read(&mut buf)?;
    buf.truncate(n);
    let text = String::from_utf8_lossy(&buf);
    match text.lines().next().map(parse_line) {
        Some(Ok(Entry::Header(h))) => Ok(Some(h)),
        _ => Ok(None),
    }
}

/// List sessions in a directory, newest modification first.
pub fn list(dir: &Path) -> io::Result<Vec<(String, SystemTime)>> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(out); // missing directory means no sessions, not an error
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        // macOS writes AppleDouble siblings on external volumes. They are
        // metadata for a session file, never an independent session.
        if id.starts_with("._") {
            continue;
        }
        let modified = e
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        out.push((id.to_string(), modified));
    }
    out.sort_by_key(|(_, ts)| std::cmp::Reverse(*ts));
    Ok(out)
}

fn validate_session_id(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id.len() > 160
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid session ID",
        ));
    }
    Ok(())
}

/// Validate a selected history before interrupting the current task.
pub fn validate_resume(dir: &Path, id: &str) -> io::Result<()> {
    let restored = SessionLog::open_existing(dir, id)?.load_all()?;
    if restored.skipped > 0 {
        return Err(io::Error::other("saved session has damaged records"));
    }
    let header = restored
        .header
        .ok_or_else(|| io::Error::other("saved session header missing"))?;
    if !Path::new(&header.cwd).is_dir() {
        return Err(io::Error::other(
            "saved session working directory is unavailable",
        ));
    }
    Ok(())
}

pub fn summaries(dir: &Path) -> io::Result<Vec<modu_protocol::SessionSummary>> {
    let mut summaries = Vec::new();
    for (id, modified) in list(dir)? {
        let Ok(log) = SessionLog::open_existing(dir, &id) else {
            continue;
        };
        let Some(header) = read_header(log.path())? else {
            continue;
        };
        let mut title = String::new();
        // A first user prompt is sufficient for the picker; never expose tool payloads or reasoning.
        for line in io::BufReader::new(File::open(log.path())?).lines().take(64) {
            if let Ok(Entry::Turn(turn)) = parse_line(&line?)
                && turn.role() == Role::User
            {
                title = turn
                    .blocks()
                    .iter()
                    .filter_map(|b| {
                        if let Block::Text(t) = b {
                            Some(t.as_ref())
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(100)
                    .collect();
                break;
            }
        }
        if title.is_empty() {
            continue;
        }
        summaries.push(modu_protocol::SessionSummary {
            id,
            title,
            cwd: header.cwd,
            model: header.model,
            updated_at_ms: modified
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        });
    }
    Ok(summaries)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn native_response_items_survive_disk_roundtrip() {
        let line = r#"{"kind":"turn","role":"assistant","blocks":[{"type":"native_response","json":"{\"type\":\"reasoning\",\"encrypted_content\":\"opaque\"}"}]}"#;
        let entry = parse_line(line).expect("native provider state must be restorable");
        let Entry::Turn(turn) = entry else {
            panic!("expected turn")
        };
        assert_eq!(parse_line(&encode_turn(&turn)).unwrap(), Entry::Turn(turn));
    }

    #[test]
    fn historical_session_ids_cannot_escape_or_create_files() {
        let dir = std::env::temp_dir().join(super::new_session_id());
        for id in ["../escape", "/tmp/escape", "..", "", "a/b", "a\\b"] {
            assert!(super::SessionLog::open_existing(&dir, id).is_err());
        }
        assert!(!dir.exists());
    }
    #[test]
    fn complete_restore_keeps_opaque_blocks_and_summary_has_no_payload() {
        let dir = std::env::temp_dir().join(super::new_session_id());
        let log = super::SessionLog::open(
            &dir,
            super::SessionHeader::new("saved", "/tmp", "m", "openai"),
        )
        .unwrap();
        log.append(&modu_core::Turn::user("My first task")).unwrap();
        let turn = modu_core::Turn::new(
            modu_core::Role::Assistant,
            vec![
                modu_core::Block::Reasoning("opaque".into()),
                modu_core::Block::Text("reply".into()),
            ],
            2,
        );
        log.append(&turn).unwrap();
        let restored = super::SessionLog::open_existing(&dir, "saved")
            .unwrap()
            .load_all()
            .unwrap();
        assert_eq!(restored.turns[1], turn);
        let summaries = super::summaries(&dir).unwrap();
        assert_eq!(summaries[0].title, "My first task");
        assert_eq!(summaries[0].id, "saved");
        std::fs::remove_dir_all(dir).unwrap();
    }

    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "modu-persist-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    fn header() -> SessionHeader {
        SessionHeader::new("s1", "/w", "m", "anthropic")
    }

    // ── format ──

    #[test]
    fn a_turn_survives_a_round_trip() {
        let t = Turn::new(
            Role::Assistant,
            vec![
                Block::Text("想一下".into()),
                Block::ToolCall {
                    id: "c1".into(),
                    name: "Read".into(),
                    args: r#"{"path":"a.rs"}"#.into(),
                },
            ],
            42,
        );
        let back = parse_line(&encode_turn(&t)).unwrap();
        assert_eq!(back, Entry::Turn(t), "encode/decode must be lossless");
    }

    #[test]
    fn every_block_kind_survives_a_round_trip() {
        for block in [
            Block::Text("文本".into()),
            Block::Reasoning("opaque reasoning".into()),
            Block::Image {
                media_type: "image/png".into(),
                data: "AQID".into(),
            },
            Block::ToolCall {
                id: "i".into(),
                name: "n".into(),
                args: "{}".into(),
            },
            Block::ToolResult {
                call_id: "c".into(),
                content: "结果".into(),
                is_error: true,
            },
        ] {
            let t = Turn::new(Role::User, vec![block], 7);
            assert_eq!(parse_line(&encode_turn(&t)).unwrap(), Entry::Turn(t));
        }
    }

    #[test]
    fn the_stored_token_count_is_preferred_over_re_estimating() {
        // Stored is the provider's exact figure. Re-estimating would make
        // compaction decide from a number that is not real usage.
        let t = Turn::new(Role::User, vec![Block::Text("短".into())], 9999);
        match parse_line(&encode_turn(&t)).unwrap() {
            Entry::Turn(back) => assert_eq!(back.tokens(), 9999),
            other => panic!("expected a turn, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_token_count_is_re_estimated_rather_than_read_as_zero() {
        // 0 would make this turn occupy no window at all; compaction would then decide wrong.
        let line = r#"{"kind":"turn","role":"user","blocks":[{"type":"text","text":"一些内容"}]}"#;
        match parse_line(line).unwrap() {
            Entry::Turn(t) => assert!(t.tokens() > 0, "missing tokens should be re-estimated"),
            other => panic!("expected a turn, got {other:?}"),
        }
    }

    #[test]
    fn text_with_newlines_and_quotes_does_not_break_the_line_format() {
        // Core risk of the "one line per turn" convention: a newline in
        // the content would split one record into two lines; restore
        // would fail to parse the first half and invent an extra turn
        // from the second.
        let nasty = "第一行\n第二行\r\n带\"引号\"和\\反斜杠\t制表符";
        let t = Turn::user(nasty);
        let encoded = encode_turn(&t);
        assert_eq!(
            encoded.matches('\n').count(),
            1,
            "encoded result must contain exactly one newline (the trailing one)"
        );
        match parse_line(&encoded).unwrap() {
            Entry::Turn(back) => match &back.blocks()[0] {
                Block::Text(text) => assert_eq!(text.as_ref(), nasty),
                other => panic!("expected a text block, got {other:?}"),
            },
            other => panic!("expected a turn, got {other:?}"),
        }
    }

    #[test]
    fn a_newer_format_version_is_refused_outright() {
        // A forced read of a newer version could yield history that looks
        // usable but has different semantics — more dangerous than erroring.
        let h = SessionHeader {
            version: FORMAT_VERSION + 1,
            ..header()
        };
        let err = parse_line(&encode_header(&h)).unwrap_err();
        assert!(matches!(err, ParseError::TooNew(v) if v == FORMAT_VERSION + 1));
        assert!(err.to_string().contains("refusing to parse"));
    }

    #[test]
    fn garbage_and_empty_lines_are_rejected_not_panicking() {
        assert!(parse_line("").is_err());
        assert!(parse_line("   ").is_err());
        assert!(parse_line("{ 坏 JSON").is_err());
        assert!(parse_line("[]").is_err());
        assert!(parse_line(r#"{"kind":"turn","role":"user","blocks":[]}"#).is_err());
    }

    // ── disk ──

    #[test]
    fn a_session_round_trips_through_the_file() {
        let dir = tmp_dir("rt");
        let log = SessionLog::open(&dir, header()).unwrap();
        log.append(&Turn::user("你好")).unwrap();
        log.append(&Turn::assistant("在")).unwrap();

        let back = log.load_recent(10).unwrap();
        assert_eq!(back.skipped, 0);
        assert_eq!(back.header.unwrap().id, "s1");
        assert_eq!(back.turns.len(), 2);
        assert_eq!(back.turns[0].role(), Role::User);
        assert_eq!(back.turns[1].role(), Role::Assistant);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_most_recent_turns_are_read_back() {
        let dir = tmp_dir("recent");
        let log = SessionLog::open(&dir, header()).unwrap();
        for i in 0..50 {
            log.append(&Turn::user(format!("第 {i} 轮"))).unwrap();
        }
        let back = log.load_recent(5).unwrap();
        assert_eq!(back.turns.len(), 5, "only the last 5 turns");
        match &back.turns[4].blocks()[0] {
            Block::Text(t) => {
                assert_eq!(t.as_ref(), "第 49 轮", "order must be the original order")
            }
            other => panic!("expected a text block, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_tail_reader_works_across_block_boundaries() {
        // Every line exceeds one read block, so the first line in the
        // buffer is necessarily a half — untreated, that half JSON
        // becomes a line and restore yields a pile of bad rows.
        let dir = tmp_dir("bigblock");
        let log = SessionLog::open(&dir, header()).unwrap();
        let big = "x".repeat(200 * 1024);
        log.append(&Turn::user(big.clone())).unwrap();
        log.append(&Turn::user("最后一行")).unwrap();

        let back = log.load_recent(2).unwrap();
        assert_eq!(back.skipped, 0, "must not have bad lines");
        assert_eq!(back.turns.len(), 2);
        match &back.turns[1].blocks()[0] {
            Block::Text(t) => assert_eq!(t.as_ref(), "最后一行"),
            other => panic!("expected a text block, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── workflow resume ──

    fn cp(name: &str, done: &[(&str, &str)]) -> WorkflowCheckpoint {
        let mut c = WorkflowCheckpoint::new(name);
        for (title, report) in done {
            c.push_phase(*title, vec![(*report).to_string()]);
        }
        c
    }

    fn titles(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn a_checkpoint_resumes_at_the_right_phase() {
        let c = cp("流", &[("甲", "产出甲"), ("乙", "产出乙")]);
        assert_eq!(c.resume_point(&titles(&["甲", "乙", "丙"])), Some(2));
    }

    #[test]
    fn a_renamed_phase_invalidates_the_checkpoint() {
        // A changed title means this is another workflow (the model
        // rewrote it). Reusing old reports would start later phases on
        // stale input — worse than starting over, because it looks like
        // it "resumed".
        let c = cp("流", &[("甲", "产出甲")]);
        assert_eq!(c.resume_point(&titles(&["甲改过了", "乙"])), None);
    }

    #[test]
    fn a_reordered_phase_invalidates_the_checkpoint() {
        // Comparing as a set, not an order, would treat "investigate
        // then review" and "review then investigate" as the same plan.
        let c = cp("流", &[("甲", "x"), ("乙", "y")]);
        assert_eq!(c.resume_point(&titles(&["乙", "甲"])), None);
    }

    #[test]
    fn a_checkpoint_from_a_longer_plan_does_not_resume() {
        let c = cp("流", &[("甲", "x"), ("乙", "y"), ("丙", "z")]);
        assert_eq!(c.resume_point(&titles(&["甲", "乙"])), None);
    }

    #[test]
    fn an_empty_checkpoint_resumes_from_the_beginning() {
        // An empty archive is equivalent to no archive; it must not mean
        // anything other than "0 phases completed".
        assert_eq!(
            WorkflowCheckpoint::new("流").resume_point(&titles(&["甲"])),
            None
        );
    }

    #[test]
    fn a_checkpoint_survives_a_simulated_restart() {
        let dir = tmp_dir("wf-restart");
        let log = SessionLog::open(&dir, header()).unwrap();
        assert!(log.load_workflow().is_none());

        log.save_workflow(&cp("流", &[("甲", "产出甲")])).unwrap();
        let again = SessionLog::open(&dir, header()).unwrap();
        let back = again.load_workflow().unwrap();
        assert_eq!(back.name, "流");
        assert_eq!(back.done, vec!["甲"]);
        assert_eq!(back.reports, vec![vec!["产出甲".to_string()]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clearing_the_checkpoint_is_idempotent() {
        // Clear when the workflow finishes. If left, the next same-named
        // workflow would resume from this **already-finished** archive
        // and skip the whole workflow — looking done, having done nothing.
        let dir = tmp_dir("wf-clear");
        let log = SessionLog::open(&dir, header()).unwrap();
        log.save_workflow(&cp("流", &[("甲", "x")])).unwrap();
        log.clear_workflow().unwrap();
        assert!(log.load_workflow().is_none());
        log.clear_workflow()
            .expect("clearing again when already gone must not error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_workflow_checkpoint_is_dropped_rather_than_half_read() {
        let dir = tmp_dir("wf-corrupt");
        let log = SessionLog::open(&dir, header()).unwrap();
        std::fs::write(log.workflow_path(), "{ 半截").unwrap();
        assert!(log.load_workflow().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_workflow_checkpoint_lives_beside_the_log() {
        let dir = tmp_dir("wf-separate");
        let log = SessionLog::open(&dir, header()).unwrap();
        assert_ne!(log.path(), log.workflow_path());
        assert_ne!(log.plan_path(), log.workflow_path());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_goal_checkpoint_survives_a_simulated_restart() {
        let dir = tmp_dir("goal-restart");
        let log = SessionLog::open(&dir, header()).unwrap();
        log.save_goal(&GoalCheckpoint::new("把测试跑绿", 3))
            .unwrap();
        let again = SessionLog::open(&dir, header()).unwrap();
        let back = again.load_goal().unwrap();
        assert_eq!(back.objective, "把测试跑绿");
        assert_eq!(back.iterations, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clearing_the_goal_checkpoint_is_idempotent() {
        let dir = tmp_dir("goal-clear");
        let log = SessionLog::open(&dir, header()).unwrap();
        log.save_goal(&GoalCheckpoint::new("x", 1)).unwrap();
        log.clear_goal().unwrap();
        assert!(log.load_goal().is_none());
        log.clear_goal()
            .expect("clearing again when already gone must not error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_goal_checkpoint_is_dropped_rather_than_half_read() {
        let dir = tmp_dir("goal-corrupt");
        let log = SessionLog::open(&dir, header()).unwrap();
        std::fs::write(log.goal_path(), "{ 半截").unwrap();
        assert!(log.load_goal().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── dangling tool calls ──

    #[test]
    fn a_turn_with_an_unanswered_tool_call_is_dropped_on_restore() {
        // A crash is most likely while a tool is **running**: the
        // assistant turn is on disk, the result is not. Restoring as-is,
        // the next request goes out with an unanswered tool_use, the
        // provider 400s, and the message index it names will not match
        // local turns.
        let dir = tmp_dir("dangling");
        let log = SessionLog::open(&dir, header()).unwrap();
        log.append(&Turn::user("帮我读个文件")).unwrap();
        log.append(&Turn::new(
            Role::Assistant,
            vec![Block::ToolCall {
                id: "c1".into(),
                name: "Read".into(),
                args: "{}".into(),
            }],
            10,
        ))
        .unwrap();

        let back = log.load_recent(10).unwrap();
        assert_eq!(
            back.turns.len(),
            1,
            "keep only the turn with no dangling call"
        );
        assert_eq!(
            back.dangling, 1,
            "how many turns were dropped must be reported"
        );
        let refs: Vec<&Turn> = back.turns.iter().collect();
        modu_core::validate_tool_pairing(&refs).expect("restored history must be sendable as-is");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_complete_tool_round_trip_survives_restore() {
        // Negative control: a complete result must not drop anything.
        let dir = tmp_dir("paired");
        let log = SessionLog::open(&dir, header()).unwrap();
        log.append(&Turn::new(
            Role::Assistant,
            vec![Block::ToolCall {
                id: "c1".into(),
                name: "Read".into(),
                args: "{}".into(),
            }],
            10,
        ))
        .unwrap();
        log.append(&Turn::new(
            Role::Tool,
            vec![Block::ToolResult {
                call_id: "c1".into(),
                content: "内容".into(),
                is_error: false,
            }],
            10,
        ))
        .unwrap();

        let back = log.load_recent(10).unwrap();
        assert_eq!(back.turns.len(), 2);
        assert_eq!(back.dangling, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn several_truncated_rounds_are_all_dropped() {
        // One crash may truncate several rounds at once — keep dropping
        // from the tail until pairing is valid.
        let dir = tmp_dir("dangling-many");
        let log = SessionLog::open(&dir, header()).unwrap();
        log.append(&Turn::user("开始")).unwrap();
        for i in 0..3 {
            log.append(&Turn::new(
                Role::Assistant,
                vec![Block::ToolCall {
                    id: format!("c{i}").into(),
                    name: "Read".into(),
                    args: "{}".into(),
                }],
                10,
            ))
            .unwrap();
        }
        let back = log.load_recent(10).unwrap();
        assert_eq!(back.turns.len(), 1);
        assert_eq!(back.dangling, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_partially_answered_batch_is_dropped_whole() {
        // Only half a batch answered: what remains is a broken batch,
        // equally unsendable. Drop the whole batch — the model will
        // re-issue those calls.
        let dir = tmp_dir("partial");
        let log = SessionLog::open(&dir, header()).unwrap();
        log.append(&Turn::user("并行读两个")).unwrap();
        log.append(&Turn::new(
            Role::Assistant,
            vec![
                Block::ToolCall {
                    id: "c1".into(),
                    name: "Read".into(),
                    args: "{}".into(),
                },
                Block::ToolCall {
                    id: "c2".into(),
                    name: "Read".into(),
                    args: "{}".into(),
                },
            ],
            10,
        ))
        .unwrap();
        log.append(&Turn::new(
            Role::Tool,
            vec![Block::ToolResult {
                call_id: "c1".into(),
                content: "只回了一个".into(),
                is_error: false,
            }],
            10,
        ))
        .unwrap();

        let back = log.load_recent(10).unwrap();
        assert_eq!(back.turns.len(), 1, "a broken batch must be dropped whole");
        let refs: Vec<&Turn> = back.turns.iter().collect();
        modu_core::validate_tool_pairing(&refs).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_torn_last_line_is_skipped_rather_than_losing_the_session() {
        // The most likely crash leftover: a half-written last line.
        // It must only affect itself — earlier turns restore as usual.
        let dir = tmp_dir("torn");
        let log = SessionLog::open(&dir, header()).unwrap();
        log.append(&Turn::user("完整的一轮")).unwrap();
        {
            let mut f = OpenOptions::new().append(true).open(log.path()).unwrap();
            f.write_all(br#"{"kind":"turn","role":"user","blocks":[{"type":"te"#)
                .unwrap();
        }

        let back = log.load_recent(10).unwrap();
        assert_eq!(back.turns.len(), 1, "the complete turn must still be there");
        assert_eq!(
            back.skipped, 1,
            "bad-line count must be reported, not swallowed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reopening_an_existing_session_appends_instead_of_truncating() {
        // Overwrite would wipe the previous session, and the caller may
        // simply not have realised the file was already there.
        let dir = tmp_dir("reopen");
        let log = SessionLog::open(&dir, header()).unwrap();
        log.append(&Turn::user("第一段")).unwrap();
        drop(log);

        let again = SessionLog::open(&dir, header()).unwrap();
        again.append(&Turn::user("第二段")).unwrap();

        let back = again.load_recent(10).unwrap();
        assert_eq!(back.turns.len(), 2, "both segments must be there");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn listing_reports_sessions_newest_first() {
        let dir = tmp_dir("list");
        let mut h = header();
        h.id = "older".into();
        SessionLog::open(&dir, h).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut h2 = header();
        h2.id = "newer".into();
        SessionLog::open(&dir, h2).unwrap();

        let ids: Vec<String> = list(&dir).unwrap().into_iter().map(|(i, _)| i).collect();
        assert_eq!(ids, vec!["newer", "older"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn listing_a_missing_directory_is_empty_not_an_error() {
        // On first run the directory does not exist yet. Erroring would
        // make the harmless "list sessions" action fail.
        assert!(list(&tmp_dir("nonexistent")).unwrap().is_empty());
    }

    #[test]
    fn listing_excludes_appledouble_but_keeps_underscored_sessions() {
        let dir = tmp_dir("appledouble");
        for id in ["kept", "_kept"] {
            SessionLog::open(&dir, SessionHeader::new(id, "/tmp", "model", "protocol")).unwrap();
        }
        // Independent AppleDouble metadata fixture, not an empty user session.
        std::fs::write(
            dir.join("._metadata.jsonl"),
            [0x00, 0x05, 0x16, 0x07, 0, 2, 0, 0],
        )
        .unwrap();
        let mut ids: Vec<_> = list(&dir).unwrap().into_iter().map(|(id, _)| id).collect();
        ids.sort();
        assert_eq!(ids, vec!["_kept", "kept"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── plan on disk ──

    fn plan() -> Plan {
        Plan::validate(vec![
            PlanItem {
                step: "探查".into(),
                status: PlanStatus::Completed,
            },
            PlanItem {
                step: "改代码".into(),
                status: PlanStatus::InProgress,
            },
            PlanItem {
                step: "补测试".into(),
                status: PlanStatus::Pending,
            },
        ])
        .unwrap()
    }

    #[test]
    fn a_plan_survives_a_round_trip() {
        let p = plan();
        assert_eq!(parse_plan(&encode_plan(&p)).unwrap(), p);
    }

    #[test]
    fn a_saved_plan_survives_a_simulated_restart() {
        let dir = tmp_dir("plan-restart");
        let log = SessionLog::open(&dir, header()).unwrap();
        assert!(log.load_plan().is_none(), "nothing written yet means none");

        log.save_plan(&plan()).unwrap();
        // Read via a new SessionLog instance, simulating a restart.
        let again = SessionLog::open(&dir, header()).unwrap();
        let back = again.load_plan().unwrap();
        assert_eq!(back.progress(), (1, 3));
        assert_eq!(back.current().unwrap().step, "改代码");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saving_a_plan_replaces_the_previous_one() {
        // The plan is "current state" not "history": a read only needs
        // the last copy, so replace whole rather than append.
        let dir = tmp_dir("plan-replace");
        let log = SessionLog::open(&dir, header()).unwrap();
        log.save_plan(&plan()).unwrap();
        let smaller = Plan::validate(vec![PlanItem {
            step: "只剩一步".into(),
            status: PlanStatus::Pending,
        }])
        .unwrap();
        log.save_plan(&smaller).unwrap();

        assert_eq!(log.load_plan().unwrap().items().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_plan_lives_beside_the_log_not_inside_it() {
        // The plan is its own file, so a "scan last N lines" window
        // cannot miss it — a plan written 50 turns ago is invisible to
        // a line window.
        let dir = tmp_dir("plan-separate");
        let log = SessionLog::open(&dir, header()).unwrap();
        log.save_plan(&plan()).unwrap();

        assert!(log.path().exists());
        assert_ne!(log.path(), log.plan_path(), "must not be the same file");
        // The plan does not enter the turn log; loading turns must not see it.
        assert!(log.load_recent(10).unwrap().turns.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_plan_file_is_dropped_rather_than_half_read() {
        let dir = tmp_dir("plan-corrupt");
        let log = SessionLog::open(&dir, header()).unwrap();
        std::fs::write(log.plan_path(), "{ 半截的写入").unwrap();
        assert!(log.load_plan().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_invalid_plan_on_disk_is_refused_on_load() {
        // The file may have been hand-edited, or truncated. Loading a
        // plan with two items both in-progress would make that invariant
        // a no-op — so re-validate on load.
        let dir = tmp_dir("plan-invalid");
        let log = SessionLog::open(&dir, header()).unwrap();
        std::fs::write(
            log.plan_path(),
            r#"{"version":1,"items":[
                 {"step":"甲","status":"in_progress"},
                 {"step":"乙","status":"in_progress"}]}"#,
        )
        .unwrap();
        assert!(
            log.load_plan().is_none(),
            "a plan that violates the invariant must not load"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plan_from_a_newer_format_is_refused() {
        assert!(
            parse_plan(&format!(
                r#"{{"version":{},"items":[{{"step":"甲","status":"pending"}}]}}"#,
                FORMAT_VERSION + 1
            ))
            .is_none()
        );
    }

    #[test]
    fn reading_an_empty_session_yields_nothing_and_does_not_panic() {
        let dir = tmp_dir("empty");
        let log = SessionLog::open(&dir, header()).unwrap();
        let back = log.load_recent(10).unwrap();
        assert!(back.turns.is_empty());
        assert_eq!(back.header.unwrap().id, "s1", "the header is still there");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn operational_events_and_turn_timestamps_persist_without_polluting_restored_turns() {
        let dir = tmp_dir("events");
        let log = SessionLog::open(&dir, header()).unwrap();
        let t1 = Turn::user("hello");
        log.append(&t1).unwrap();
        log.append_event(
            "model_switched",
            serde_json::json!({"to_model": "deepseek-flash"}),
        )
        .unwrap();
        log.append_event("turn_failed", serde_json::json!({"code": 402}))
            .unwrap();
        let t2 = Turn::assistant("world");
        log.append(&t2).unwrap();

        let raw = std::fs::read_to_string(log.path()).unwrap();
        assert!(raw.contains("\"ts_ms\""), "{raw}");
        assert!(raw.contains("\"kind\":\"event\""), "{raw}");
        assert!(raw.contains("model_switched"), "{raw}");

        let restored = log.load_all().unwrap();
        assert_eq!(restored.turns, vec![t1.clone(), t2.clone()]);
        assert_eq!(restored.skipped, 0);

        let tail = log.load_recent(10).unwrap();
        assert_eq!(tail.turns, vec![t1, t2]);
        assert_eq!(tail.skipped, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
