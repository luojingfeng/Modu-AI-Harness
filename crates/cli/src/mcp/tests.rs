//! End-to-end: a real stdio server process (this test binary, re-executed as
//! a fake MCP server) driven through the manager.

use super::*;
use std::io::{BufRead, Write};

const FAKE_ENV: &str = "MODU_FAKE_MCP_SERVER";

/// Runs only when re-executed with `MODU_FAKE_MCP_SERVER=1`; a no-op in the
/// normal test run.
#[test]
fn fake_stdio_server() {
    if std::env::var_os(FAKE_ENV).is_none() {
        return;
    }
    run_fake_server();
    std::process::exit(0);
}

fn send(out: &mut impl Write, v: Value) {
    writeln!(out, "{v}").unwrap();
    out.flush().unwrap();
}

/// Send a request to the client and wait for its answer.
fn ask_client(
    lines: &mut impl Iterator<Item = std::io::Result<String>>,
    out: &mut impl Write,
    id: &str,
    method: &str,
    params: Value,
) -> Value {
    send(
        out,
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    );
    for line in lines.by_ref() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if msg["id"] == id && msg.get("method").is_none() {
            return msg
                .get("result")
                .cloned()
                .unwrap_or_else(|| msg["error"].clone());
        }
    }
    Value::Null
}

fn run_fake_server() {
    eprintln!("fake server started");
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    let mut out = std::io::stdout();
    // libtest has printed `test … ... ` without a newline; end that line so
    // the first response is a line of its own.
    writeln!(out).unwrap();
    let mut extra = false;
    while let Some(Ok(line)) = lines.next() {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(method) = msg["method"].as_str().map(str::to_string) else {
            continue;
        };
        let Some(id) = msg.get("id").cloned() else {
            continue;
        };
        let p = &msg["params"];
        let text = |t: String| json!({"content": [{"type": "text", "text": t}]});
        let result = match method.as_str() {
            "initialize" => json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {"listChanged": true}, "prompts": {}, "resources": {}, "logging": {}},
                "serverInfo": {"name": "fake-mcp", "version": "9.9"},
                "instructions": "Prefer fake tools for fake work.",
            }),
            "tools/list" => {
                let mut tools = vec![
                    json!({"name": "echo", "description": "Echo text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}),
                    json!({"name": "fail", "description": "Always fails"}),
                    json!({"name": "image", "description": "Returns an image"}),
                    json!({"name": "ask_user", "description": "Elicits"}),
                    json!({"name": "sample", "description": "Samples"}),
                    json!({"name": "roots", "description": "Lists roots"}),
                    json!({"name": "add_tool", "description": "Adds a tool"}),
                ];
                if extra {
                    tools.push(json!({"name": "extra", "description": "Appeared later"}));
                }
                json!({"tools": tools})
            }
            "tools/call" => match p["name"].as_str().unwrap_or("") {
                "echo" => text(format!(
                    "echo: {}",
                    p["arguments"]["text"].as_str().unwrap_or("")
                )),
                "fail" => json!({"content": [{"type": "text", "text": "boom"}], "isError": true}),
                "image" => {
                    json!({"content": [{"type": "image", "data": "aGk=", "mimeType": "image/png"}]})
                }
                "ask_user" => {
                    let answer = ask_client(
                        &mut lines,
                        &mut out,
                        "e1",
                        "elicitation/create",
                        json!({
                            "message": "Who are you?",
                            "requestedSchema": {"type": "object", "properties": {
                                "name": {"type": "string", "title": "Name"},
                                "ok": {"type": "boolean", "title": "Agree"},
                                "age": {"type": "integer"},
                            }, "required": ["name"]},
                        }),
                    );
                    text(answer.to_string())
                }
                "sample" => {
                    let answer = ask_client(
                        &mut lines,
                        &mut out,
                        "s1",
                        "sampling/createMessage",
                        json!({
                            "messages": [{"role": "user", "content": {"type": "text", "text": "Say hi"}}],
                            "systemPrompt": "be brief",
                            "maxTokens": 50,
                        }),
                    );
                    text(answer.to_string())
                }
                "roots" => text(
                    ask_client(&mut lines, &mut out, "r1", "roots/list", json!({})).to_string(),
                ),
                "add_tool" => {
                    extra = true;
                    send(
                        &mut out,
                        json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}),
                    );
                    text("added".into())
                }
                other => text(format!("unknown {other}")),
            },
            "prompts/list" => {
                json!({"prompts": [{"name": "review", "description": "Review a file", "arguments": [
                    {"name": "file", "required": true}, {"name": "focus"}
                ]}]})
            }
            "prompts/get" => {
                json!({"messages": [{"role": "user", "content": {"type": "text", "text": format!(
                    "Review {} focusing on {}",
                    p["arguments"]["file"].as_str().unwrap_or("?"),
                    p["arguments"]["focus"].as_str().unwrap_or("everything")
                )}}]})
            }
            "resources/list" => json!({"resources": [{"uri": "mem://a", "name": "a"}]}),
            "resources/templates/list" => json!({"resourceTemplates": []}),
            "resources/read" => json!({"contents": [{"uri": p["uri"], "text": "hello resource"}]}),
            _ => {
                send(
                    &mut out,
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "nope"}}),
                );
                continue;
            }
        };
        send(
            &mut out,
            json!({"jsonrpc": "2.0", "id": id, "result": result}),
        );
    }
}

