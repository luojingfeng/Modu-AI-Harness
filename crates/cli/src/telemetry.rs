//! Opt-in local performance spans. Never records prompts, raw tool arguments or error text.
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, hash_map::RandomState},
    fs::{File, OpenOptions},
    hash::BuildHasher,
    io::{self, Write},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct Sink {
    file: Mutex<File>,
    session_id: String,
    epoch_ms: u128,
    start: Instant,
    read_hashers: (RandomState, RandomState),
}

/// Clones share one timeline and serialized append-only writer across child agents.
#[derive(Clone)]
pub struct Trace(Arc<Sink>);

pub struct ModelMeta<'a> {
    pub model: &'a str,
    pub effort: &'a str,
    pub protocol: &'a str,
    pub endpoint: &'a str,
    pub service_tier: Option<&'a str>,
}

/// Shared with mandatory job diagnostics; tracing remains optional.
pub use modu_provider::RequestPurpose;

#[derive(Clone, Copy)]
pub enum Outcome {
    Success,
    Error,
    Canceled,
}
impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Error => "error",
            Self::Canceled => "canceled",
        }
    }
}

#[derive(Clone, Copy)]
pub enum RetryKind {
    RateLimit,
    Server,
    Transport,
    Authentication,
    Other,
}
impl RetryKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit",
            Self::Server => "server",
            Self::Transport => "transport",
            Self::Authentication => "authentication",
            Self::Other => "other",
        }
    }
}

fn label(value: &str) -> &str {
    if !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    {
        value
    } else {
        "redacted"
    }
}

impl Trace {
    /// Disabled unless explicitly requested. Failures do not break task execution.
    pub fn from_env() -> Option<Self> {
        let path = std::env::var_os("MODU_TRACE_FILE")?;
        if path.is_empty() {
            return None;
        }
        match Self::open(Path::new(&path)) {
            Ok(trace) => Some(trace),
            Err(_) => {
                eprintln!("modu: performance trace unavailable; continuing without trace");
                None
            }
        }
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        let epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        Ok(Self(Arc::new(Sink {
            file: Mutex::new(file),
            read_hashers: (RandomState::new(), RandomState::new()),
            epoch_ms,
            start: Instant::now(),
            session_id: format!(
                "{}-{}-{}",
                std::process::id(),
                epoch_ms,
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            ),
        })))
    }

    fn span(&self, kind: &str, agent_id: u64, parent_agent_id: Option<u64>) -> Span {
        Span {
            trace: self.clone(),
            start: Instant::now(),
            row: json!({"version":2, "session_id":self.0.session_id, "session_epoch_ms":self.0.epoch_ms,
                "span_id":NEXT_ID.fetch_add(1, Ordering::Relaxed), "kind":kind,
                "agent_id":agent_id, "parent_agent_id":parent_agent_id,
                "start_ms":self.0.start.elapsed().as_secs_f64()*1000.0}),
            retries: BTreeMap::new(),
            finished: false,
        }
    }

    pub fn model(&self, agent_id: u64, parent_agent_id: Option<u64>, meta: ModelMeta<'_>) -> Span {
        let mut span = self.span("model", agent_id, parent_agent_id);
        span.row["model"] = json!(label(meta.model));
        span.row["effort"] = json!(label(meta.effort));
        span.row["protocol"] = json!(label(meta.protocol));
        // Parsing is intentionally strict: never fall back to logging an unparsed URL.
        span.row["endpoint_host"] = json!(
            url::Url::parse(meta.endpoint)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
        );
        span.row["service_tier"] = json!(meta.service_tier.map(label));
        span
    }

    pub fn tool(&self, agent_id: u64, parent_agent_id: Option<u64>, name: &str) -> Span {
        let mut span = self.span("tool", agent_id, parent_agent_id);
        span.row["tool"] = json!(label(name));
        span
    }

