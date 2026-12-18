//! Prefix stability: the **only** premise of a cache hit.
//!
//! # Why this is the property most worth pinning
//!
//! The two cache mechanisms decide a hit differently, but they share one
//! premise — **the prefix is byte-identical**:
//!
//! - Anthropic: breakpoint cache covers everything "up to here"; the next
//!   turn looks up the hash at that position;
//! - DeepSeek / OpenAI: the server caches automatically; a hit is "I have
//!   seen this prefix".
//!
//! So any non-determinism **silently** kills the cache — no error, no
//! fallback, just a higher bill with no trail. `HashMap` iteration order, a
//! timestamp mixed into the system prompt, the decimal places of a float
//! format, any of them is enough.
//!
//! Modu previously had nothing pinning this. This file does: run the real
//! dispatch path twice, and compare the same stretch of history block by
//! block across the two requests.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use modu_cli::{Agent, Config, SessionHeader, SessionLog};
use modu_provider::client::ClientError;
use modu_provider::{ChatRequest, EventStream, Protocol, Provider, StreamEvent, Usage};

/// Record the **wire-format bytes** of every request.
struct ByteRecorder {
    bodies: Mutex<Vec<Vec<u8>>>,
    calls: AtomicUsize,
    tool_loop: bool,
}

impl ByteRecorder {
    fn new() -> Self {
        Self {
            bodies: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            tool_loop: false,
        }
    }

    fn bodies(&self) -> Vec<Vec<u8>> {
        self.bodies.lock().expect("lock poisoned").clone()
    }
}

