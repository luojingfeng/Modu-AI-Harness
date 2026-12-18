//! Same-job followups must retain the host result and physical output contract.
use super::*;
use modu_provider::{ChatRequest, ClientError, EventStream, Protocol, Provider, StreamEvent};
use std::collections::VecDeque;

struct Replies {
    answers: Mutex<VecDeque<String>>,
    last: String,
}
impl Provider for Replies {
    fn stream<'a>(
        &'a self,
        _: &'a ChatRequest,
        _: Protocol,
    ) -> Pin<Box<dyn Future<Output = Result<EventStream, ClientError>> + Send + 'a>> {
        let text = self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.last.clone());
        Box::pin(async move {
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(StreamEvent::TextDelta(text)),
                Ok(StreamEvent::Done {
                    stop_reason: Some("stop".into()),
                }),
            ])) as EventStream)
        })
    }
}

struct Fixture {
    base: PathBuf,
    launch: PathBuf,
    owned: PathBuf,
    peer: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let base = std::env::temp_dir().join(crate::persist::new_session_id());
        let launch = base.join("launch");
        let owned = base.join("owned 项目");
        let peer = base.join("peer");
        for p in [&launch, &owned, &peer] {
            std::fs::create_dir_all(p).unwrap();
            std::fs::write(p.join("result.json"), "{}\n").unwrap();
        }
        Self {
            base,
            launch,
            owned,
            peer,
        }
    }
    fn agent(&self, answers: Vec<String>) -> Agent {
        let config = Config::from_lookup(|key| match key {
            "MODU_API_KEY" => Some("synthetic-key".into()),
            "MODU_BASE_URL" => Some("https://example.invalid".into()),
            "MODU_MODEL" => Some("synthetic-model".into()),
            _ => None,
        })
        .unwrap();
        let provider = Arc::new(Replies {
            last: answers.last().unwrap().clone(),
            answers: Mutex::new(answers.into()),
        });
        let agent = Agent::with_provider(config, self.launch.clone(), provider).unwrap();
        agent.set_yolo(true);
        agent
    }
    fn task(&self) -> serde_json::Value {
        serde_json::json!({"prompt":"Inspect the synthetic result", "background":true,
            "isolation":"none", "owned_paths":[self.owned], "result_format":"task_result"})
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}
fn result(file: &std::path::Path, unfinished: &[&str]) -> String {
    serde_json::json!({"version":1,"conclusion":"synthetic stage result", "files":[file],
        "evidence":[],"verification":[],"artifacts":[],"unfinished":unfinished})
    .to_string()
}
async fn launch(agent: &Agent, args: serde_json::Value) -> u64 {
    let outcome = agent.launch_child(args, &mut String::new()).await.unwrap();
    serde_json::from_str::<serde_json::Value>(&outcome).unwrap()["task_id"]
        .as_u64()
        .unwrap()
}
async fn control(agent: &Agent, args: serde_json::Value) -> serde_json::Value {
    let outcome = agent
        .task_control(&ToolCall {
            id: "control".into(),
            name: "TaskControl".into(),
            arguments: args.to_string().into(),
        })
        .await;
    assert!(!outcome.is_error, "{}", outcome.content);
    serde_json::from_str(&outcome.content).unwrap()
}
async fn settled(agent: &Agent, id: u64) -> serde_json::Value {
    let receipt = control(
        agent,
        serde_json::json!({"task_id":id,"action":"wait","wait_ms":2000}),
    )
    .await;
    assert_eq!(receipt["settled"], true, "{receipt}");
    receipt
}
async fn followup(agent: &Agent, id: u64) {
    let receipt = control(
        agent,
        serde_json::json!({"task_id":id,"action":"followup",
        "message":"Continue the same job"}),
    )
    .await;
    assert_eq!(receipt["task_id"], id);
}

#[tokio::test]
async fn followup_preserves_unfinished_result_rejection() {
    let f = Fixture::new();
    let file = f.owned.join("result.json");
    let agent = f.agent(vec![
        result(&file, &[]),
        result(&file, &["actual assigned work remains"]),
    ]);
    let id = launch(&agent, f.task()).await;
    assert_eq!(settled(&agent, id).await["status"], "completed");
    followup(&agent, id).await;
    let next = settled(&agent, id).await;
    assert_eq!(next["status"], "failed", "{next}");
    assert!(
        next["output"]
            .as_str()
            .unwrap()
            .contains("TaskResult contains unfinished work")
    );
    assert_eq!(next["reusable_session"], true);
}

#[tokio::test]
async fn followup_preserves_failed_job_contract_and_owned_outputs() {
    let f = Fixture::new();
    let file = f.owned.join("result.json");
    let agent = f.agent(vec![
        result(&file, &["not done"]),
        result(&file, &["not done"]),
        result(&file, &[]),
    ]);
    let id = launch(&agent, f.task()).await;
    assert_eq!(settled(&agent, id).await["status"], "failed");
    followup(&agent, id).await;
    let next = settled(&agent, id).await;
    assert_eq!(next["status"], "completed", "{next}");
    assert!(
        next["result_contract"].is_object(),
        "host validation was skipped: {next}"
    );
    assert_eq!(next["result_contract"]["files"][0], file.to_str().unwrap());
    assert_eq!(next["revision"], 2);
}

