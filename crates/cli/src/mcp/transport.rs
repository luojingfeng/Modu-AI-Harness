//! MCP transports: stdio, Streamable HTTP, and the legacy HTTP+SSE.
//!
//! Every transport is the same shape to the client above it — a [`Wire`]: an
//! outbound channel of JSON-RPC messages, an inbound channel of messages and
//! lifecycle events, and a way to close. The client never knows which one it
//! is talking over.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use super::oauth::Credentials;

/// Lines of a server's stderr kept for error reports.
const STDERR_LINES: usize = 40;

/// What a transport hands up to the client.
#[derive(Debug)]
pub enum Inbound {
    Message(Value),
    /// The connection is gone; the reason is shown in `/mcp`.
    Closed(String),
    /// The server answered 401: OAuth (or a token) is needed.
    AuthRequired {
        www_authenticate: Option<String>,
    },
}

pub type StderrTail = Arc<Mutex<VecDeque<String>>>;

pub struct Wire {
    pub out: mpsc::UnboundedSender<Value>,
    pub inbound: mpsc::UnboundedReceiver<Inbound>,
    pub closer: Closer,
    pub stderr: Option<StderrTail>,
}

/// Closes a transport. Dropping it closes too, so a client that is dropped
/// never leaves a server process behind.
pub struct Closer(Option<Box<dyn FnOnce() + Send>>);

impl Closer {
    pub fn new(f: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Box::new(f)))
    }
    pub fn close(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

impl Drop for Closer {
    fn drop(&mut self) {
        self.close();
    }
}

/// A JSON-RPC error response standing in for a request the transport could not
/// deliver, so the caller fails now instead of waiting for its timeout.
pub fn error_for(msg: &Value, code: i64, message: impl Into<String>) -> Option<Value> {
    let id = msg.get("id")?;
    msg.get("method")?;
    Some(serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message.into()},
    }))
}

fn push_tail(tail: &StderrTail, line: String) {
    if let Ok(mut t) = tail.lock() {
        if t.len() == STDERR_LINES {
            t.pop_front();
        }
        t.push_back(line);
    }
}

pub fn tail_text(tail: &Option<StderrTail>, lines: usize) -> String {
    let Some(tail) = tail else {
        return String::new();
    };
    let t = tail.lock().map(|t| t.clone()).unwrap_or_default();
    let skip = t.len().saturating_sub(lines);
    t.into_iter().skip(skip).collect::<Vec<_>>().join("\n")
}

// ── stdio ──

/// Start a server process and speak newline-delimited JSON over its stdio.
pub fn stdio(
    command: &str,
    args: &[String],
    env: &std::collections::BTreeMap<String, String>,
    cwd: &std::path::Path,
) -> std::io::Result<Wire> {
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args)
        .envs(env)
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Its own process group: `npx`, `uvx` and shell wrappers start children,
    // and closing has to stop the whole tree, not just the wrapper.
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<Inbound>();
    let tail: StderrTail = Arc::new(Mutex::new(VecDeque::new()));

    tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let mut line = msg.to_string();
            line.push('\n');
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
        // Closing stdin is the polite first step of an stdio shutdown.
        drop(stdin);
    });

    let err_tail = Arc::clone(&tail);
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            push_tail(&err_tail, line);
        }
    });

    let out_tail = Arc::clone(&tail);
    let reader_tx = in_tx.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(Value::Array(batch)) => {
                    for m in batch {
                        let _ = reader_tx.send(Inbound::Message(m));
                    }
                }
                Ok(m) => {
                    let _ = reader_tx.send(Inbound::Message(m));
                }
                // A server that logs to stdout breaks the protocol; keep
                // the line for the error report instead of failing.
                Err(_) => push_tail(&out_tail, format!("[stdout] {trimmed}")),
            }
        }
        let status = child.wait().await;
        let reason = match status {
            Ok(s) if s.success() => "server exited".to_string(),
            Ok(s) => format!("server exited with {s}"),
            Err(e) => format!("server process error: {e}"),
        };
        let _ = reader_tx.send(Inbound::Closed(reason));
    });

    let closer = Closer::new(move || {
        #[cfg(unix)]
        if let Some(pid) = pid {
            let pgid = pid as libc::pid_t;
            unsafe {
                libc::killpg(pgid, libc::SIGTERM);
            }
            // Escalate if the group is still there after a grace period.
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(2));
                unsafe {
                    libc::killpg(pgid, libc::SIGKILL);
                }
            });
        }
    });
    Ok(Wire {
        out: out_tx,
        inbound: in_rx,
        closer,
        stderr: Some(tail),
    })
}