    /// Only Read/ReadMany parameters are parsed, canonicalized, then hashed with
    /// per-session random keys. No raw path, arguments or file content is recorded.
    pub fn tool_request(
        &self,
        agent_id: u64,
        parent_agent_id: Option<u64>,
        name: &str,
        arguments: &str,
        cwd: &Path,
    ) -> Span {
        let mut span = self.tool(agent_id, parent_agent_id, name);
        if matches!(name, "Read" | "ReadMany")
            && let Ok(value) = serde_json::from_str::<Value>(arguments)
            && value.is_object()
        {
            let canonical = value.to_string();
            let input = (name, cwd.as_os_str(), canonical.as_str());
            let (first, second) = &self.0.read_hashers;
            span.row["read_request_key"] = json!(format!(
                "{:016x}{:016x}",
                first.hash_one(input),
                second.hash_one(input)
            ));
        }
        span
    }

    /// Measured time a DAG node waits for its prerequisite completion events.
    pub fn dependency_wait(&self, agent_id: u64, parent_agent_id: Option<u64>) -> Span {
        self.span("dependency_wait", agent_id, parent_agent_id)
    }

    /// Local work such as fingerprinting or worker restoration. Stage names are
    /// fixed host labels, never paths, prompts or error messages. `task` marks
    /// submission and a successful `acceptance` span marks verified completion.
    pub fn stage(&self, agent_id: u64, parent_agent_id: Option<u64>, stage: &str) -> Span {
        let mut span = self.span("stage", agent_id, parent_agent_id);
        span.row["stage"] = json!(label(stage));
        span
    }

    fn job_key(&self, id: &str) -> String {
        // Node IDs can contain user text. Keep joins within the trace possible
        // without recording the original identifier, even when it is ASCII.
        let (first, second) = &self.0.read_hashers;
        format!(
            "job:{:016x}{:016x}",
            first.hash_one(("job", id)),
            second.hash_one(("job", id))
        )
    }

    /// Parent's elapsed delegation wait; nested model/tool durations overlap this span.
    pub fn child(&self, parent_agent_id: u64, child_agent_id: u64) -> Span {
        let mut span = self.span("child", parent_agent_id, None);
        span.row["child_agent_id"] = json!(child_agent_id);
        span
    }
}

/// Dropping an unfinished span emits `canceled`, including async future cancellation.
pub struct Span {
    trace: Trace,
    start: Instant,
    row: Value,
    retries: BTreeMap<&'static str, u64>,
    finished: bool,
}
impl Span {
    pub fn prefetch(&mut self) {
        self.row["tool_origin"] = json!("prefetch");
    }

    /// Associates work with a logical job, independently of a reused worker ID.
    /// Identifiers are session-scoped hashes; revision numbers remain readable.
    pub fn job(&mut self, job_id: &str, revision: u64) {
        self.row["job_id"] = json!(self.trace.job_key(job_id));
        self.row["job_revision"] = json!(revision);
    }

    pub fn dependencies(&mut self, ids: &[String]) {
        self.row["dependency_ids"] = json!(
            ids.iter()
                .map(|id| self.trace.job_key(id))
                .collect::<Vec<_>>()
        );
    }

    pub fn request_purpose(&mut self, purpose: RequestPurpose) {
        self.row["request_purpose"] = json!(purpose.as_str());
    }

    /// Classifies the returned tool batch without recording its arguments or
    /// claiming that an answer-only response is a redundant management turn.
    pub fn tools<I, S>(&mut self, names: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let names: Vec<String> = names
            .into_iter()
            .map(|name| label(name.as_ref()).to_owned())
            .collect();
        self.row["response_class"] = json!(if names.is_empty() {
            "answer"
        } else if names.iter().all(|name| name == "UpdatePlan") {
            "management_only"
        } else {
            "work"
        });
        self.row["tools"] = json!(names);
    }

