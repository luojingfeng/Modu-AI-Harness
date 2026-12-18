//! Host-enabled job evidence, using the existing SessionLog wire format.
//! Unlike human progress previews, these archives retain complete turns.
use crate::persist::{Entry, OwnedArchive, SessionHeader, SessionLog, encode_turn, parse_line};
use modu_core::{Block, Role, ToolCall, ToolOutcome, Turn};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Clone)]
pub(crate) struct JobAudit {
    log: SessionLog,
    tool_log: SessionLog,
    shared: Arc<Shared>,
    writer: Arc<Mutex<()>>,
}

pub(crate) struct ToolAuditGuard {
    audit: JobAudit,
    call: ToolCall,
    waiting_for_result: bool,
}
impl ToolAuditGuard {
    pub(crate) fn received(&mut self) {
        self.waiting_for_result = false;
    }
}
impl Drop for ToolAuditGuard {
    fn drop(&mut self) {
        if self.waiting_for_result {
            let _ = self.audit.interrupted(&self.call);
        }
    }
}

struct Shared {
    directory: PathBuf,
    directory_handle: File,
    index: Mutex<OwnedArchive>,
    root_session_id: String,
    secret: String,
    failure: Mutex<Option<String>>,
    files: Mutex<Vec<SessionLog>>,
    active_tools: Mutex<std::collections::HashSet<(String, String)>>,
}

fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.into();
    }
    let mut patterns = vec![secret.to_string()];
    for _ in 0..3 {
        let encoded = serde_json::to_string(patterns.last().unwrap()).unwrap();
        patterns.push(encoded[1..encoded.len() - 1].to_string());
    }
    patterns.sort_by_key(|x| std::cmp::Reverse(x.len()));
    patterns.dedup();
    patterns.into_iter().fold(text.to_string(), |s, pattern| {
        s.replace(&pattern, "[REDACTED]")
    })
}