// ── SSE parsing ──

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
    pub id: Option<String>,
}

/// Incremental `text/event-stream` parser. Bytes in, complete events out;
/// a UTF-8 sequence or a line split across chunks is held until it completes.
#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: String,
    data: Vec<String>,
    id: Option<String>,
}

impl SseParser {
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = String::from_utf8_lossy(&line).into_owned();
            if line.is_empty() {
                if !self.data.is_empty() || !self.event.is_empty() {
                    out.push(SseEvent {
                        event: std::mem::take(&mut self.event),
                        data: std::mem::take(&mut self.data).join("\n"),
                        id: self.id.clone(),
                    });
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                None => (line.as_str(), ""),
            };
            match field {
                "event" => self.event = value.to_string(),
                "data" => self.data.push(value.to_string()),
                "id" => self.id = Some(value.to_string()),
                _ => {}
            }
        }
        out
    }
}

/// Push the JSON-RPC messages carried by an event stream into `tx`.
async fn pump_sse(resp: reqwest::Response, tx: &mpsc::UnboundedSender<Inbound>) -> Option<String> {
    let mut parser = SseParser::default();
    let mut last_id = None;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else { break };
        for ev in parser.feed(&chunk) {
            if ev.id.is_some() {
                last_id = ev.id.clone();
            }
            if (ev.event.is_empty() || ev.event == "message") && !ev.data.trim().is_empty() {
                deliver_json(&ev.data, tx);
            }
        }
    }
    last_id
}

fn deliver_json(text: &str, tx: &mpsc::UnboundedSender<Inbound>) {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(batch)) => {
            for m in batch {
                let _ = tx.send(Inbound::Message(m));
            }
        }
        Ok(m) => {
            let _ = tx.send(Inbound::Message(m));
        }
        Err(_) => {}
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .build()
        .unwrap_or_default()
}

fn apply_headers(
    mut req: reqwest::RequestBuilder,
    headers: &std::collections::BTreeMap<String, String>,
) -> reqwest::RequestBuilder {
    for (k, v) in headers {
        req = req.header(k, v);
    }
    req
}

// ── Streamable HTTP ──

struct HttpShared {
    client: reqwest::Client,
    url: String,
    headers: std::collections::BTreeMap<String, String>,
    session: Mutex<Option<String>>,
    protocol: Mutex<Option<String>>,
    auth: Option<Arc<Credentials>>,
    tx: mpsc::UnboundedSender<Inbound>,
    closed: std::sync::atomic::AtomicBool,
    listening: std::sync::atomic::AtomicBool,
}

impl HttpShared {
    async fn request(&self, method: reqwest::Method, accept: &str) -> reqwest::RequestBuilder {
        let mut req = apply_headers(self.client.request(method, &self.url), &self.headers)
            .header("Accept", accept);
        if let Some(s) = self.session.lock().ok().and_then(|s| s.clone()) {
            req = req.header("Mcp-Session-Id", s);
        }
        if let Some(p) = self.protocol.lock().ok().and_then(|p| p.clone()) {
            req = req.header("MCP-Protocol-Version", p);
        }
        if let Some(auth) = &self.auth
            && let Some(token) = auth.bearer().await
        {
            req = req.bearer_auth(token);
        }
        req
    }

    fn fail(&self, msg: &Value, code: i64, message: String) {
        if let Some(err) = error_for(msg, code, message) {
            let _ = self.tx.send(Inbound::Message(err));
        }
    }