    /// Incremental measurements; repeated native recovery events add only new waits.
    pub fn admission_metrics(&mut self, queue_wait_ms: u64, pacing_wait_ms: u64) {
        for (key, value) in [
            ("admission_queue_wait_ms", queue_wait_ms),
            ("admission_pacing_wait_ms", pacing_wait_ms),
        ] {
            self.row[key] = json!(self.row[key].as_u64().unwrap_or(0).saturating_add(value));
        }
    }

    pub fn provider_metrics(
        &mut self,
        transport: &str,
        request_bytes: usize,
        request_chars: usize,
        retries: u32,
        headers_ms: u64,
    ) {
        self.row["transport"] = json!(label(transport));
        self.row["request_bytes"] = json!(request_bytes);
        self.row["request_chars"] = json!(request_chars);
        self.row["provider_retries"] = json!(retries);
        self.row["headers_ms"] = json!(headers_ms);
    }

    /// Failure reports are cumulative and replace any metrics already emitted
    /// by the stream; they are never added to those incremental event totals.
    pub fn failure_metrics(&mut self, metrics: &modu_provider::FailureMetrics) {
        self.row["transport"] = json!(label(metrics.transport));
        self.row["failure_stage"] = json!(metrics.stage.as_str());
        self.row["admission_queue_wait_ms"] = json!(metrics.queue_wait_ms);
        self.row["admission_pacing_wait_ms"] = json!(metrics.pacing_wait_ms);
        self.row["request_bytes"] = json!(metrics.request_bytes);
        self.row["request_chars"] = json!(metrics.request_chars);
        self.row["provider_attempts"] = json!(metrics.attempts);
        self.row["provider_handshake_attempts"] = json!(metrics.handshake_attempts);
        self.row["provider_retries"] = json!(metrics.retries);
        self.row["provider_submitted"] = json!(metrics.submitted);
        self.row["provider_elapsed_ms"] = json!(metrics.elapsed_ms);
    }