// All new files are opened relative to a held directory descriptor. A model
// replacing a pathname cannot redirect an append outside the task boundary.
#[cfg(unix)]
fn create_file(dir: &File, name: &str) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let name = std::ffi::CString::new(name).map_err(io::Error::other)?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDWR
                | libc::O_APPEND
                | libc::O_CREAT
                | libc::O_EXCL
                | libc::O_NOFOLLOW
                | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn create_directory(cwd: &Path, requested: &Path) -> io::Result<(PathBuf, PathBuf, File)> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::OpenOptionsExt;
    if !cwd.is_absolute() || !requested.is_absolute() {
        return Err(io::Error::other("audit paths must be absolute"));
    }
    let workspace = cwd.canonicalize()?;
    let rel = requested
        .strip_prefix(cwd)
        .or_else(|_| requested.strip_prefix(&workspace))
        .map_err(|_| io::Error::other("audit directory outside task cwd"))?;
    let names: Vec<_> = rel
        .components()
        .map(|c| match c {
            Component::Normal(n) => Ok(n),
            _ => Err(io::Error::other("invalid audit directory component")),
        })
        .collect::<io::Result<_>>()?;
    if names.is_empty() {
        return Err(io::Error::other("audit directory must be below task cwd"));
    }
    let mut handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&workspace)?;
    let mut path = workspace.clone();
    for (i, name) in names.iter().enumerate() {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(name.as_bytes()).map_err(io::Error::other)?;
        let rc = unsafe { libc::mkdirat(handle.as_raw_fd(), c.as_ptr(), 0o700) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::AlreadyExists || i + 1 == names.len() {
                return Err(e);
            }
        }
        let fd = unsafe {
            libc::openat(
                handle.as_raw_fd(),
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        handle = unsafe { File::from_raw_fd(fd) };
        path.push(name);
    }
    if path.canonicalize()? != path {
        return Err(io::Error::other("audit directory identity changed"));
    }
    Ok((workspace, path, handle))
}

#[cfg(not(unix))]
fn create_directory(_: &Path, _: &Path) -> io::Result<(PathBuf, PathBuf, File)> {
    Err(io::Error::other("job audit unavailable on this platform"))
}
#[cfg(not(unix))]
fn create_file(_: &File, _: &str) -> io::Result<File> {
    Err(io::Error::other("job audit unavailable on this platform"))
}

impl JobAudit {
    pub(crate) fn open(
        cwd: &Path,
        dir: &Path,
        model: &str,
        protocol: &str,
        secret: &str,
    ) -> io::Result<Self> {
        let (workspace, directory, directory_handle) = create_directory(cwd, dir)?;
        let header = SessionHeader::new(
            crate::persist::new_session_id(),
            redact_secret(&workspace.to_string_lossy(), secret),
            redact_secret(model, secret),
            redact_secret(protocol, secret),
        );
        let root_session_id = header.id.clone();
        let name = format!("{}.jsonl", header.id);
        let log = SessionLog::from_owned_file(
            directory.join(&name),
            header,
            create_file(&directory_handle, &name)?,
        )?;
        let tools_header = SessionHeader::new(
            format!("{root_session_id}-tools"),
            redact_secret(&workspace.to_string_lossy(), secret),
            redact_secret(model, secret),
            redact_secret(protocol, secret),
        );
        let tools_name = format!("{}.jsonl", tools_header.id);
        let tool_log = SessionLog::from_owned_file(
            directory.join(&tools_name),
            tools_header,
            create_file(&directory_handle, &tools_name)?,
        )?;
        let index = OwnedArchive::new(
            directory.join("audit-index.jsonl"),
            create_file(&directory_handle, "audit-index.jsonl")?,
        )?;
        let audit = Self {
            tool_log: tool_log.clone(),
            log: log.clone(),
            writer: Arc::new(Mutex::new(())),
            shared: Arc::new(Shared {
                directory,
                directory_handle,
                index: Mutex::new(index),
                root_session_id,
                secret: secret.into(),
                failure: Mutex::new(None),
                files: Mutex::new(vec![log, tool_log]),
                active_tools: Mutex::new(Default::default()),
            }),
        };
        audit.session_record(&audit.log, "turns", None, 0, cwd)?;
        audit.session_record(
            &audit.tool_log,
            "tool_journal",
            Some(audit.log.id()),
            0,
            cwd,
        )?;
        Ok(audit)
    }

    pub(crate) fn directory(&self) -> &Path {
        &self.shared.directory
    }
    pub(crate) fn session_id(&self) -> &str {
        self.log.id()
    }
    pub(crate) fn failure(&self) -> Option<String> {
        self.shared.failure.lock().unwrap().clone()
    }
    #[cfg(test)]
    pub(crate) fn active_tool_count(&self) -> usize {
        self.shared.active_tools.lock().unwrap().len()
    }

    fn record_failure(&self, error: &io::Error) {
        let mut failure = self.shared.failure.lock().unwrap();
        let detail = self.redact(&error.to_string());
        if let Some(first) = failure.as_mut() {
            if !first.contains(&detail) && first.len() + detail.len() < 8192 {
                first.push_str(" | ");
                first.push_str(&detail);
            }
        } else {
            *failure = Some(detail);
        }
    }

    fn tracked<T>(&self, result: io::Result<T>) -> io::Result<T> {
        if let Err(error) = &result {
            self.record_failure(error);
        }
        result
    }

    fn redact(&self, text: &str) -> String {
        redact_secret(text, &self.shared.secret)
    }

    fn redact_value(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.redact(text),
            Value::Array(values) => values.iter_mut().for_each(|v| self.redact_value(v)),
            Value::Object(values) => values.values_mut().for_each(|v| self.redact_value(v)),
            _ => {}
        }
    }

    fn check_directory(&self) -> io::Result<()> {
        // A symlink swap after startup must be a visible archive failure, even
        // though retained descriptors already prevent writes through the link.
        if self.shared.directory.canonicalize()? != self.shared.directory {
            return Err(io::Error::other("audit directory replaced"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let named = std::fs::symlink_metadata(&self.shared.directory)?;
            let held = self.shared.directory_handle.metadata()?;
            if named.file_type().is_symlink()
                || named.dev() != held.dev()
                || named.ino() != held.ino()
            {
                return Err(io::Error::other("audit directory identity changed"));
            }
        }
        Ok(())
    }

    fn index(&self, mut value: Value) -> io::Result<()> {
        self.tracked((|| {
            self.check_directory()?;
            value["format"] = json!(1);
            value["root_session_id"] = json!(self.shared.root_session_id);
            let mut file = self
                .shared
                .index
                .lock()
                .map_err(|_| io::Error::other("audit index poisoned"))?;
            self.redact_value(&mut value);
            let line = serde_json::to_string(&value)? + "\n";
            file.append(line.as_bytes())
        })())
    }

    fn session_record(
        &self,
        log: &SessionLog,
        stream: &str,
        parent: Option<&str>,
        agent_id: u64,
        cwd: &Path,
    ) -> io::Result<()> {
        self.index(json!({"type":"session", "session_id":log.id(), "parent_session_id":parent, "agent_id":agent_id, "stream":stream,"file":log.path().file_name().unwrap().to_string_lossy(), "cwd":cwd}))
    }

    pub(crate) fn child(
        &self,
        cwd: &Path,
        model: &str,
        protocol: &str,
        id: u64,
    ) -> io::Result<Self> {
        self.tracked((|| {
            self.check_directory()?;
            let child_cwd = cwd.canonicalize()?;
            let header = SessionHeader::new(
                crate::persist::new_session_id(),
                self.redact(&child_cwd.to_string_lossy()),
                self.redact(model),
                self.redact(protocol),
            );
            let name = format!("{}.jsonl", header.id);
            let log = SessionLog::from_owned_file(
                self.shared.directory.join(&name),
                header,
                create_file(&self.shared.directory_handle, &name)?,
            )?;
            let tools_header = SessionHeader::new(
                format!("{}-tools", log.id()),
                self.redact(&child_cwd.to_string_lossy()),
                self.redact(model),
                self.redact(protocol),
            );
            let tools_name = format!("{}.jsonl", tools_header.id);
            let tool_log = SessionLog::from_owned_file(
                self.shared.directory.join(&tools_name),
                tools_header,
                create_file(&self.shared.directory_handle, &tools_name)?,
            )?;
            self.shared
                .files
                .lock()
                .unwrap()
                .extend([log.clone(), tool_log.clone()]);
            let child = Self {
                log,
                tool_log,
                shared: self.shared.clone(),
                writer: Arc::new(Mutex::new(())),
            };
            child.session_record(&child.log, "turns", Some(self.log.id()), id, &child_cwd)?;
            child.session_record(
                &child.tool_log,
                "tool_journal",
                Some(child.log.id()),
                id,
                &child_cwd,
            )?;
            Ok(child)
        })())
    }

    pub(crate) fn append(&self, turn: &Turn) -> io::Result<()> {
        self.append_to(&self.log, "turn", turn)
    }

    pub(crate) fn tool_call(&self, call: &ToolCall) -> io::Result<()> {
        self.tracked((|| {
            if !self
                .shared
                .active_tools
                .lock()
                .unwrap()
                .insert((self.log.id().into(), call.id.to_string()))
            {
                return Err(io::Error::other("duplicate active audited tool call"));
            }
            self.append_to(
                &self.tool_log,
                "tool_call_started",
                &Turn::new(
                    Role::Assistant,
                    vec![Block::ToolCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        args: call.arguments.clone(),
                    }],
                    0,
                ),
            )
        })())
    }

    pub(crate) fn guard(&self, call: &ToolCall) -> ToolAuditGuard {
        ToolAuditGuard {
            audit: self.clone(),
            call: call.clone(),
            waiting_for_result: true,
        }
    }

    fn interrupted(&self, call: &ToolCall) -> io::Result<()> {
        let fact = json!({"call_id":call.id,"tool_name":call.name,"reason":"host_interrupted: execution future dropped before a result was received","result_received":false,"side_effects":"unknown"});
        let turn = Turn::new(Role::System, vec![Block::Text(fact.to_string().into())], 0);
        let result = self.append_to(&self.tool_log, "tool_interrupted", &turn);
        if result.is_ok() {
            self.shared
                .active_tools
                .lock()
                .unwrap()
                .remove(&(self.log.id().into(), call.id.to_string()));
        }
        self.record_failure(&io::Error::other(
            "host_interrupted: tool execution ended before result; side effects unknown",
        ));
        result
    }

    pub(crate) fn tool_result(&self, outcome: &ToolOutcome) -> io::Result<()> {
        let mut blocks = vec![Block::ToolResult {
            call_id: outcome.call_id.clone(),
            content: outcome.content.clone(),
            is_error: outcome.is_error,
        }];
        blocks.extend(outcome.images.iter().map(|image| Block::Image {
            media_type: image.media_type.clone(),
            data: image.data.clone(),
        }));
        self.tracked((|| {
            self.append_to(
                &self.tool_log,
                "tool_result_completed",
                &Turn::new(Role::Tool, blocks, 0),
            )?;
            if !self
                .shared
                .active_tools
                .lock()
                .unwrap()
                .remove(&(self.log.id().into(), outcome.call_id.to_string()))
            {
                return Err(io::Error::other("unmatched audited tool result"));
            }
            Ok(())
        })())
    }

    fn append_to(&self, log: &SessionLog, record_kind: &str, turn: &Turn) -> io::Result<()> {
        self.tracked((|| {
            self.check_directory()?;
            let _writer = self.writer.lock().map_err(|_| io::Error::other("audit writer poisoned"))?;
            let raw = encode_turn(turn);
            let mut redacted_value: Value = serde_json::from_str(&raw)?;
            self.redact_value(&mut redacted_value);
            let line = serde_json::to_string(&redacted_value)?;
            let redacted = match parse_line(&line).map_err(io::Error::other)? { Entry::Turn(t) => t, _ => return Err(io::Error::other("invalid audit turn")) };
            let byte_offset = log.archive_bytes()?;
            log.append(&redacted)?;
            let byte_length = log.archive_bytes()?.checked_sub(byte_offset).ok_or_else(||io::Error::other("audit file truncated"))?;
            let value: Value = serde_json::from_str(&line)?;
            let original: Value = serde_json::from_str(&raw)?;
            let blocks: Vec<_> = value["blocks"].as_array().unwrap().iter().enumerate().map(|(i, b)| {
                let mut row = json!({"index":i,"type":b["type"]});
                for key in ["id", "call_id", "name"] { if !b[key].is_null() { row[if key == "id" { "call_id" } else { key }] = b[key].clone(); } }
                if let Some(content) = b["content"].as_str() {
                    row["content_chars"] = json!(content.chars().count());
                    row["content_sha256"] = json!(format!("{:x}", Sha256::digest(content.as_bytes())));
                    if let Some(raw) = original["blocks"][i]["content"].as_str() { row["artifact_id"] = json!(format!("tool-result:{:x}", Sha256::digest(raw.as_bytes()))); }
                }
                row
            }).collect();
            let mut row=json!({"type":"turn","record_kind":record_kind,"session_id":log.id(),"file":log.path().file_name().unwrap().to_string_lossy(),"byte_offset":byte_offset,"byte_length":byte_length,"role":value["role"],"blocks":blocks});
            if record_kind=="tool_interrupted" { row["interruption"]=serde_json::from_str(value["blocks"][0]["text"].as_str().ok_or_else(||io::Error::other("invalid interruption fact"))?)?; }
            self.index(row)
        })())
    }

    pub(crate) fn status(
        &self,
        request_id: u64,
        status: &str,
        error: Option<&str>,
    ) -> io::Result<()> {
        self.status_with_context(request_id, status, error, None)
    }

    pub(crate) fn status_with_context(
        &self,
        request_id: u64,
        status: &str,
        error: Option<&str>,
        context: Option<&modu_provider::RequestFailureContext>,
    ) -> io::Result<()> {
        self.tracked((|| {
            for file in self
                .shared
                .files
                .lock()
                .map_err(|_| io::Error::other("audit files poisoned"))?
                .iter()
            {
                if status == "complete" {
                    file.verify_archive()?;
                } else {
                    file.archive_bytes()?;
                }
            }
            if status == "complete" {
                self.shared
                    .index
                    .lock()
                    .map_err(|_| io::Error::other("audit index poisoned"))?
                    .verify()?;
                if !self.shared.active_tools.lock().unwrap().is_empty() {
                    return Err(io::Error::other("unfinished audited tools"));
                }
            }
            Ok(())
        })())?;
        if status == "complete" && self.failure().is_some() {
            return Err(io::Error::other("job audit incomplete"));
        }
        self.index(json!({"type":"status","request_id":request_id,"status":status,"error":error,"context":context}))
    }
}

#[cfg(test)]
#[path = "job_audit_tests.rs"]
mod tests;
