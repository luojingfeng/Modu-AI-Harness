use super::*;
use modu_core::{Block, Role, Turn};

fn workspace() -> PathBuf {
    let p = std::env::temp_dir().join(crate::persist::new_session_id());
    std::fs::create_dir(&p).unwrap();
    p
}

fn open(root: &Path) -> JobAudit {
    JobAudit::open(
        root,
        &root.join("process/native-audit/session"),
        "model",
        "openai",
        "sensitive-token",
    )
    .unwrap()
}

#[test]
fn job_audit_preserves_long_results_and_recoverable_byte_indexes_after_drop() {
    let root = workspace();
    let audit = open(&root);
    let dir = audit.directory().to_path_buf();
    let content = format!("HEAD{}TAIL_完整证据", "x".repeat(160_000));
    audit
        .append(&Turn::new(
            Role::Assistant,
            vec![Block::ToolCall {
                id: "call-1".into(),
                name: "Bash".into(),
                args: r#"{"command":"echo long-output"}"#.into(),
            }],
            1,
        ))
        .unwrap();
    audit
        .append(&Turn::new(
            Role::Tool,
            vec![Block::ToolResult {
                call_id: "call-1".into(),
                content: content.clone().into(),
                is_error: false,
            }],
            1,
        ))
        .unwrap();
    // Simulate interruption before a final model answer: dropping must not unlink evidence.
    drop(audit);
    let index = std::fs::read_to_string(dir.join("audit-index.jsonl")).unwrap();
    let rows: Vec<Value> = index
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let result = rows
        .iter()
        .find(|r| r["type"] == "turn" && r["blocks"][0]["type"] == "tool_result")
        .unwrap();
    let bytes = std::fs::read(dir.join(result["file"].as_str().unwrap())).unwrap();
    let start = result["byte_offset"].as_u64().unwrap() as usize;
    let len = result["byte_length"].as_u64().unwrap() as usize;
    let turn: Value = serde_json::from_slice(&bytes[start..start + len]).unwrap();
    assert_eq!(turn["blocks"][0]["content"], content);
    assert!(
        result["blocks"][0]["artifact_id"]
            .as_str()
            .unwrap()
            .starts_with("tool-result:")
    );
    assert!(
        !rows
            .iter()
            .any(|r| r["type"] == "status" && r["status"] == "complete")
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn job_audit_children_have_durable_linked_full_sessions_and_redact_credentials() {
    let root = workspace();
    let audit = open(&root);
    let child = audit.child(&root, "model", "openai", 7).unwrap();
    child
        .append(&Turn::new(
            Role::Assistant,
            vec![Block::ToolCall {
                id: "child-call".into(),
                name: "Bash".into(),
                args: r#"{"command":"echo sensitive-token"}"#.into(),
            }],
            1,
        ))
        .unwrap();
    child
        .append(&Turn::new(
            Role::Tool,
            vec![Block::ToolResult {
                call_id: "child-call".into(),
                content: "child-detail-sensitive-token-TAIL".into(),
                is_error: true,
            }],
            1,
        ))
        .unwrap();
    audit
        .status(1, "failed", Some("model_request_failed"))
        .unwrap();
    let dir = audit.directory().to_path_buf();
    drop(child);
    drop(audit);
    let index = std::fs::read_to_string(dir.join("audit-index.jsonl")).unwrap();
    assert!(index.contains("parent_session_id"));
    assert!(index.contains("child-call"));
    let mut sessions = 0;
    for path in std::fs::read_dir(&dir).unwrap().map(|x| x.unwrap().path()) {
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("._")
        {
            continue;
        }
        let text = std::fs::read_to_string(path).unwrap();
        assert!(!text.contains("sensitive-token"));
        sessions += usize::from(text.contains("child-detail-[REDACTED]-TAIL"));
    }
    assert_eq!(sessions, 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn job_audit_redacts_known_credentials_from_root_and_child_headers() {
    let root = workspace();
    let audit = JobAudit::open(
        &root,
        &root.join("native-audit"),
        "model-sensitive-token",
        "protocol-sensitive-token",
        "sensitive-token",
    )
    .unwrap();
    let child_cwd = root.join("child-sensitive-token");
    std::fs::create_dir(&child_cwd).unwrap();
    let child = audit
        .child(
            &child_cwd,
            "model-sensitive-token",
            "protocol-sensitive-token",
            1,
        )
        .unwrap();
    for file in std::fs::read_dir(audit.directory())
        .unwrap()
        .map(|x| x.unwrap().path())
    {
        if !file
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("._")
        {
            assert!(
                !std::fs::read_to_string(&file)
                    .unwrap()
                    .contains("sensitive-token"),
                "{}",
                file.display()
            );
        }
    }
    drop(child);
    drop(audit);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn job_audit_complete_fixture_includes_child_and_immediate_tool_journal() {
    let root = workspace();
    let audit = open(&root);
    audit.status(1, "running", None).unwrap();
    let child = audit.child(&root, "model", "openai", 9).unwrap();
    let call = ToolCall {
        id: "instant-call".into(),
        name: "Bash".into(),
        arguments: r#"{"command":"printf full-output"}"#.into(),
    };
    child.tool_call(&call).unwrap();
    let outcome = ToolOutcome::ok(
        "instant-call",
        format!("HEAD{}TAIL sensitive-token", "长证据".repeat(40_000)),
    );
    child.tool_result(&outcome).unwrap();
    // The batch turn was never committed; its already-completed tool remains available.
    audit.status(1, "complete", None).unwrap();
    if let Some(destination) = std::env::var_os("MODU_AUDIT_FIXTURE_DIR") {
        let destination = PathBuf::from(destination);
        std::fs::create_dir(&destination).unwrap();
        for path in std::fs::read_dir(audit.directory())
            .unwrap()
            .map(|x| x.unwrap().path())
        {
            if path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("._")
            {
                continue;
            }
            std::fs::copy(&path, destination.join(path.file_name().unwrap())).unwrap();
        }
        println!("AUDIT_FIXTURE={}", destination.display());
    }
    drop(child);
    drop(audit);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn job_audit_rejects_outside_parent_traversal_and_existing_directory() {
    let root = workspace();
    let outside = workspace();
    for dir in [outside.join("audit"), root.join("../escaped"), root.clone()] {
        assert!(JobAudit::open(&root, &dir, "model", "openai", "token").is_err());
    }
    let audit = open(&root);
    assert!(JobAudit::open(&root, audit.directory(), "model", "openai", "token").is_err());
    std::fs::remove_dir_all(root).unwrap();
    std::fs::remove_dir_all(outside).unwrap();
}

#[cfg(unix)]
#[test]
fn job_audit_rejects_symlinks_and_exposes_archive_write_failures() {
    use std::os::unix::fs::symlink;
    let root = workspace();
    let outside = workspace();
    symlink(&outside, root.join("linked")).unwrap();
    assert!(
        JobAudit::open(
            &root,
            &root.join("linked/audit"),
            "model",
            "openai",
            "token"
        )
        .is_err()
    );
    let audit = open(&root);
    let target = outside.join("untouched");
    std::fs::write(&target, "unchanged").unwrap();
    let index = audit.directory().join("audit-index.jsonl");
    std::fs::remove_file(&index).unwrap();
    symlink(&target, &index).unwrap();
    assert!(audit.append(&Turn::user("a new turn")).is_err());
    assert!(audit.failure().is_some());
    assert!(audit.status(1, "complete", None).is_err());
    assert_eq!(std::fs::read_to_string(target).unwrap(), "unchanged");
    std::fs::remove_dir_all(root).unwrap();
    std::fs::remove_dir_all(outside).unwrap();
}

#[test]
fn job_audit_detects_same_inode_truncation_and_equal_length_overwrite() {
    for stream in ["session", "index"] {
        for change in ["truncate", "overwrite"] {
            let root = workspace();
            let audit = open(&root);
            audit.append(&Turn::user("KNOWN_RECORD")).unwrap();
            audit.status(1, "running", None).unwrap();
            let path = if stream == "session" {
                audit.log.path().to_path_buf()
            } else {
                audit.directory().join("audit-index.jsonl")
            };
            let mut bytes = std::fs::read(&path).unwrap();
            if change == "truncate" {
                bytes.truncate(8);
            } else {
                let position = bytes.iter().position(|b| *b == b'a').unwrap();
                bytes[position] = b'b';
            }
            std::fs::write(&path, bytes).unwrap();
            assert!(
                audit.status(1, "complete", None).is_err(),
                "{stream} {change} must fail"
            );
            assert!(audit.failure().is_some());
            std::fs::remove_dir_all(root).unwrap();
        }
    }
}

#[test]
fn job_audit_multiple_children_keep_independent_complete_journals() {
    let root = workspace();
    let audit = open(&root);
    audit.status(1, "running", None).unwrap();
    let workers: Vec<_> = (1..=3)
        .map(|id| {
            let child = audit.child(&root, "model", "openai", id).unwrap();
            std::thread::spawn(move || {
                for n in 0..5 {
                    let call = ToolCall {
                        id: format!("child-{id}-call-{n}").into(),
                        name: "Read".into(),
                        arguments: r#"{"path":"facts.txt"}"#.into(),
                    };
                    child.tool_call(&call).unwrap();
                    child
                        .tool_result(&ToolOutcome::ok(call.id, format!("facts-{id}-{n}")))
                        .unwrap();
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(audit.active_tool_count(), 0);
    audit.status(1, "complete", None).unwrap();
    let rows: Vec<Value> = std::fs::read_to_string(audit.directory().join("audit-index.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.iter().filter(|r| r["type"] == "session").count(), 8);
    assert_eq!(
        rows.iter()
            .filter(|r| r["record_kind"] == "tool_result_completed")
            .count(),
        15
    );
    assert!(audit.failure().is_none());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn job_audit_keeps_approved_external_worktree_child_and_rejects_unfinished_tool() {
    let root = workspace();
    let worktree = workspace();
    let audit = open(&root);
    let child = audit.child(&worktree, "model", "openai", 8).unwrap();
    let call = ToolCall {
        id: "unfinished".into(),
        name: "Bash".into(),
        arguments: r#"{"command":"sleep 30"}"#.into(),
    };
    child.tool_call(&call).unwrap();
    assert!(audit.status(1, "complete", None).is_err());
    assert!(
        std::fs::read_to_string(audit.directory().join("audit-index.jsonl"))
            .unwrap()
            .contains(
                &worktree
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            )
    );
    assert!(audit.directory().starts_with(root.canonicalize().unwrap()));
    std::fs::remove_dir_all(root).unwrap();
    std::fs::remove_dir_all(worktree).unwrap();
}