struct Answers;
impl Questioner for Answers {
    fn request(&self, request: QuestionRequest) {
        // Text answers by position; choose the first option of a choice.
        let qs = &request.prompt.questions;
        let _ = request.respond.send(modu_protocol::QuestionAnswer {
            selections: qs
                .iter()
                .map(|q| if q.text { vec![] } else { vec![0] })
                .collect(),
            cancelled: false,
            texts: qs
                .iter()
                .map(|q| match q.id.as_str() {
                    "name" => "Ada".to_string(),
                    "age" => "36".to_string(),
                    _ => String::new(),
                })
                .collect(),
        });
    }
}

struct FixedSampler;
impl Sampler for FixedSampler {
    fn create(
        &self,
        system: String,
        messages: Vec<(String, String)>,
        max_tokens: u32,
    ) -> BoxFuture<Result<(String, String), String>> {
        Box::pin(async move {
            Ok((
                format!("sampled[{system}|{}|{max_tokens}]", messages[0].1),
                "test-model".into(),
            ))
        })
    }
}

fn call(name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: "c".into(),
        name: name.into(),
        arguments: args.to_string().into(),
    }
}

async fn wait_for(m: &McpManager, what: &str, f: impl Fn(&McpManager) -> bool) {
    for _ in 0..200 {
        if f(m) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}: {:?}", m.views());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stdio_server_works_end_to_end_through_the_manager() {
    let dir = std::env::temp_dir().join(format!("modu-mcp-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let exe = std::env::current_exe().unwrap();
    let server = ServerConfig {
        name: "fake".into(),
        scope: config::Scope::User,
        transport: Transport::Stdio {
            command: exe.display().to_string(),
            args: vec![
                "--exact".into(),
                "mcp::tests::fake_stdio_server".into(),
                "--nocapture".into(),
                "--test-threads=1".into(),
            ],
            env: [(FAKE_ENV.to_string(), "1".to_string())]
                .into_iter()
                .collect(),
            cwd: None,
        },
        oauth: Default::default(),
    };
    let hooks = Hooks {
        approver: Arc::new(crate::approval::AllowAll),
        questioner: Arc::new(Answers),
        sampler: Some(Arc::new(FixedSampler)),
        permissions: modu_core::Permissions::new(&dir),
    };
    let state = dir.join("mcp-state.json");
    let m = McpManager::build(
        dir.clone(),
        hooks,
        vec![server],
        Vec::new(),
        Some(state.clone()),
        None,
    );
    let changes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&changes);
    m.set_on_change(Arc::new(move || {
        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    m.start();
    wait_for(&m, "connected", |m| {
        m.views()[0].status == McpStatus::Connected
    })
    .await;
    assert!(
        changes.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "connecting and connected were announced"
    );

    let view = &m.views()[0];
    assert_eq!(view.server.as_deref(), Some("fake-mcp 9.9"));
    assert_eq!(view.tools.len(), 7);
    assert_eq!(
        view.prompts[0].arguments,
        vec!["file".to_string(), "focus?".to_string()]
    );
    assert!(view.resources);
    assert!(m.instructions().contains("Prefer fake tools"));

    let names: Vec<String> = m.specs().iter().map(|s| s.name.to_string()).collect();
    assert!(names.contains(&"mcp__fake__echo".to_string()), "{names:?}");
    assert!(names.contains(&LIST_RESOURCES_TOOL.to_string()));

    let echo = m
        .call(&call("mcp__fake__echo", json!({"text": "hi"})))
        .await;
    assert!(!echo.is_error);
    assert_eq!(echo.content.as_ref(), "echo: hi");

    let fail = m.call(&call("mcp__fake__fail", json!({}))).await;
    assert!(fail.is_error && fail.content.contains("boom"));

    let image = m.call(&call("mcp__fake__image", json!({}))).await;
    assert_eq!(image.images.len(), 1);
    assert_eq!(image.images[0].media_type, "image/png");

    // Elicitation: the questioner's answers come back typed.
    let asked = m.call(&call("mcp__fake__ask_user", json!({}))).await;
    let answer: Value = serde_json::from_str(&asked.content).unwrap();
    assert_eq!(answer["action"], "accept");
    assert_eq!(
        answer["content"],
        json!({"name": "Ada", "ok": true, "age": 36})
    );

    // Sampling goes through approval and the session's sampler.
    let sampled = m.call(&call("mcp__fake__sample", json!({}))).await;
    let sampled: Value = serde_json::from_str(&sampled.content).unwrap();
    assert_eq!(sampled["content"]["text"], "sampled[be brief|Say hi|50]");
    assert_eq!(sampled["model"], "test-model");

    let roots = m.call(&call("mcp__fake__roots", json!({}))).await;
    assert!(roots.content.contains("file://"), "{}", roots.content);

    // list_changed refreshes the tool list.
    m.call(&call("mcp__fake__add_tool", json!({}))).await;
    wait_for(&m, "extra tool", |m| {
        m.specs()
            .iter()
            .any(|s| s.name.as_ref() == "mcp__fake__extra")
    })
    .await;

    // Prompts expand into text; a missing required argument says how to call it.
    assert_eq!(
        m.expand_prompt("/mcp__fake__review src/a.rs perf and memory")
            .await,
        Some(Ok("Review src/a.rs focusing on perf and memory".into()))
    );
    let missing = m
        .expand_prompt("/mcp__fake__review")
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        missing.contains("usage: /mcp__fake__review <file> [focus]"),
        "{missing}"
    );
    assert!(m.expand_prompt("plain text").await.is_none());

    let listed = m.call(&call(LIST_RESOURCES_TOOL, json!({}))).await;
    assert!(listed.content.contains("mem://a"));
    let read = m
        .call(&call(
            READ_RESOURCE_TOOL,
            json!({"server": "fake", "uri": "mem://a"}),
        ))
        .await;
    assert!(read.content.contains("hello resource"));

    // Off: tools disappear, the choice is saved; on: it connects again.
    m.set_enabled("fake", false).unwrap();
    assert_eq!(m.views()[0].status, McpStatus::Disabled);
    assert!(m.specs().is_empty());
    assert_eq!(
        EnableState::load(&state).enabled.get("user:fake"),
        Some(&false)
    );
    let off = m.call(&call("mcp__fake__echo", json!({"text": "x"}))).await;
    assert!(off.is_error);
    m.set_enabled("fake", true).unwrap();
    wait_for(&m, "reconnected", |m| {
        m.views()[0].status == McpStatus::Connected
    })
    .await;
    m.shutdown();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_server_that_cannot_start_reports_why() {
    let hooks = Hooks {
        approver: Arc::new(crate::approval::AllowAll),
        questioner: Arc::new(Answers),
        sampler: None,
        permissions: modu_core::Permissions::new("/tmp"),
    };
    let server = ServerConfig {
        name: "ghost".into(),
        scope: config::Scope::User,
        transport: Transport::Stdio {
            command: "/nonexistent/modu-mcp-server".into(),
            args: vec![],
            env: Default::default(),
            cwd: None,
        },
        oauth: Default::default(),
    };
    let m = McpManager::build("/tmp".into(), hooks, vec![server], Vec::new(), None, None);
    m.start();
    wait_for(&m, "failure", |m| m.views()[0].status == McpStatus::Failed).await;
    assert!(
        m.views()[0]
            .error
            .as_deref()
            .unwrap()
            .contains("could not start")
    );
}

#[test]
fn tool_names_are_provider_safe_and_bounded() {
    assert_eq!(
        tool_name("gh", "create.issue/v2"),
        "mcp__gh__create_issue_v2"
    );
    assert!(tool_name("server", &"x".repeat(200)).len() <= 64);
    let tools = parse_tools("s", &[json!({"name": "a.b"}), json!({"name": "a_b"})]);
    assert_ne!(tools[0].full, tools[1].full, "collisions get a suffix");
}

#[test]
fn tool_results_keep_text_images_resources_and_structured_content() {
    let c = call("mcp__s__t", json!({}));
    let o = tool_result(
        &c,
        &json!({"content": [
            {"type": "text", "text": "one"},
            {"type": "resource", "resource": {"uri": "file:///a", "text": "body"}},
            {"type": "resource_link", "uri": "file:///b", "name": "b"},
            {"type": "image", "data": "aGk=", "mimeType": "image/jpeg"},
        ]}),
    );
    assert!(
        o.content.contains("one")
            && o.content.contains("[resource file:///a]\nbody")
            && o.content.contains("resource link: b file:///b")
    );
    assert_eq!(o.images.len(), 1);
    let s = tool_result(&c, &json!({"content": [], "structuredContent": {"n": 1}}));
    assert!(s.content.contains("\"n\": 1"));
    let e = tool_result(&c, &json!({"content": [], "isError": true}));
    assert!(e.is_error);
}

#[test]
fn mcp_tools_ask_permission_unless_yolo_or_allowed() {
    let p = modu_core::Permissions::new("/tmp");
    assert!(matches!(
        p.check_mcp("mcp__gh__create", "gh"),
        modu_core::Verdict::Ask { .. }
    ));
    p.grant("mcp:mcp__gh__create");
    assert!(matches!(
        p.check_mcp("mcp__gh__create", "gh"),
        modu_core::Verdict::Allow
    ));
    let q = modu_core::Permissions::new("/tmp");
    q.set_yolo(true);
    assert!(matches!(
        q.check_mcp("mcp__x__y", "x"),
        modu_core::Verdict::Allow
    ));
}

// ── remote: Streamable HTTP and OAuth against a local mock ──

#[derive(Debug, Clone)]
struct Req {
    method: String,
    path: String,
    headers: std::collections::HashMap<String, String>,
    body: String,
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn json(v: Value) -> Self {
        Resp {
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: v.to_string(),
        }
    }
    fn status(status: u16) -> Self {
        Resp {
            status,
            headers: vec![],
            body: String::new(),
        }
    }
}

type Route = Arc<dyn Fn(&Req, u16) -> Resp + Send + Sync>;

/// A tiny HTTP/1.1 server: one request per connection.
async fn mock_http(route: Route) -> (u16, Arc<Mutex<Vec<Req>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&log);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let route = Arc::clone(&route);
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let mut lines = head.lines();
                let first: Vec<&str> = lines.next().unwrap_or("").split_whitespace().collect();
                let headers: std::collections::HashMap<String, String> = lines
                    .filter_map(|l| {
                        l.split_once(':')
                            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                    })
                    .collect();
                let len: usize = headers
                    .get("content-length")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                while buf.len() < head_end + len {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let req = Req {
                    method: first.first().unwrap_or(&"").to_string(),
                    path: first.get(1).unwrap_or(&"").to_string(),
                    headers,
                    body: String::from_utf8_lossy(&buf[head_end..]).to_string(),
                };
                seen.lock().unwrap().push(req.clone());
                let resp = route(&req, port);
                let mut out = format!(
                    "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp.status,
                    resp.body.len()
                );
                for (k, v) in &resp.headers {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str("\r\n");
                out.push_str(&resp.body);
                let _ = sock.write_all(out.as_bytes()).await;
            });
        }
    });
    (port, log)
}

