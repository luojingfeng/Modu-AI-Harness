//! JSON-RPC 2.0 over a [`Wire`], and the MCP lifecycle on top of it.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::transport::{Closer, Inbound, ProtocolSlot, StderrTail, Wire};

/// Newest first: what we ask for, then what we accept from older servers.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Answers the requests a server sends to us (roots, sampling, elicitation).
pub trait ServerRequests: Send + Sync {
    fn handle(&self, method: String, params: Value) -> BoxFuture<Result<Value, RpcError>>;
}

/// What happened on a connection, for the manager.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    ToolsChanged,
    PromptsChanged,
    ResourcesChanged,
    Log { level: String, text: String },
    Closed(String),
    AuthRequired(Option<String>),
}

/// The server as `initialize` described it.
#[derive(Debug, Clone, Default)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    pub protocol_version: String,
    pub capabilities: Value,
    pub instructions: Option<String>,
}

impl ServerInfo {
    pub fn has(&self, capability: &str) -> bool {
        self.capabilities
            .get(capability)
            .is_some_and(|c| !c.is_null())
    }
}

type Pending = Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, RpcError>>>>>;

pub struct Client {
    out: mpsc::UnboundedSender<Value>,
    pending: Pending,
    next_id: AtomicI64,
    closer: Mutex<Closer>,
    pub info: ServerInfo,
    pub stderr: Option<StderrTail>,
}

/// Removes an abandoned request and tells the server to stop working on it.
struct InFlight<'a> {
    client: &'a Client,
    id: i64,
    done: bool,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if !self.done {
            if let Ok(mut p) = self.client.pending.lock() {
                p.remove(&self.id);
            }
            self.client.notify(
                "notifications/cancelled",
                json!({"requestId": self.id, "reason": "cancelled by the client"}),
            );
        }
    }
}

impl Client {
    /// Start reading the wire, run `initialize`, and return a ready client.
    pub async fn connect(
        wire: Wire,
        protocol: Option<ProtocolSlot>,
        handler: Arc<dyn ServerRequests>,
        events: mpsc::UnboundedSender<ClientEvent>,
        timeout: Duration,
    ) -> Result<Client, RpcError> {
        let Wire {
            out,
            inbound,
            closer,
            stderr,
        } = wire;
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        tokio::spawn(read_loop(
            inbound,
            Arc::clone(&pending),
            out.clone(),
            handler,
            events,
        ));
        let mut client = Client {
            out,
            pending,
            next_id: AtomicI64::new(1),
            closer: Mutex::new(closer),
            info: ServerInfo::default(),
            stderr,
        };
        let result = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSIONS[0],
                    "capabilities": {
                        "roots": {"listChanged": false},
                        "sampling": {},
                        "elicitation": {},
                    },
                    "clientInfo": {
                        "name": "modu",
                        "title": "Modu AI Harness",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
                timeout,
            )
            .await?;
        let version = result["protocolVersion"].as_str().unwrap_or("").to_string();
        if !PROTOCOL_VERSIONS.contains(&version.as_str()) && !version.starts_with("20") {
            return Err(RpcError::new(
                -32602,
                format!("unsupported protocol version `{version}`"),
            ));
        }
        if let Some(slot) = protocol {
            slot.set(&version);
        }
        client.info = ServerInfo {
            name: result["serverInfo"]["name"]
                .as_str()
                .unwrap_or("")
                .to_string(),
            version: result["serverInfo"]["version"]
                .as_str()
                .unwrap_or("")
                .to_string(),
            protocol_version: version,
            capabilities: result["capabilities"].clone(),
            instructions: result["instructions"].as_str().map(str::to_string),
        };
        client.notify("notifications/initialized", json!({}));
        Ok(client)
    }

    pub fn notify(&self, method: &str, params: Value) {
        let _ = self
            .out
            .send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        if let Ok(mut p) = self.pending.lock() {
            p.insert(id, tx);
        }
        let mut guard = InFlight {
            client: self,
            id,
            done: false,
        };
        if self
            .out
            .send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .is_err()
        {
            guard.done = true;
            return Err(RpcError::new(-32000, "connection closed"));
        }
        let answer = tokio::time::timeout(timeout, rx).await;
        match answer {
            Ok(Ok(result)) => {
                guard.done = true;
                result
            }
            Ok(Err(_)) => {
                guard.done = true;
                Err(RpcError::new(-32000, "connection closed"))
            }
            // Timed out: the guard cancels it on the server.
            Err(_) => Err(RpcError::new(
                -32001,
                format!("`{method}` timed out after {}s", timeout.as_secs()),
            )),
        }
    }

