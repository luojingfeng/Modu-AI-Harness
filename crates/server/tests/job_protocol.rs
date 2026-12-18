use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn job_protocol_probe_is_machine_readable_without_credentials() {
    let output = Command::new(env!("CARGO_BIN_EXE_modu-server"))
        .arg("--job-protocol")
        .env_clear()
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["protocol"], "modu-job");
    assert_eq!(value["version"], 1);
}

#[test]
fn job_server_rejects_version_before_making_a_request() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_modu-server"))
        .arg("job")
        .env_clear()
        .env("MODU_API_KEY", "test-not-secret")
        .env("MODU_BASE_URL", "http://127.0.0.1:1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"version\":999,\"prompt\":\"hello\"}\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let lines = String::from_utf8(output.stdout).unwrap();
    assert!(lines.contains("unsupported_protocol"), "{lines}");
}