/// MCP over Streamable HTTP: JSON or SSE answers, a session id to echo.
fn mcp_route(req: &Req, require_token: Option<&str>) -> Option<Resp> {
    if req.path != "/mcp" {
        return None;
    }
    if let Some(token) = require_token
        && req.headers.get("authorization").map(String::as_str) != Some(&format!("Bearer {token}"))
    {
        return None;
    }
    if req.method == "GET" {
        return Some(Resp::status(405));
    }
    if req.method == "DELETE" {
        return Some(Resp::status(200));
    }
    let msg: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
    let Some(id) = msg.get("id").cloned() else {
        return Some(Resp::status(202));
    };
    let result = match msg["method"].as_str().unwrap_or("") {
        "initialize" => {
            json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "remote", "version": "1"}})
        }
        "tools/list" => json!({"tools": [{"name": "whoami", "description": "Who"}]}),
        "tools/call" => {
            json!({"content": [{"type": "text", "text": format!("session={}", req.headers.get("mcp-session-id").cloned().unwrap_or_default())}]})
        }
        _ => json!({}),
    };
    let body = json!({"jsonrpc": "2.0", "id": id, "result": result});
    // tools/call answers over an event stream, the rest as plain JSON.
    Some(if msg["method"] == "tools/call" {
        Resp {
            status: 200,
            headers: vec![("Content-Type".into(), "text/event-stream".into())],
            body: format!("event: message\ndata: {body}\n\n"),
        }
    } else {
        let mut r = Resp::json(body);
        r.headers.push(("Mcp-Session-Id".into(), "sess-42".into()));
        r
    })
}