#[tokio::test]
async fn followup_does_not_admit_peer_outputs() {
    let f = Fixture::new();
    let agent = f.agent(vec![
        result(&f.owned.join("result.json"), &[]),
        result(&f.peer.join("result.json"), &[]),
    ]);
    let id = launch(&agent, f.task()).await;
    assert_eq!(settled(&agent, id).await["status"], "completed");
    followup(&agent, id).await;
    let next = settled(&agent, id).await;
    assert_eq!(next["status"], "failed", "{next}");
    assert!(
        next["output"]
            .as_str()
            .unwrap()
            .contains("outside the readable task output scope")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn followup_keeps_initial_physical_scope_after_symlink_retarget() {
    let f = Fixture::new();
    let file = f.owned.join("result.json");
    let agent = f.agent(vec![result(&file, &[]), result(&file, &[])]);
    let id = launch(&agent, f.task()).await;
    assert_eq!(settled(&agent, id).await["status"], "completed");
    std::fs::rename(&f.owned, f.base.join("original-owned")).unwrap();
    std::os::unix::fs::symlink(&f.peer, &f.owned).unwrap();
    followup(&agent, id).await;
    let next = settled(&agent, id).await;
    assert_eq!(next["status"], "failed", "{next}");
    assert!(
        next["output"]
            .as_str()
            .unwrap()
            .contains("outside the readable task output scope")
    );
}

#[tokio::test]
async fn explicit_new_job_does_not_inherit_old_result_contract() {
    let f = Fixture::new();
    let agent = f.agent(vec![
        result(&f.owned.join("result.json"), &[]),
        "NEW_TEXT_JOB".into(),
    ]);
    let id = launch(&agent, f.task()).await;
    assert_eq!(settled(&agent, id).await["status"], "completed");
    let same = launch(
        &agent,
        serde_json::json!({"prompt":"New independent text job","reuse_agent_id":id,
        "new_workspace":true,"isolation":"none","background":true}),
    )
    .await;
    assert_eq!(same, id);
    let next = settled(&agent, id).await;
    assert_eq!(next["status"], "completed", "{next}");
    assert_eq!(next["result_contract"], serde_json::Value::Null);
    assert_eq!(next["output"], "NEW_TEXT_JOB");
}

#[tokio::test]
async fn plain_text_followup_stays_plain_text() {
    let f = Fixture::new();
    let agent = f.agent(vec!["TEXT_ONE".into(), "TEXT_TWO".into()]);
    let id = launch(
        &agent,
        serde_json::json!({"prompt":"Plain text task","isolation":"none","background":true}),
    )
    .await;
    assert_eq!(settled(&agent, id).await["status"], "completed");
    followup(&agent, id).await;
    let next = settled(&agent, id).await;
    assert_eq!(next["status"], "completed", "{next}");
    assert_eq!(next["result_contract"], serde_json::Value::Null);
    assert_eq!(next["output"], "TEXT_TWO");
}

#[tokio::test]
async fn failed_preparation_preserves_reusable_contract() {
    let f = Fixture::new();
    let file = f.owned.join("result.json");
    let agent = f.agent(vec![
        result(&file, &[]),
        result(&file, &["still unfinished"]),
    ]);
    let id = launch(&agent, f.task()).await;
    assert_eq!(settled(&agent, id).await["status"], "completed");
    let invalid = agent
        .launch_child(
            serde_json::json!({"prompt":"invalid preparation",
        "reuse_agent_id":id,"isolation":"worktree","background":true}),
            &mut String::new(),
        )
        .await;
    assert!(invalid.unwrap_err().contains("isolation differs"));
    followup(&agent, id).await;
    let next = settled(&agent, id).await;
    assert_eq!(next["status"], "failed", "{next}");
    assert!(
        next["output"]
            .as_str()
            .unwrap()
            .contains("TaskResult contains unfinished work")
    );
}

#[tokio::test]
async fn explicit_empty_ownership_replaces_inherited_scope() {
    let f = Fixture::new();
    let file = f.owned.join("result.json");
    let agent = f.agent(vec![result(&file, &[])]);
    let id = launch(&agent, f.task()).await;
    assert_eq!(settled(&agent, id).await["status"], "completed");
    launch(
        &agent,
        serde_json::json!({"prompt":"Continue with no external outputs",
        "reuse_agent_id":id,"owned_paths":[],"background":true}),
    )
    .await;
    let next = settled(&agent, id).await;
    assert_eq!(next["status"], "failed", "{next}");
    assert!(
        next["output"]
            .as_str()
            .unwrap()
            .contains("outside the readable task output scope")
    );
}

#[tokio::test]
async fn new_structured_job_does_not_inherit_external_scope() {
    let f = Fixture::new();
    let file = f.owned.join("result.json");
    let agent = f.agent(vec![result(&file, &[])]);
    let id = launch(&agent, f.task()).await;
    assert_eq!(settled(&agent, id).await["status"], "completed");
    launch(
        &agent,
        serde_json::json!({"prompt":"Independent structured job",
        "reuse_agent_id":id,"new_workspace":true,"isolation":"none",
        "result_format":"task_result","background":true}),
    )
    .await;
    let next = settled(&agent, id).await;
    assert_eq!(next["status"], "failed", "{next}");
    assert!(
        next["output"]
            .as_str()
            .unwrap()
            .contains("outside the readable task output scope")
    );
}