    /// Every page of a paginated list (`tools/list` → `tools`, …).
    pub async fn list_all(
        &self,
        method: &str,
        key: &str,
        timeout: Duration,
    ) -> Result<Vec<Value>, RpcError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..100 {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let page = self.request(method, params, timeout).await?;
            if let Some(items) = page[key].as_array() {
                out.extend(items.iter().cloned());
            }
            match page["nextCursor"].as_str() {
                Some(c) if !c.is_empty() => cursor = Some(c.to_string()),
                _ => break,
            }
        }
        Ok(out)
    }

    pub fn close(&self) {
        if let Ok(mut c) = self.closer.lock() {
            c.close();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

async fn read_loop(
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    pending: Pending,
    out: mpsc::UnboundedSender<Value>,
    handler: Arc<dyn ServerRequests>,
    events: mpsc::UnboundedSender<ClientEvent>,
) {
    let mut reason = "connection closed".to_string();
    while let Some(item) = inbound.recv().await {
        match item {
            Inbound::Message(msg) => dispatch(msg, &pending, &out, &handler, &events),
            Inbound::AuthRequired { www_authenticate } => {
                let _ = events.send(ClientEvent::AuthRequired(www_authenticate));
            }
            Inbound::Closed(why) => {
                reason = why;
                break;
            }
        }
    }
    let waiting: Vec<_> = pending
        .lock()
        .map(|mut p| p.drain().collect())
        .unwrap_or_default();
    for (_, tx) in waiting {
        let _ = tx.send(Err(RpcError::new(-32000, reason.clone())));
    }
    let _ = events.send(ClientEvent::Closed(reason));
}

fn dispatch(
    msg: Value,
    pending: &Pending,
    out: &mpsc::UnboundedSender<Value>,
    handler: &Arc<dyn ServerRequests>,
    events: &mpsc::UnboundedSender<ClientEvent>,
) {
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string);
    match (method, msg.get("id").cloned()) {
        // A request from the server: answer it on its own task, so a slow
        // elicitation does not stall the responses to our own requests.
        (Some(method), Some(id)) => {
            let handler = Arc::clone(handler);
            let out = out.clone();
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            tokio::spawn(async move {
                let answer = if method == "ping" {
                    Ok(json!({}))
                } else {
                    handler.handle(method, params).await
                };
                let reply = match answer {
                    Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                    Err(e) => {
                        let mut error = json!({"code": e.code, "message": e.message});
                        if let Some(data) = e.data {
                            error["data"] = data;
                        }
                        json!({"jsonrpc": "2.0", "id": id, "error": error})
                    }
                };
                let _ = out.send(reply);
            });
        }
        (Some(method), None) => {
            let event = match method.as_str() {
                "notifications/tools/list_changed" => Some(ClientEvent::ToolsChanged),
                "notifications/prompts/list_changed" => Some(ClientEvent::PromptsChanged),
                "notifications/resources/list_changed" => Some(ClientEvent::ResourcesChanged),
                "notifications/message" => {
                    let p = &msg["params"];
                    let data = &p["data"];
                    let text = data
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| data.to_string());
                    Some(ClientEvent::Log {
                        level: p["level"].as_str().unwrap_or("info").to_string(),
                        text,
                    })
                }
                // Progress, resource updates and cancellations of server
                // requests need no answer.
                _ => None,
            };
            if let Some(e) = event {
                let _ = events.send(e);
            }
        }
        (None, Some(id)) => {
            let Some(id) = id.as_i64() else { return };
            let tx = pending.lock().ok().and_then(|mut p| p.remove(&id));
            if let Some(tx) = tx {
                let result = if let Some(err) = msg.get("error") {
                    Err(RpcError {
                        code: err["code"].as_i64().unwrap_or(-32000),
                        message: err["message"].as_str().unwrap_or("error").to_string(),
                        data: err.get("data").cloned(),
                    })
                } else {
                    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                };
                let _ = tx.send(result);
            }
        }
        (None, None) => {}
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An in-memory MCP server for tests: answers `initialize`, lists and
    /// calls, and can send requests back to the client.
    pub(crate) fn fake_server(
        respond: impl Fn(&str, &Value) -> Option<Result<Value, (i64, String)>> + Send + 'static,
    ) -> (Wire, mpsc::UnboundedSender<Value>) {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
        let (in_tx, in_rx) = mpsc::unbounded_channel::<Inbound>();
        let push = in_tx.clone();
        let (inject_tx, mut inject_rx) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    msg = out_rx.recv() => {
                        let Some(msg) = msg else { break };
                        let Some(method) = msg["method"].as_str() else {
                            // A response to a server request: echo it back as a
                            // notification so tests can observe it.
                            let _ = push.send(Inbound::Message(json!({
                                "jsonrpc": "2.0", "method": "test/answer", "params": msg
                            })));
                            continue;
                        };
                        let Some(id) = msg.get("id").cloned() else { continue };
                        let reply = match method {
                            "initialize" => Ok(json!({
                                "protocolVersion": "2025-06-18",
                                "capabilities": {"tools": {"listChanged": true}, "prompts": {}, "resources": {}},
                                "serverInfo": {"name": "fake", "version": "1"},
                                "instructions": "use the fake tools",
                            })),
                            _ => respond(method, &msg["params"]).unwrap_or(Err((-32601, "method not found".into()))),
                        };
                        let body = match reply {
                            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                            Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
                        };
                        let _ = push.send(Inbound::Message(body));
                    }
                    inject = inject_rx.recv() => {
                        let Some(m) = inject else { break };
                        let _ = push.send(Inbound::Message(m));
                    }
                }
            }
            let _ = push.send(Inbound::Closed("fake server stopped".into()));
        });
        drop(in_tx);
        (
            Wire {
                out: out_tx,
                inbound: in_rx,
                closer: Closer::new(|| {}),
                stderr: None,
            },
            inject_tx,
        )
    }

    struct Echo;
    impl ServerRequests for Echo {
        fn handle(&self, method: String, params: Value) -> BoxFuture<Result<Value, RpcError>> {
            Box::pin(async move {
                if method == "roots/list" {
                    Ok(json!({"roots": [{"uri": "file:///w", "name": "w"}]}))
                } else {
                    Err(RpcError::new(-32601, format!("no {method}: {params}")))
                }
            })
        }
    }

    #[tokio::test]
    async fn initialize_pagination_errors_and_server_requests() {
        let (wire, inject) = fake_server(|method, params| match method {
            "tools/list" => Some(Ok(match params["cursor"].as_str() {
                None => json!({"tools": [{"name": "a"}], "nextCursor": "2"}),
                Some("2") => json!({"tools": [{"name": "b"}]}),
                _ => json!({"tools": []}),
            })),
            "tools/call" => Some(Err((-32602, "bad args".into()))),
            _ => None,
        });
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let client = Client::connect(wire, None, Arc::new(Echo), ev_tx, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(client.info.name, "fake");
        assert!(client.info.has("tools") && !client.info.has("logging"));
        assert_eq!(
            client.info.instructions.as_deref(),
            Some("use the fake tools")
        );

        let tools = client
            .list_all("tools/list", "tools", Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(tools.len(), 2, "both pages");
        let err = client
            .request("tools/call", json!({}), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!((err.code, err.message.as_str()), (-32602, "bad args"));

        // The server asks for roots; the client answers on the wire.
        inject
            .send(json!({"jsonrpc": "2.0", "id": "r1", "method": "roots/list"}))
            .unwrap();
        inject
            .send(json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}))
            .unwrap();
        let mut saw_changed = false;
        loop {
            match tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
                .await
                .unwrap()
                .unwrap()
            {
                ClientEvent::ToolsChanged => saw_changed = true,
                ClientEvent::Closed(_) => panic!("closed"),
                _ => {}
            }
            if saw_changed {
                break;
            }
        }
    }
}