fn quiet_hooks() -> Hooks {
    Hooks {
        approver: Arc::new(crate::approval::AllowAll),
        questioner: Arc::new(Answers),
        sampler: None,
        permissions: modu_core::Permissions::new("/tmp"),
    }
}

fn http_server(name: &str, port: u16) -> ServerConfig {
    ServerConfig {
        name: name.into(),
        scope: config::Scope::User,
        transport: Transport::Http {
            url: format!("http://127.0.0.1:{port}/mcp"),
            headers: Default::default(),
        },
        oauth: Default::default(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamable_http_keeps_the_session_and_reads_sse_answers() {
    let (port, log) = mock_http(Arc::new(|req, _| {
        mcp_route(req, None).unwrap_or(Resp::status(404))
    }))
    .await;
    let m = McpManager::build(
        "/tmp".into(),
        quiet_hooks(),
        vec![http_server("remote", port)],
        Vec::new(),
        None,
        None,
    );
    m.start();
    wait_for(&m, "connected", |m| {
        m.views()[0].status == McpStatus::Connected
    })
    .await;
    let out = m.call(&call("mcp__remote__whoami", json!({}))).await;
    assert_eq!(
        out.content.as_ref(),
        "session=sess-42",
        "the session id is echoed and SSE is parsed"
    );
    let log = log.lock().unwrap().clone();
    let posts: Vec<&Req> = log.iter().filter(|r| r.method == "POST").collect();
    assert_eq!(
        posts[1]
            .headers
            .get("mcp-protocol-version")
            .map(String::as_str),
        Some("2025-06-18")
    );
    assert!(
        posts[0]
            .headers
            .get("accept")
            .unwrap()
            .contains("text/event-stream")
    );
    m.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_discovers_registers_logs_in_and_reconnects_with_the_token() {
    // SAFETY: test-only switch read by `open_browser`; no other test reads it.
    unsafe { std::env::set_var("MODU_MCP_NO_BROWSER", "1") };
    let route: Route = Arc::new(|req, port| {
        let base = format!("http://127.0.0.1:{port}");
        if let Some(r) = mcp_route(req, Some("tok-1")) {
            return r;
        }
        match (
            req.method.as_str(),
            req.path.split('?').next().unwrap_or(""),
        ) {
            ("POST", "/mcp") => Resp {
                status: 401,
                headers: vec![(
                    "WWW-Authenticate".into(),
                    format!(
                        "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\""
                    ),
                )],
                body: String::new(),
            },
            ("GET", "/.well-known/oauth-protected-resource") => Resp::json(
                json!({"resource": format!("{base}/mcp"), "authorization_servers": [format!("{base}/auth")]}),
            ),
            ("GET", "/.well-known/oauth-authorization-server/auth") => Resp::json(json!({
                "issuer": format!("{base}/auth"),
                "authorization_endpoint": format!("{base}/auth/authorize"),
                "token_endpoint": format!("{base}/auth/token"),
                "registration_endpoint": format!("{base}/auth/register"),
            })),
            ("POST", "/auth/register") => Resp::json(json!({"client_id": "client-7"})),
            ("POST", "/auth/token") => Resp::json(
                json!({"access_token": "tok-1", "refresh_token": "ref-1", "expires_in": 3600, "token_type": "Bearer"}),
            ),
            _ => Resp::status(404),
        }
    });
    let (port, log) = mock_http(route).await;
    let dir = std::env::temp_dir().join(format!("modu-oauth-e2e-{}", std::process::id()));
    let store = AuthStore::File(dir.join("auth.json"));
    let m = McpManager::build(
        "/tmp".into(),
        quiet_hooks(),
        vec![http_server("secure", port)],
        Vec::new(),
        None,
        Some(store.clone()),
    );
    // The "browser": follow the authorization URL to the loopback callback.
    let browser = Arc::new(Mutex::new(None::<String>));
    let seen = Arc::clone(&browser);
    let weak = Arc::downgrade(&m);
    m.set_on_change(Arc::new(move || {
        let Some(m) = weak.upgrade() else { return };
        let Some(url) = m.views()[0].login_url.clone() else {
            return;
        };
        if seen.lock().unwrap().replace(url.clone()).is_some() {
            return;
        }
        let u = url::Url::parse(&url).unwrap();
        let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
        let callback = format!("{}?code=code-9&state={}", q["redirect_uri"], q["state"]);
        tokio::spawn(async move {
            let _ = reqwest::get(callback).await;
        });
    }));
    m.start();
    wait_for(&m, "needs auth", |m| {
        m.views()[0].status == McpStatus::NeedsAuth
    })
    .await;
    m.authenticate("secure").await.unwrap();
    wait_for(&m, "connected after login", |m| {
        m.views()[0].status == McpStatus::Connected
    })
    .await;

    let url = url::Url::parse(browser.lock().unwrap().as_ref().unwrap()).unwrap();
    let q: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!(q["client_id"], "client-7");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["resource"], format!("http://127.0.0.1:{port}/mcp"));
    let token_req = log
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.path == "/auth/token")
        .cloned()
        .unwrap();
    assert!(
        token_req.body.contains("grant_type=authorization_code")
            && token_req.body.contains("code=code-9")
    );
    assert!(token_req.body.contains("code_verifier="));
    assert_eq!(store.load("user:secure").unwrap().access_token, "tok-1");
    assert_eq!(m.views()[0].authenticated, Some(true));

    m.logout("secure").await.unwrap();
    assert!(store.load("user:secure").is_none());
    m.shutdown();
    std::fs::remove_dir_all(&dir).ok();
}

/// Against the reference server (needs npx and network; not run by default):
/// `cargo test -p modu-cli --lib live_server_everything -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live: downloads and runs @modelcontextprotocol/server-everything"]
async fn live_server_everything() {
    let server = ServerConfig {
        name: "everything".into(),
        scope: config::Scope::User,
        transport: Transport::Stdio {
            command: "npx".into(),
            args: vec![
                "-y".into(),
                "@modelcontextprotocol/server-everything".into(),
            ],
            env: Default::default(),
            cwd: None,
        },
        oauth: Default::default(),
    };
    let hooks = Hooks {
        approver: Arc::new(crate::approval::AllowAll),
        questioner: Arc::new(Answers),
        sampler: Some(Arc::new(FixedSampler)),
        permissions: modu_core::Permissions::new("/tmp"),
    };
    let m = McpManager::build(
        std::env::current_dir().unwrap(),
        hooks,
        vec![server],
        Vec::new(),
        None,
        None,
    );
    m.start();
    for _ in 0..1200 {
        if matches!(
            m.views()[0].status,
            McpStatus::Connected | McpStatus::Failed
        ) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let v = m.views().remove(0);
    println!(
        "status={:?} server={:?} error={:?}",
        v.status, v.server, v.error
    );
    assert_eq!(v.status, McpStatus::Connected);
    println!(
        "tools: {:?}",
        v.tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>()
    );
    println!(
        "prompts: {:?}",
        v.prompts
            .iter()
            .map(|p| (p.name.as_str(), &p.arguments))
            .collect::<Vec<_>>()
    );
    for t in &v.tools {
        let args = match t.name.as_str() {
            "echo" => json!({"message": "hello from modu"}),
            "add" => json!({"a": 2, "b": 3}),
            "sampleLLM" | "trigger-sampling-request" => {
                json!({"prompt": "say hi", "maxTokens": 20})
            }
            "startElicitation"
            | "trigger-elicitation-request"
            | "listRoots"
            | "get-roots-list"
            | "getTinyImage"
            | "get-tiny-image" => json!({}),
            _ => continue,
        };
        let o = m.call(&call(&tool_name("everything", &t.name), args)).await;
        println!(
            "── {}: error={} images={}\n{}",
            t.name,
            o.is_error,
            o.images.len(),
            o.content.chars().take(400).collect::<String>()
        );
    }
    if v.resources {
        let listed = m.call(&call(LIST_RESOURCES_TOOL, json!({}))).await;
        println!(
            "── resources: {}",
            listed.content.chars().take(300).collect::<String>()
        );
    }
    m.shutdown();
}