    pub fn first_event(&mut self) {
        if self.row.get("first_event_ms").is_none() {
            self.row["first_event_ms"] = json!(self.start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    pub fn first_text(&mut self) {
        if self.row.get("first_text_ms").is_none() {
            self.row["first_text_ms"] = json!(self.start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    /// Use actual provider usage, not token estimates. Missing usage stays absent.
    pub fn usage(&mut self, input: u64, output: u64, cached: u64) {
        self.row["input_tokens"] = json!(input);
        self.row["output_tokens"] = json!(output);
        self.row["cached_input_tokens"] = json!(cached);
    }
    pub fn retry(&mut self, kind: RetryKind) {
        *self.retries.entry(kind.as_str()).or_default() += 1;
    }
    pub fn finish(mut self, outcome: Outcome) {
        self.emit(outcome);
    }
    fn emit(&mut self, outcome: Outcome) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.row["duration_ms"] = json!(self.start.elapsed().as_secs_f64() * 1000.0);
        self.row["outcome"] = json!(outcome.as_str());
        self.row["retries"] = json!(self.retries);
        if let Ok(mut bytes) = serde_json::to_vec(&self.row) {
            bytes.push(b'\n');
            if let Ok(mut file) = self.trace.0.file.lock() {
                let _ = file.write_all(&bytes);
            }
        }
    }
}
impl Drop for Span {
    fn drop(&mut self) {
        self.emit(Outcome::Canceled);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn failure_metrics_replace_partial_events_without_fabricating_headers_or_lengths() {
        let path = std::env::temp_dir().join(format!(
            "modu-failure-trace-{}-{}.jsonl",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let trace = Trace::open(&path).unwrap();
        let mut span = trace.stage(1, None, "model");
        span.admission_metrics(40, 20);
        span.provider_metrics("websocket", 100, 90, 0, 10);
        let metrics = modu_provider::FailureMetrics {
            transport: "websocket",
            stage: modu_provider::RequestStage::Stream,
            queue_wait_ms: 40,
            pacing_wait_ms: 25,
            request_bytes: Some(200),
            request_chars: Some(180),
            attempts: 3,
            handshake_attempts: 1,
            retries: 1,
            elapsed_ms: 240,
            submitted: true,
        };
        span.failure_metrics(&metrics);
        span.failure_metrics(&metrics);
        span.finish(Outcome::Error);
        let mut unknown = trace.stage(2, None, "model");
        unknown.failure_metrics(&modu_provider::FailureMetrics {
            transport: "https://credential@private/path",
            stage: modu_provider::RequestStage::Handshake,
            attempts: 1,
            handshake_attempts: 1,
            ..Default::default()
        });
        unknown.finish(Outcome::Error);
        let raw = std::fs::read_to_string(&path).unwrap();
        let rows: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[0]["admission_queue_wait_ms"], 40);
        assert_eq!(rows[0]["admission_pacing_wait_ms"], 25);
        assert_eq!(rows[0]["request_bytes"], 200);
        assert_eq!(rows[0]["provider_attempts"], 3);
        assert_eq!(rows[0]["provider_handshake_attempts"], 1);
        assert_eq!(rows[0]["provider_retries"], 1);
        assert_eq!(rows[0]["provider_submitted"], true);
        assert_eq!(rows[0]["provider_elapsed_ms"], 240);
        assert_eq!(rows[0]["failure_stage"], "stream");
        assert_eq!(rows[0]["headers_ms"], 10);
        assert!(rows[1]["request_bytes"].is_null());
        assert!(rows[1]["request_chars"].is_null());
        assert!(rows[1].get("headers_ms").is_none());
        assert_eq!(rows[1]["failure_stage"], "handshake");
        assert_eq!(rows[1]["transport"], "redacted");
        assert!(!raw.contains("credential") && !raw.contains("private"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn job_purpose_and_stage_annotations_preserve_cancellation_and_privacy() {
        let path = std::env::temp_dir().join(format!(
            "modu-job-trace-{}-{}.jsonl",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let trace = Trace::open(&path).unwrap();
        let mut task = trace.stage(7, Some(1), "worker_restore");
        task.job("/private/任务正文", 2);
        task.dependencies(&["build".into(), "/private/任务正文".into()]);
        task.finish(Outcome::Success);
        let mut model = trace.model(
            7,
            Some(1),
            ModelMeta {
                model: "gpt-6",
                effort: "medium",
                protocol: "responses",
                endpoint: "https://example.com/v1",
                service_tier: None,
            },
        );
        model.job("/private/任务正文", 2);
        model.request_purpose(RequestPurpose::Execute);
        model.tools(["UpdatePlan"]);
        drop(model);
        let mut next = trace.stage(7, Some(1), "task");
        next.job("build", 3);
        next.finish(Outcome::Error);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("private") && !raw.contains("任务正文"));
        let rows: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[0]["version"], 2);
        assert_eq!(rows[0]["stage"], "worker_restore");
        assert_eq!(rows[0]["job_revision"], 2);
        assert_eq!(rows[0]["dependency_ids"][1], rows[0]["job_id"]);
        assert_eq!(rows[0]["job_id"], rows[1]["job_id"]);
        assert_eq!(rows[1]["request_purpose"], "execute");
        assert_eq!(rows[1]["response_class"], "management_only");
        assert_eq!(rows[1]["outcome"], "canceled");
        assert!(rows[1].get("provider_retries").is_none());
        assert!(rows[1].get("input_tokens").is_none());
        assert_ne!(rows[1]["job_id"], rows[2]["job_id"]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn management_classification_requires_only_plan_tools() {
        let path = std::env::temp_dir().join(format!(
            "modu-management-trace-{}-{}.jsonl",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let trace = Trace::open(&path).unwrap();
        for (tools, expected) in [
            (vec!["UpdatePlan"], "management_only"),
            (vec!["UpdatePlan", "ReadMany"], "work"),
            (vec!["TaskControl"], "work"),
            (vec!["/private/unknown-tool"], "work"),
            (vec![], "answer"),
        ] {
            let mut span = trace.stage(0, None, "fixture");
            span.tools(tools);
            assert_eq!(span.row["response_class"], expected);
            assert!(!span.row.to_string().contains("private"));
        }
        assert_eq!(RequestPurpose::Review.as_str(), "review");
        assert_eq!(RequestPurpose::Summary.as_str(), "summary");
        assert_eq!(RequestPurpose::Prewarm.as_str(), "prewarm");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn sanitizes_endpoint_and_records_cancellation_and_usage() {
        let path = std::env::temp_dir().join(format!(
            "modu-trace-test-{}-{}.jsonl",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let trace = Trace::open(&path).unwrap();
        {
            let mut span = trace.model(
                1,
                None,
                ModelMeta {
                    model: "gpt-6",
                    effort: "medium",
                    protocol: "responses",
                    endpoint: "https://user:secret@example.com/private?api_key=secret",
                    service_tier: None,
                },
            );
            span.admission_metrics(40, 20);
            span.admission_metrics(0, 5);
            span.first_event();
            span.first_text();
            span.usage(100, 20, 80);
            span.retry(RetryKind::RateLimit);
        }
        let child = trace.clone();
        std::thread::spawn(move || child.tool(2, Some(1), "Read").finish(Outcome::Success))
            .join()
            .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("secret"));
        assert!(!raw.contains("private"));
        let rows: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[0]["admission_queue_wait_ms"], 40);
        assert_eq!(rows[0]["admission_pacing_wait_ms"], 25);
        assert!(rows[1].get("admission_queue_wait_ms").is_none());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["endpoint_host"], "example.com");
        assert_eq!(rows[0]["outcome"], "canceled");
        assert_eq!(rows[0]["cached_input_tokens"], 80);
        assert_eq!(rows[0]["retries"]["rate_limit"], 1);
        assert!(rows[0]["first_text_ms"].is_number());
        assert_eq!(rows[1]["outcome"], "success");
        assert_eq!(rows[0]["session_id"], rows[1]["session_id"]);
        assert_ne!(rows[0]["span_id"], rows[1]["span_id"]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn bounded_labels_reject_paths_and_credentials() {
        assert_eq!(label("../../private/key"), "redacted");
        assert_eq!(label("Bearer secret"), "redacted");
        assert_eq!(label("gpt-6-astra"), "gpt-6-astra");
    }
    #[test]
    fn read_fingerprints_are_canonical_private_and_session_scoped() {
        let path = std::env::temp_dir().join(format!(
            "modu-read-trace-{}-{}.jsonl",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let one = Trace::open(&path).unwrap();
        let two = Trace::open(&path).unwrap();
        let cwd = Path::new("/private/project-secret");
        let a = one.tool_request(
            1,
            None,
            "Read",
            r#"{"path":"private-file","offset":1}"#,
            cwd,
        );
        let b = one.tool_request(
            2,
            None,
            "Read",
            r#"{ "offset":1, "path":"private-file" }"#,
            cwd,
        );
        let c = one.tool_request(1, None, "Read", r#"{"path":"other-file","offset":1}"#, cwd);
        let d = two.tool_request(
            1,
            None,
            "Read",
            r#"{"path":"private-file","offset":1}"#,
            cwd,
        );
        assert_eq!(a.row["read_request_key"], b.row["read_request_key"]);
        assert_ne!(a.row["read_request_key"], c.row["read_request_key"]);
        assert_ne!(a.row["read_request_key"], d.row["read_request_key"]);
        assert!(
            one.tool_request(1, None, "Bash", r#"{"command":"private-file"}"#, cwd)
                .row
                .get("read_request_key")
                .is_none()
        );
        assert!(
            one.tool_request(1, None, "Read", "invalid", cwd)
                .row
                .get("read_request_key")
                .is_none()
        );
        drop((a, b, c, d));
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("private-file")
                && !raw.contains("project-secret")
                && !raw.contains("other-file")
        );
        let _ = std::fs::remove_file(path);
    }
}