impl Provider for ByteRecorder {
    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        protocol: Protocol,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<EventStream, ClientError>> + Send + 'a>,
    > {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        // Go through **production** `encode_body`, same source as bytes actually sent
        let body = modu_provider::client::encode_body(req, protocol).expect("encode");
        self.bodies.lock().expect("lock poisoned").push(body);

        Box::pin(async move {
            let events = if self.tool_loop && n == 0 {
                let mut parser = modu_provider::OpenAiParser::new();
                let mut events = parser
                    .parse(r#"{"choices":[{"delta":{"reasoning_content":"tool reasoning"}}]}"#)
                    .unwrap();
                events.extend([
                    StreamEvent::ToolUseStart {
                        id: "cache-call".into(),
                        name: "Read".into(),
                    },
                    StreamEvent::ToolInputDelta(r#"{"path":"missing-cache-fixture"}"#.into()),
                    StreamEvent::Done {
                        stop_reason: Some("tool_calls".into()),
                    },
                ]);
                events
            } else {
                // An ordinary answer with no tool call — one request per turn
                vec![
                    // Use the production SSE parser, so a dropped reasoning delta breaks this test.
                    modu_provider::OpenAiParser::new().parse(r#"{"choices":[{"delta":{"reasoning_content":"opaque reasoning payload"}}]}"#).unwrap().into_iter().next().unwrap(),
                    StreamEvent::TextDelta("ok".to_string()),
                    StreamEvent::Usage(Usage::default()),
                    StreamEvent::Done { stop_reason: Some("end_turn".to_string()) },
                ]
            };
            let s: EventStream = Box::pin(futures::stream::iter(events.into_iter().map(Ok)));
            Ok(s)
        })
    }
}

/// Endpoints for the two wires.
///
/// **Both must be tested.** They decide a hit differently (explicit
/// breakpoint vs server-automatic), but what Modu must do is the same —
/// don't jitter the prefix. Jitter on either wire is a silent miss, and
/// "I'm not even using that wire" is the kind of thought you only have
/// after the bill arrives.
///
/// The endpoint must be a recognizable shape: an unrecognized endpoint
/// infers OpenAI and defaults cache to `Off`, so the Anthropic wire would
/// plant no breakpoints at all, and the test would still "pass".
const ANTHROPIC_ENDPOINT: &str = "https://api.anthropic.com";
const DEEPSEEK_ENDPOINT: &str = "https://api.deepseek.com";

/// `cache` is set explicitly: the default on auto-cache endpoints is `Off`,
/// so an assertion that "no breakpoint should appear" would pass
/// **vacuously** — what we need to test is that `MODU_CACHE_TTL=long` does
/// not leak across wires.
fn config_with(endpoint: &str, cache: &str) -> Config {
    Config::from_lookup(|k| match k {
        "MODU_API_KEY" => Some("test-key".into()),
        "MODU_BASE_URL" => Some(endpoint.to_string()),
        "MODU_MODEL" => Some("test-model".into()),
        "MODU_RETRY_MAX" => Some("0".into()),
        "MODU_CACHE_TTL" => Some(cache.to_string()),
        _ => None,
    })
    .expect("test config should construct")
}

/// Build a session: `cwd` is given separately because **it enters the
/// system prompt** — two sessions with different directories have
/// different prefixes by construction, and comparing their bytes is
/// comparing the wrong thing.
fn agent_at(endpoint: &str, cwd: &Path, log_dir: &Path, provider: Arc<ByteRecorder>) -> Agent {
    agent_at_with(endpoint, "long", cwd, log_dir, provider)
}

fn agent_at_with(
    endpoint: &str,
    cache: &str,
    cwd: &Path,
    log_dir: &Path,
    provider: Arc<ByteRecorder>,
) -> Agent {
    let protocol = if endpoint.contains("anthropic") {
        "anthropic"
    } else {
        "openai"
    };
    let mut agent =
        Agent::with_provider(config_with(endpoint, cache), cwd.to_path_buf(), provider).unwrap();
    agent.enable_log(
        SessionLog::open(
            log_dir,
            SessionHeader::new("p", "/tmp", "test-model", protocol),
        )
        .unwrap(),
    );
    agent
}

fn tmp_dir(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "modu-prefix-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Request body with `cache_control` markers stripped.
///
/// Breakpoint markers **move every turn** (the tail breakpoint slides from
/// last turn's last message to this turn's last message); that is by
/// design, not instability. What we compare is the **content** besides the
/// markers.
///
/// The strip itself also shows: once a breakpoint moves, the on-the-wire
/// bytes change — so breakpoint layout cannot shuffle every turn, or the
/// markers themselves would bust the cache.
fn strip_markers(body: &[u8]) -> serde_json::Value {
    let mut v: serde_json::Value = serde_json::from_slice(body).expect("should be valid JSON");
    fn walk(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(map) => {
                map.remove("cache_control");
                for (_, child) in map.iter_mut() {
                    walk(child);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items.iter_mut() {
                    walk(item);
                }
            }
            _ => {}
        }
    }
    walk(&mut v);
    v
}

/// Between two consecutive turns, the **already-sent stretch of history**
/// must be byte-identical.
///
/// This is the entire capital of the cache: one jitter and the whole prefix
/// of the next turn no longer matches, and it will not error — it will
/// just recompute every turn at full price.
#[tokio::test]
async fn an_already_sent_history_is_byte_identical_on_the_next_turn() {
    for endpoint in [ANTHROPIC_ENDPOINT, DEEPSEEK_ENDPOINT] {
        check_history_is_append_only(endpoint).await;
    }
}

async fn check_history_is_append_only(endpoint: &str) {
    let dir = tmp_dir("stable");
    let provider = Arc::new(ByteRecorder::new());
    let mut agent = agent_at(endpoint, &dir, &dir, provider.clone());

    let mut sink = String::new();
    agent
        .send("first", &mut |t: &str| sink.push_str(t))
        .await
        .unwrap();
    agent
        .send("second", &mut |t: &str| sink.push_str(t))
        .await
        .unwrap();
    agent
        .send("third", &mut |t: &str| sink.push_str(t))
        .await
        .unwrap();

    let bodies = provider.bodies();
    assert_eq!(bodies.len(), 3, "three turns should produce three requests");

    let snapshots: Vec<serde_json::Value> = bodies.iter().map(|b| strip_markers(b)).collect();

    // Turn by turn: request N must **fully contain** every message of
    // request N-1, and that stretch must be byte-identical
    for i in 1..snapshots.len() {
        let prev = snapshots[i - 1]["messages"]
            .as_array()
            .expect("messages should be an array");
        let cur = snapshots[i]["messages"]
            .as_array()
            .expect("messages should be an array");
        assert!(
            cur.len() > prev.len(),
            "message count did not grow on turn {} — history was not append-only",
            i + 1
        );
        for (k, old) in prev.iter().enumerate() {
            assert_eq!(
                old,
                &cur[k],
                "on turn {}, message {k} differs from the previous turn — \
                 already-sent history was rewritten, the whole cache prefix will miss",
                i + 1
            );
        }
        // Same for the tool table and system prompt: they are the highest-yield stretch
        assert_eq!(
            snapshots[i - 1]["tools"],
            snapshots[i]["tools"],
            "tool table changed on turn {} — it is the stable prefix; one move voids the lot",
            i + 1
        );
        assert_eq!(
            snapshots[i - 1]["system"],
            snapshots[i]["system"],
            "system prompt changed on turn {}",
            i + 1
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Assembling the same history twice must yield identical bytes.
///
/// This pins another class of jitter: `HashMap` iteration order, `Value`
/// key order, float formatting. They can differ **twice in a row in the
/// same process**, independent of whether history was rewritten.
#[tokio::test]
async fn assembling_the_same_history_twice_yields_the_same_bytes() {
    // Two sessions share **the same working directory**: cwd enters the
    // system prompt, so two requests with different directories should not
    // match, and comparing their bytes would be comparing the wrong thing
    let cwd = tmp_dir("twice-cwd");
    let dir = tmp_dir("twice");
    let provider = Arc::new(ByteRecorder::new());
    let mut agent = agent_at(ANTHROPIC_ENDPOINT, &cwd, &dir, provider.clone());

    let mut sink = String::new();
    agent
        .send("same line", &mut |t: &str| sink.push_str(t))
        .await
        .unwrap();
    let first = provider.bodies();

    // A new session (another log dir), identical input
    let dir2 = tmp_dir("twice-2");
    let provider2 = Arc::new(ByteRecorder::new());
    let mut agent2 = agent_at(ANTHROPIC_ENDPOINT, &cwd, &dir2, provider2.clone());
    let mut sink2 = String::new();
    agent2
        .send("same line", &mut |t: &str| sink2.push_str(t))
        .await
        .unwrap();
    let second = provider2.bodies();

    assert_eq!(
        first[0], second[0],
        "the same input assembled into different bytes — there is non-determinism in the middle, cache will miss at random"
    );

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

/// Breakpoint markers must sit on **content**, not on something that changes every turn.
#[tokio::test]
async fn markers_sit_on_content_that_survives_the_next_turn() {
    let dir = tmp_dir("markers");
    let provider = Arc::new(ByteRecorder::new());
    let mut agent = agent_at(ANTHROPIC_ENDPOINT, &dir, &dir, provider.clone());

    let mut sink = String::new();
    agent
        .send("first", &mut |t: &str| sink.push_str(t))
        .await
        .unwrap();
    agent
        .send("second", &mut |t: &str| sink.push_str(t))
        .await
        .unwrap();

    let bodies = provider.bodies();
    for (i, body) in bodies.iter().enumerate() {
        let v: serde_json::Value = serde_json::from_slice(body).expect("valid JSON");
        let msgs = v["messages"].as_array().expect("messages");
        let last = msgs.last().expect("at least one message");
        let has_marker = last["content"]
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|b| b.get("cache_control").is_some()));
        assert!(
            has_marker,
            "turn {} tail breakpoint is not on the last message — the next turn cannot read it",
            i + 1
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Each wire's request shape is correct on its own — especially they **must
/// not leak into each other**.
///
/// `cache_control` is Anthropic-only. Sending it to an OpenAI-compatible
/// endpoint is ignored at best, and rejected at worst (strict gateways
/// error on unknown fields). Conversely, the OpenAI wire relies on
/// server-automatic cache and **has no field to plant**, so that wire must
/// not show a single breakpoint — if it does, Modu is stuffing something
/// into a place that does not understand it.
#[tokio::test]
async fn each_line_gets_only_the_cache_fields_its_protocol_understands() {
    // ── Anthropic: must have breakpoints, and TTL order must be valid ──
    {
        let dir = tmp_dir("shape-anthropic");
        let provider = Arc::new(ByteRecorder::new());
        let mut agent = agent_at(ANTHROPIC_ENDPOINT, &dir, &dir, provider.clone());
        let mut sink = String::new();
        agent
            .send("ask once", &mut |t: &str| sink.push_str(t))
            .await
            .unwrap();

        let v: serde_json::Value =
            serde_json::from_slice(&provider.bodies()[0]).expect("valid JSON");
        let ttls = collect_ttls(&v);
        assert!(
            !ttls.is_empty(),
            "Anthropic wire planted no breakpoints — cache is fully off"
        );
        // The 1h tier must all sit before the 5m tier, or the whole request is rejected
        let last_long = ttls.iter().rposition(|t| t.as_deref() == Some("1h"));
        let first_short = ttls.iter().position(|t| t.as_deref().is_none());
        if let (Some(l), Some(s)) = (last_long, first_short) {
            assert!(
                l < s,
                "breakpoint TTL order is invalid: 1h sits after 5m, the request will be rejected"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── DeepSeek / OpenAI: not a single breakpoint ──
    {
        let dir = tmp_dir("shape-deepseek");
        let provider = Arc::new(ByteRecorder::new());
        // Explicitly `long`: this case proves "even when config asks for
        // breakpoints, Anthropic fields are not sent to an endpoint that
        // does not understand them"
        let mut agent = agent_at_with(DEEPSEEK_ENDPOINT, "long", &dir, &dir, provider.clone());
        let mut sink = String::new();
        agent
            .send("ask once", &mut |t: &str| sink.push_str(t))
            .await
            .unwrap();

        let body = String::from_utf8(provider.bodies()[0].clone()).expect("should be UTF-8");
        assert!(
            !body.contains("cache_control"),
            "an auto-prefix-cache endpoint showed `cache_control` — that wire has no breakpoint to plant; \
             stuffing it in is gambling with the live request"
        );
        // On that wire, system is the first message, not a top-level field
        let v: serde_json::Value = serde_json::from_slice(&provider.bodies()[0]).unwrap();
        assert!(
            v.get("system").is_none(),
            "OpenAI protocol must not have a top-level system"
        );
        assert_eq!(
            v["messages"][0]["role"], "system",
            "OpenAI protocol puts system as the first messages entry"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Collect breakpoint TTL tiers in `tools → system → messages` order.
///
/// `None` means no `ttl` field, i.e. the 5-minute default.
fn collect_ttls(v: &serde_json::Value) -> Vec<Option<String>> {
    let mut out = Vec::new();
    let mut visit = |block: &serde_json::Value| {
        if let Some(cc) = block.get("cache_control") {
            out.push(cc.get("ttl").and_then(|t| t.as_str()).map(str::to_string));
        }
    };
    if let Some(tools) = v["tools"].as_array() {
        for t in tools {
            visit(t);
        }
    }
    match &v["system"] {
        serde_json::Value::Array(blocks) => {
            for b in blocks {
                visit(b);
            }
        }
        serde_json::Value::Object(o) => visit(&serde_json::Value::Object(o.clone())),
        _ => {}
    }
    if let Some(msgs) = v["messages"].as_array() {
        for m in msgs {
            if let Some(blocks) = m["content"].as_array() {
                for b in blocks {
                    visit(b);
                }
            }
        }
    }
    out
}

#[tokio::test]
async fn image_turn_is_unchanged_on_the_next_user_request() {
    let dir = tmp_dir("image-prefix");
    let provider = Arc::new(ByteRecorder::new());
    let mut agent = agent_at(DEEPSEEK_ENDPOINT, &dir, &dir, provider.clone());
    agent
        .send_with_images(
            "inspect",
            vec![modu_provider::ChatBlock::image("image/png", &[1, 2, 3])],
            &mut |_| {},
        )
        .await
        .unwrap();
    agent.send("continue", &mut |_| {}).await.unwrap();
    let bodies = provider.bodies();
    let first: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
    let next: serde_json::Value = serde_json::from_slice(&bodies[1]).unwrap();
    assert_eq!(
        first["messages"][1], next["messages"][1],
        "image history must remain cache-stable"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn reasoning_survives_next_turn_and_session_log() {
    let dir = tmp_dir("reasoning-prefix");
    let provider = Arc::new(ByteRecorder::new());
    let mut agent = agent_at(DEEPSEEK_ENDPOINT, &dir, &dir, provider.clone());
    let mut visible = String::new();
    agent
        .send("first", &mut |s| visible.push_str(s))
        .await
        .unwrap();
    agent
        .send("next", &mut |s| visible.push_str(s))
        .await
        .unwrap();
    assert!(
        !visible.contains("opaque reasoning"),
        "protocol metadata must not leak into displayed answers"
    );
    let bodies = provider.bodies();
    let next: serde_json::Value = serde_json::from_slice(&bodies[1]).unwrap();
    assert_eq!(
        next["messages"][2]["reasoning_content"],
        "opaque reasoning payload"
    );
    for turn in agent.session().turns() {
        let encoded = modu_cli::persist::encode_turn(turn);
        let modu_cli::persist::Entry::Turn(decoded) =
            modu_cli::persist::parse_line(&encoded).unwrap()
        else {
            panic!("expected turn")
        };
        assert_eq!(
            turn, &decoded,
            "reasoning/image metadata must survive resume"
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn tool_loop_and_long_replay_keep_all_prior_messages() {
    let dir = tmp_dir("tool-long-prefix");
    let mut recorder = ByteRecorder::new();
    recorder.tool_loop = true;
    let provider = Arc::new(recorder);
    let mut agent = agent_at(DEEPSEEK_ENDPOINT, &dir, &dir, provider.clone());
    for n in 0..64 {
        agent
            .send(&format!("continue {n}"), &mut |_| {})
            .await
            .unwrap();
    }
    let bodies: Vec<serde_json::Value> = provider
        .bodies()
        .iter()
        .map(|b| serde_json::from_slice(b).unwrap())
        .collect();
    assert_eq!(bodies.len(), 65, "first turn must execute a tool round");
    assert_eq!(
        bodies[1]["messages"][2]["reasoning_content"],
        "tool reasoning"
    );
    assert_eq!(bodies[1]["messages"][3]["role"], "tool");
    for pair in bodies.windows(2) {
        let old = pair[0]["messages"].as_array().unwrap();
        let new = pair[1]["messages"].as_array().unwrap();
        assert_eq!(
            old.as_slice(),
            &new[..old.len()],
            "replay rewrote a cached history message"
        );
        assert_eq!(pair[0]["tools"], pair[1]["tools"]);
    }
    let _ = std::fs::remove_dir_all(dir);
}
