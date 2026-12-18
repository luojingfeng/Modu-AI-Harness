//! Offline mechanism comparison: same jobs/settings, only dependency edges differ.
use modu_cli::{Agent, Config};
use modu_provider::{
    ChatBlock, ChatRequest, ChatRole, ClientError, EventStream, Protocol, Provider, StreamEvent,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
const FINAL: &str = "ACCEPTED: identical job outputs";
struct Fixture(std::path::PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct Scripted {
    workflow: Value,
    started: Instant,
    delay_ms: u64,
    events: Mutex<Vec<Value>>,
    requests: Mutex<Vec<Value>>,
    outputs: Mutex<Vec<String>>,
}
fn done(text: String) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text),
        StreamEvent::Done {
            stop_reason: Some("stop".into()),
        },
    ]
}
impl Provider for Scripted {
    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        protocol: Protocol,
    ) -> Pin<Box<dyn Future<Output = Result<EventStream, ClientError>> + Send + 'a>> {
        Box::pin(async move {
            let text = req
                .messages
                .iter()
                .rev()
                .find(|t| t.role == ChatRole::User)
                .map(|t| {
                    t.blocks
                        .iter()
                        .filter_map(|b| {
                            if let ChatBlock::Text(s) = b {
                                Some(s.as_ref())
                            } else {
                                None
                            }
                        })
                        .collect::<String>()
                })
                .unwrap_or_default();
            let task = text.rsplit("Your task:\n").next().unwrap_or(&text).trim();
            let job = task
                .strip_prefix("BENCH_JOB:")
                .map(|s| s.split_whitespace().next().unwrap_or("").to_owned());
            let session = req
                .responses_options
                .session_id
                .as_deref()
                .unwrap_or("missing");
            self.requests.lock().unwrap().push(json!({"job":job,"session":session,"model":req.model,"effort":format!("{:?}",req.effort),"protocol":protocol.as_str()}));
            let events = if let Some(job) = job {
                self.events.lock().unwrap().push(json!({"job":job,"event":"start","at_ms":self.started.elapsed().as_secs_f64()*1000.0,"session":session}));
                let units = match job.as_str() {
                    "B" => 4,
                    "C" => 3,
                    _ => 1,
                };
                tokio::time::sleep(Duration::from_millis(self.delay_ms * units)).await;
                let result = format!("RESULT:{job}");
                self.outputs.lock().unwrap().push(result.clone());
                self.events.lock().unwrap().push(json!({"job":job,"event":"finish","at_ms":self.started.elapsed().as_secs_f64()*1000.0,"session":session}));
                done(result)
            } else {
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
                let result = req.messages.iter().flat_map(|t| &t.blocks).find_map(|b| {
                    if let ChatBlock::ToolResult {
                        call_id,
                        content,
                        is_error,
                    } = b
                    {
                        if call_id.as_ref() == "workflow" {
                            Some((content, *is_error))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                });
                if let Some((result, is_error)) = result {
                    let parsed: Value = serde_json::from_str(result).map_err(|e| {
                        ClientError::Parse(format!("workflow result is not JSON: {e}: {result}"))
                    })?;
                    let expected = self.workflow["tasks"].as_array().unwrap();
                    let tasks = parsed["tasks"]
                        .as_array()
                        .ok_or_else(|| ClientError::Parse("missing task results".into()))?;
                    if is_error
                        || parsed["success"] != true
                        || tasks.len() != expected.len()
                        || !expected.iter().all(|e| {
                            tasks.iter().any(|t| {
                                t["id"] == e["id"]
                                    && t["state"] == "Completed"
                                    && t["result"].as_str().is_some_and(|r| {
                                        r.contains(&format!("RESULT:{}", e["id"].as_str().unwrap()))
                                    })
                            })
                        })
                    {
                        return Err(ClientError::Parse(format!(
                            "workflow acceptance failed: {result}"
                        )));
                    }
                    done(FINAL.into())
                } else {
                    vec![
                        StreamEvent::ToolUseStart {
                            id: "workflow".into(),
                            name: "RunWorkflow".into(),
                        },
                        StreamEvent::ToolInputDelta(self.workflow.to_string()),
                        StreamEvent::BlockStop,
                        StreamEvent::Done {
                            stop_reason: Some("tool_calls".into()),
                        },
                    ]
                }
            };
            Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))) as EventStream)
        })
    }
}
fn workflow(schedule: &str) -> Value {
    let ids: Vec<String> = if schedule == "reuse_10" {
        (0..10).map(|i| format!("J{i}")).collect()
    } else {
        vec!["A".into(), "B".into(), "C".into()]
    };
    let tasks:Vec<_>=ids.iter().enumerate().map(|(i,id)| {
        let deps:Vec<String>=if schedule=="reuse_10" {if i==0 {vec![]} else {vec![ids[i-1].clone()]}} else if id=="C" {if schedule=="phase_barrier" {vec!["A".into(),"B".into()]} else {vec!["A".into()]}} else {vec![]};
        json!({"id":id,"prompt":format!("BENCH_JOB:{id}"),"owned_paths":[format!("scope/{id}")],"deps":deps})
    }).collect();
    json!({"name":"offline-orchestration","tasks":tasks})
}
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() > 2 {
        return Err("expected repetitions and delay_ms".into());
    }
    let repeats: usize = args.first().map(|s| s.parse()).transpose()?.unwrap_or(3);
    let delay_ms: u64 = args.get(1).map(|s| s.parse()).transpose()?.unwrap_or(50);
    if !(1..=30).contains(&repeats) || !(1..=1000).contains(&delay_ms) {
        return Err("repetitions 1..30; delay_ms 1..1000".into());
    }
    let mut failed = false;
    for trial in 1..=repeats {
        let order = if trial % 2 == 1 {
            ["phase_barrier", "dag", "reuse_10"]
        } else {
            ["dag", "phase_barrier", "reuse_10"]
        };
        for schedule in order {
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
            let fixture = Fixture(
                std::env::temp_dir()
                    .join(format!("modu-orchestration-{}-{stamp}", std::process::id())),
            );
            std::fs::create_dir(&fixture.0)?;
            let config = Config::from_lookup(|key| match key {
                "MODU_API_KEY" => Some("offline-not-a-credential".into()),
                "MODU_BASE_URL" => Some("https://offline.invalid".into()),
                "MODU_MODEL" => Some("offline-fixed-delay".into()),
                "MODU_PROTOCOL" => Some("openai".into()),
                "MODU_EFFORT" => Some("medium".into()),
                "MODU_WORKFLOW_SIZE" => Some("large".into()),
                "MODU_MAX_ROUNDS" => Some("32".into()),
                _ => None,
            })?;
            let provider = Arc::new(Scripted {
                workflow: workflow(schedule),
                started: Instant::now(),
                delay_ms,
                events: Mutex::new(vec![]),
                requests: Mutex::new(vec![]),
                outputs: Mutex::new(vec![]),
            });
            let mut agent = Agent::with_provider(config, fixture.0.clone(), provider.clone())?;
            let started = Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(90),
                agent.send_and_collect("BENCH_ROOT: execute the fixed workflow", &mut |_| {}),
            )
            .await;
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            let events = provider.events.lock().unwrap().clone();
            let requests = provider.requests.lock().unwrap().clone();
            let mut outputs = provider.outputs.lock().unwrap().clone();
            outputs.sort();
            let job_count = if schedule == "reuse_10" { 10 } else { 3 };
            let identities: BTreeSet<_> = requests
                .iter()
                .filter(|r| !r["job"].is_null())
                .map(|r| r["session"].as_str().unwrap().to_owned())
                .collect();
            let setting_set: BTreeSet<_> = requests
                .iter()
                .map(|r| format!("{}|{}|{}", r["model"], r["effort"], r["protocol"]))
                .collect();
            let final_ok = matches!(&result,Ok(Ok(r)) if r.final_text==FINAL);
            let error = match &result {
                Ok(Err(e)) => Some(e.to_string()),
                Err(e) => Some(e.to_string()),
                _ => None,
            };
            let spawned = agent.swarm().lock().unwrap().total_spawned();
            let accepted = final_ok
                && outputs.len() == job_count
                && requests.len() == job_count + 2
                // Worker quota and transport continuity have different lifetimes:
                // every independent job gets a fresh response chain while reusing identities.
                && spawned > 0
                && spawned <= 3
                && (schedule != "reuse_10" || spawned == 1)
                && agent.swarm_limits().max_concurrent == 3
                && identities.len() == job_count
                && !identities.contains("missing")
                && setting_set.len() == 1;
            failed |= !accepted;
            println!(
                "{}",
                json!({"trial":trial,"schedule":schedule,"accepted":accepted,"error":error,"elapsed_ms":elapsed_ms,"model_requests":requests.len(),"child_model_rounds":requests.iter().filter(|r|!r["job"].is_null()).count(),"root_model_rounds":requests.iter().filter(|r|r["job"].is_null()).count(),"agent_identities":spawned,"provider_child_sessions":identities.len(),"job_count":job_count,"events":events,"outputs":outputs,"settings":setting_set,"queue_wait_ms":null,"queue_wait_note":"not instrumented; events measure provider request start/finish, not scheduler queue admission","delay_ms":delay_ms,"version":env!("CARGO_PKG_VERSION"),"scope":"offline fixed-delay mechanism; not GPT/DeepSeek live speed; phase_barrier emulated with dependency edges"})
            );
        }
    }
    if failed {
        return Err("benchmark acceptance failed".into());
    }
    Ok(())
}
