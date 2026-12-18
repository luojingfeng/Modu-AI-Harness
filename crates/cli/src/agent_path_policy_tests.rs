//! Prompt and actual Bash permission regressions for external project paths.
use super::*;

#[test]
fn path_policy_prompt_does_not_invent_a_cwd_denial() {
    for profile in [ToolProfile::Full, ToolProfile::ReadOnly] {
        let prompt = build_system_prompt(
            std::path::Path::new("/launch/workspace"),
            &Skills::default(),
            "",
            profile,
            false,
        );
        assert!(
            !prompt.contains("a command that reaches outside the working directory is refused"),
            "The prompt must not invent a blanket cwd boundary when actual permissions may authorize external project paths"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn path_policy_bash_uses_actual_permissions_for_external_project_paths() {
    let base = std::env::temp_dir().join(crate::persist::new_session_id());
    let launch = base.join("launch workspace");
    let project = base.join("external 项目");
    std::fs::create_dir_all(&launch).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let input = project.join("source.jsonl");
    let output = project.join("result.jsonl");
    let source = "{\"handle\":\"A1\"}\n{\"handle\":\"A2\"}\n";
    std::fs::write(&input, source).unwrap();
    let quote =
        |path: &std::path::Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\"'\"'"));
    let command = format!("cat {} > {}", quote(&input), quote(&output));
    let call = ToolCall {
        id: "external-project".into(),
        name: "Bash".into(),
        arguments: serde_json::json!({"command": command}).to_string().into(),
    };
    let ctx = ToolContext::new(launch);
    let restricted = Builtin::Bash.execute(&call, &ctx).await;
    assert!(
        restricted.is_error,
        "unapproved external write must remain blocked"
    );
    assert!(
        restricted.content.contains("outside workspace"),
        "{}",
        restricted.content
    );
    assert!(!output.exists(), "refusal must not create the result");
    ctx.permissions.set_yolo(true);
    let allowed = Builtin::Bash.execute(&call, &ctx).await;
    assert!(
        !allowed.is_error,
        "authorized external path was refused: {}",
        allowed.content
    );
    assert_eq!(std::fs::read_to_string(&output).unwrap(), source);
    std::fs::remove_dir_all(base).unwrap();
}
