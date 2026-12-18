//! Host job session persistence and resume (MODU_JOB_SESSIONS_DIR + resume_session_id).
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// Minimal OpenAI-compatible SSE endpoint: answers every request with `reply`
/// and records each request body.
fn fake_model(reply: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&bodies);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { break };
            let mut request = Vec::new();
            let mut buffer = [0_u8; 8192];
            loop {
                let count = socket.read(&mut buffer).unwrap_or(0);
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..count]);
                let Some(end) = request.windows(4).position(|x| x == b"\r\n\r\n") else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    seen.lock().unwrap().push(
                        String::from_utf8_lossy(&request[end + 4..end + 4 + length]).into_owned(),
                    );
                    break;
                }
            }
            let body = format!(
                concat!(
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
                    "data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}],",
                    "\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":2}}}}\n\n",
                    "data: [DONE]\n\n"
                ),
                reply
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes());
        }
    });
    (format!("http://{address}/v1"), bodies)
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "modu-job-resume-{}-{}-{}",
        name,
        std::process::id(),
        rand_suffix()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn rand_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// Run one job process with the given request lines; returns stdout events.
fn run_job(
    base: &str,
    home: &Path,
    sessions: Option<&Path>,
    requests: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_modu-server"));
    command
        .arg("job")
        .env_clear()
        .env("HOME", home)
        .env("MODU_API_KEY", "test-not-secret")
        .env("MODU_BASE_URL", base)
        .env("MODU_MODEL", "fixture-model")
        .env("MODU_PROTOCOL", "openai")
        .env("MODU_RETRY_MAX", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = sessions {
        command.env("MODU_JOB_SESSIONS_DIR", dir);
    }
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut events = Vec::new();
    for request in requests {
        stdin.write_all(format!("{request}\n").as_bytes()).unwrap();
        stdin.flush().unwrap();
        // Read until this request reaches a terminal event.
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let terminal = matches!(
                value["type"].as_str(),
                Some("result" | "error" | "final" | "done")
            ) || value.get("result").is_some();
            events.push(value);
            if terminal {
                break;
            }
        }
    }
    drop(stdin);
    let _ = child.wait();
    events
}

fn session_ids(dir: &Path) -> Vec<String> {
    let mut ids: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            let id = name.strip_suffix(".jsonl")?;
            (!id.starts_with('.') && !id.contains('.')).then(|| id.to_string())
        })
        .collect();
    ids.sort();
    ids
}

#[test]
fn probe_advertises_session_resume() {
    let output = Command::new(env!("CARGO_BIN_EXE_modu-server"))
        .arg("--job-protocol")
        .env_clear()
        .output()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["session_resume"], true);
}

#[test]
fn persisted_job_session_resumes_with_history_in_a_new_working_directory() {
    let (base, bodies) = fake_model("noted");
    let home = temp_dir("home");
    let sessions = temp_dir("sessions");
    let first_cwd = temp_dir("cwd1");
    let events = run_job(
        &base,
        &home,
        Some(&sessions),
        &[
            serde_json::json!({"version":1,"id":1,"prompt":"Remember the code word ZEBRA-42.","cwd":first_cwd}),
        ],
    );
    assert!(!events.iter().any(|e| e["type"] == "error"), "{events:?}");
    let ids = session_ids(&sessions);
    assert_eq!(ids.len(), 1, "one persistent log: {ids:?}");

    // The earlier attempt directory disappears; resume must use the new cwd.
    std::fs::remove_dir_all(&first_cwd).unwrap();
    let second_cwd = temp_dir("cwd2");
    let before = bodies.lock().unwrap().len();
    let events = run_job(
        &base,
        &home,
        Some(&sessions),
        &[
            serde_json::json!({"version":1,"id":1,"prompt":"Continue the interrupted work.","cwd":second_cwd,
            "resume_session_id":ids[0]}),
        ],
    );
    assert!(!events.iter().any(|e| e["type"] == "error"), "{events:?}");
    let recorded = bodies.lock().unwrap();
    let resumed = &recorded[before..];
    assert!(!resumed.is_empty());
    assert!(
        resumed.iter().any(
            |body| body.contains("ZEBRA-42") && body.contains("Continue the interrupted work.")
        ),
        "restored history must precede the new prompt: {resumed:?}"
    );
    // The original log is preserved and a continuation log is added.
    let after = session_ids(&sessions);
    assert_eq!(after.len(), 2, "{after:?}");
    assert!(after.contains(&ids[0]));
}

#[test]
fn resume_failures_are_explicit_errors() {
    let (base, _) = fake_model("noted");
    let home = temp_dir("home-fail");
    let sessions = temp_dir("sessions-fail");
    let cwd = temp_dir("cwd-fail");
    let events = run_job(
        &base,
        &home,
        Some(&sessions),
        &[
            serde_json::json!({"version":1,"id":1,"prompt":"x","cwd":cwd,"resume_session_id":"missing-session"}),
        ],
    );
    assert!(
        events.iter().any(|e| e["code"] == "resume_unavailable"),
        "{events:?}"
    );
    let events = run_job(
        &base,
        &home,
        None,
        &[serde_json::json!({"version":1,"id":1,"prompt":"x","cwd":cwd,"resume_session_id":"any"})],
    );
    assert!(
        events.iter().any(|e| e["code"] == "resume_unavailable"),
        "{events:?}"
    );
}

#[test]
fn resume_is_rejected_after_the_first_request() {
    let (base, _) = fake_model("noted");
    let home = temp_dir("home-late");
    let sessions = temp_dir("sessions-late");
    let cwd = temp_dir("cwd-late");
    let events = run_job(
        &base,
        &home,
        Some(&sessions),
        &[
            serde_json::json!({"version":1,"id":1,"prompt":"first","cwd":cwd}),
            serde_json::json!({"version":1,"id":2,"prompt":"second","cwd":cwd,"resume_session_id":"x"}),
        ],
    );
    assert!(
        events
            .iter()
            .any(|e| e["id"] == 2 && e["code"] == "invalid_request"),
        "{events:?}"
    );
}