    async fn post(self: Arc<Self>, msg: Value) {
        let mut retried = false;
        loop {
            let req = self
                .request(reqwest::Method::POST, "application/json, text/event-stream")
                .await
                .json(&msg);
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    self.fail(&msg, -32000, format!("request failed: {e}"));
                    return;
                }
            };
            let status = resp.status();
            if status.as_u16() == 401 {
                let www = resp
                    .headers()
                    .get("www-authenticate")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                if !retried
                    && let Some(auth) = &self.auth
                    && auth.refresh().await
                {
                    retried = true;
                    continue;
                }
                let _ = self.tx.send(Inbound::AuthRequired {
                    www_authenticate: www,
                });
                self.fail(
                    &msg,
                    -32001,
                    "authentication required — open /mcp to log in".into(),
                );
                return;
            }
            if let Some(sid) = resp
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                && let Ok(mut s) = self.session.lock()
            {
                *s = Some(sid.to_string());
            }
            if status.as_u16() == 404 && self.session.lock().is_ok_and(|s| s.is_some()) {
                let _ = self
                    .tx
                    .send(Inbound::Closed("server session expired".into()));
                self.fail(&msg, -32000, "server session expired".into());
                return;
            }
            if status.as_u16() == 202 || status.as_u16() == 204 {
                self.after_post(&msg);
                return;
            }
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                let body: String = body.chars().take(300).collect();
                self.fail(&msg, -32000, format!("HTTP {status}: {body}"));
                return;
            }
            let ct = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ct.starts_with("text/event-stream") {
                pump_sse(resp, &self.tx).await;
            } else {
                match resp.text().await {
                    Ok(text) if !text.trim().is_empty() => deliver_json(&text, &self.tx),
                    _ => {}
                }
            }
            self.after_post(&msg);
            return;
        }
    }

    /// Record the negotiated version after `initialize`, and open the
    /// server-to-client stream once the client said it is initialized.
    fn after_post(self: &Arc<Self>, msg: &Value) {
        if msg.get("method").and_then(Value::as_str) == Some("notifications/initialized")
            && !self
                .listening
                .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let shared = Arc::clone(self);
            tokio::spawn(async move { shared.listen().await });
        }
    }

    /// The optional GET stream for server-initiated messages (sampling,
    /// elicitation, list-changed). A 405 means the server does not offer one.
    async fn listen(self: Arc<Self>) {
        let mut last_id: Option<String> = None;
        let mut failures = 0u32;
        while !self.closed.load(std::sync::atomic::Ordering::SeqCst) && failures < 5 {
            let mut req = self
                .request(reqwest::Method::GET, "text/event-stream")
                .await;
            if let Some(id) = &last_id {
                req = req.header("Last-Event-ID", id);
            }
            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    failures = 0;
                    if let Some(id) = pump_sse(resp, &self.tx).await {
                        last_id = Some(id);
                    }
                }
                Ok(resp) if matches!(resp.status().as_u16(), 405 | 404 | 400) => return,
                _ => failures += 1,
            }
            tokio::time::sleep(Duration::from_secs(1 + u64::from(failures) * 2)).await;
        }
    }
}

/// Streamable HTTP: each message is a POST; responses come back as JSON or as
/// an event stream; a GET stream carries server-initiated messages.
pub fn streamable_http(
    url: &str,
    headers: &std::collections::BTreeMap<String, String>,
    auth: Option<Arc<Credentials>>,
) -> (Wire, ProtocolSlot) {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<Inbound>();
    let shared = Arc::new(HttpShared {
        client: http_client(),
        url: url.to_string(),
        headers: headers.clone(),
        session: Mutex::new(None),
        protocol: Mutex::new(None),
        auth,
        tx: in_tx,
        closed: std::sync::atomic::AtomicBool::new(false),
        listening: std::sync::atomic::AtomicBool::new(false),
    });
    let writer = Arc::clone(&shared);
    tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            // Each POST on its own task: a tool call answered over a long event
            // stream must not hold up the next request.
            tokio::spawn(Arc::clone(&writer).post(msg));
        }
    });
    let slot = ProtocolSlot(Arc::clone(&shared));
    let closing = Arc::clone(&shared);
    let closer = Closer::new(move || {
        closing
            .closed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let session = closing.session.lock().ok().and_then(|s| s.clone());
        if let Some(session) = session
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            // Tell the server the session is over (spec: DELETE with the id).
            let shared = Arc::clone(&closing);
            handle.spawn(async move {
                let req = apply_headers(shared.client.delete(&shared.url), &shared.headers)
                    .header("Mcp-Session-Id", session);
                let _ = tokio::time::timeout(Duration::from_secs(3), req.send()).await;
            });
        }
    });
    (
        Wire {
            out: out_tx,
            inbound: in_rx,
            closer,
            stderr: None,
        },
        slot,
    )
}

/// Where the client records the negotiated protocol version for the HTTP
/// transport's `MCP-Protocol-Version` header.
pub struct ProtocolSlot(Arc<HttpShared>);

impl ProtocolSlot {
    pub fn set(&self, version: &str) {
        if let Ok(mut p) = self.0.protocol.lock() {
            *p = Some(version.to_string());
        }
    }
}

// ── legacy HTTP+SSE ──

/// The 2024-11-05 transport: a GET event stream whose first `endpoint` event
/// names the URL to POST messages to.
pub fn legacy_sse(
    url: &str,
    headers: &std::collections::BTreeMap<String, String>,
    auth: Option<Arc<Credentials>>,
) -> Wire {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<Inbound>();
    let (endpoint_tx, mut endpoint_rx) = tokio::sync::watch::channel::<Option<String>>(None);
    let client = http_client();
    let base = url.to_string();
    let headers = headers.clone();

    let reader_tx = in_tx.clone();
    let (rc, rh, ra) = (client.clone(), headers.clone(), auth.clone());
    let reader = tokio::spawn(async move {
        let mut req = apply_headers(rc.get(&base), &rh).header("Accept", "text/event-stream");
        if let Some(a) = &ra
            && let Some(t) = a.bearer().await
        {
            req = req.bearer_auth(t);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                let _ = reader_tx.send(Inbound::Closed(format!("connect failed: {e}")));
                return;
            }
        };
        if resp.status().as_u16() == 401 {
            let www = resp
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let _ = reader_tx.send(Inbound::AuthRequired {
                www_authenticate: www,
            });
            let _ = reader_tx.send(Inbound::Closed("authentication required".into()));
            return;
        }
        if !resp.status().is_success() {
            let _ = reader_tx.send(Inbound::Closed(format!("HTTP {}", resp.status())));
            return;
        }
        let mut parser = SseParser::default();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else { break };
            for ev in parser.feed(&chunk) {
                if ev.event == "endpoint" {
                    let resolved = url::Url::parse(&base)
                        .and_then(|b| b.join(ev.data.trim()))
                        .map(|u| u.to_string())
                        .unwrap_or_else(|_| ev.data.trim().to_string());
                    let _ = endpoint_tx.send(Some(resolved));
                } else if !ev.data.trim().is_empty() {
                    deliver_json(&ev.data, &reader_tx);
                }
            }
        }
        let _ = reader_tx.send(Inbound::Closed("event stream ended".into()));
    });

    let writer_tx = in_tx;
    tokio::spawn(async move {
        let endpoint = loop {
            if let Some(e) = endpoint_rx.borrow().clone() {
                break e;
            }
            if endpoint_rx.changed().await.is_err() {
                return;
            }
        };
        while let Some(msg) = out_rx.recv().await {
            let mut req = apply_headers(client.post(&endpoint), &headers).json(&msg);
            if let Some(a) = &auth
                && let Some(t) = a.bearer().await
            {
                req = req.bearer_auth(t);
            }
            match req.send().await {
                Ok(r) if r.status().is_success() => {}
                Ok(r) => {
                    if let Some(err) = error_for(&msg, -32000, format!("HTTP {}", r.status())) {
                        let _ = writer_tx.send(Inbound::Message(err));
                    }
                }
                Err(e) => {
                    if let Some(err) = error_for(&msg, -32000, format!("request failed: {e}")) {
                        let _ = writer_tx.send(Inbound::Message(err));
                    }
                }
            }
        }
    });
    Wire {
        out: out_tx,
        inbound: in_rx,
        closer: Closer::new(move || reader.abort()),
        stderr: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_split_chunks_multiline_data_and_comments() {
        let mut p = SseParser::default();
        assert!(p.feed(b": keepalive\n\nevent: mess").is_empty());
        assert!(p.feed(b"age\nid: 7\ndata: {\"a\":").is_empty());
        let evs = p.feed(b"1}\ndata: x\r\n\r\n");
        assert_eq!(
            evs,
            vec![SseEvent {
                event: "message".into(),
                data: "{\"a\":1}\nx".into(),
                id: Some("7".into()),
            }]
        );
        // A multi-byte character split across chunks survives.
        let bytes = "data: 中文\n\n".as_bytes();
        let (a, b) = bytes.split_at(8);
        assert!(p.feed(a).is_empty());
        assert_eq!(p.feed(b)[0].data, "中文");
    }

    #[test]
    fn undeliverable_requests_turn_into_error_responses_but_notifications_do_not() {
        let req = serde_json::json!({"jsonrpc":"2.0","id":4,"method":"tools/call"});
        let err = error_for(&req, -32000, "down").unwrap();
        assert_eq!(err["id"], 4);
        assert_eq!(err["error"]["message"], "down");
        let note = serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        assert!(error_for(&note, -32000, "down").is_none());
    }
}
