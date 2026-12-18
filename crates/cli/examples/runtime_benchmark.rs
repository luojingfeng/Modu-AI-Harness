//! Controlled offline scheduling benchmark against the real Agent/tool runtime.
//! The fake provider chooses schedules; this does not measure model intelligence.
use modu_cli::{Agent, Config};
use modu_provider::{
    ChatBlock, ChatRequest, ClientError, EventStream, Protocol, Provider, StreamEvent,
};
use serde_json::json;
use std::{
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const FILE_COUNT: usize = 6;
const FINAL: &str = "ACCEPTED: all six fixture contents verified";
const PROMPT: &str = "Read fixture-0.txt through fixture-5.txt and verify all six unique fixture values. Finish only after all six have been read successfully.";

struct FakeProvider {
    batch: bool,
    delay: Duration,
    calls: AtomicUsize,
}
impl Provider for FakeProvider {
    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        _: Protocol,
    ) -> Pin<Box<dyn Future<Output = Result<EventStream, ClientError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let mut verified = [false; FILE_COUNT];
            for block in req.messages.iter().flat_map(|turn| &turn.blocks) {
                if let ChatBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                } = block
                {
                    let index: usize = call_id
                        .strip_prefix("fixture-")
                        .and_then(|id| id.parse().ok())
                        .filter(|&i| i < FILE_COUNT)
                        .ok_or_else(|| {
                            ClientError::Parse("unexpected benchmark tool result".into())
                        })?;
                    if *is_error
                        || !content.contains(&format!("VALUE_{index}_VERIFIED"))
                        || verified[index]
                    {
                        return Err(ClientError::Parse("fixture acceptance failed".into()));
                    }
                    verified[index] = true;
                }
            }
            tokio::time::sleep(self.delay).await;
            let mut events = Vec::new();
            if verified.iter().all(|&read| read) {
                events.push(StreamEvent::TextDelta(FINAL.into()));
                events.push(StreamEvent::Done {
                    stop_reason: Some("stop".into()),
                });
            } else {
                for (index, &read) in verified.iter().enumerate() {
                    if read {
                        continue;
                    }
                    events.push(StreamEvent::ToolUseStart {
                        id: format!("fixture-{index}"),
                        name: "Read".into(),
                    });
                    events.push(StreamEvent::ToolInputDelta(
                        json!({"path":format!("fixture-{index}.txt")}).to_string(),
                    ));
                    events.push(StreamEvent::BlockStop);
                    if !self.batch {
                        break;
                    }
                }
                events.push(StreamEvent::Done {
                    stop_reason: Some("tool_calls".into()),
                });
            }
            Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))) as EventStream)
        })
    }
}

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> std::io::Result<Self> {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "modu-offline-benchmark-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir(&dir)?;
        let fixture = Self(dir);
        for index in 0..FILE_COUNT {
            std::fs::write(
                fixture.0.join(format!("fixture-{index}.txt")),
                format!("VALUE_{index}_VERIFIED\n"),
            )?;
        }
        Ok(fixture)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let repetitions: usize = args.first().map(|s| s.parse()).transpose()?.unwrap_or(3);
    let delay_ms: u64 = args.get(1).map(|s| s.parse()).transpose()?.unwrap_or(50);
    if !(1..=30).contains(&repetitions) || !(1..=1000).contains(&delay_ms) {
        return Err("repetitions must be 1..30; simulated request delay must be 1..1000 ms".into());
    }
    for trial in 0..repetitions {
        // Alternate order to avoid systematically assigning cold startup to serial.
        for batch in if trial % 2 == 0 {
            [false, true]
        } else {
            [true, false]
        } {
            let fixture = Fixture::new()?;
            let provider = Arc::new(FakeProvider {
                batch,
                delay: Duration::from_millis(delay_ms),
                calls: AtomicUsize::new(0),
            });
            let config = Config::from_lookup(|name| match name {
                "MODU_API_KEY" => Some("offline-fixture-not-a-credential".into()),
                "MODU_BASE_URL" => Some("https://offline.invalid".into()),
                "MODU_MODEL" => Some("offline-fixture".into()),
                "MODU_PROTOCOL" => Some("openai".into()),
                "MODU_EFFORT" => Some("medium".into()),
                "MODU_MAX_ROUNDS" => Some("16".into()),
                _ => None,
            })?;
            let mut agent = Agent::with_provider(config, fixture.0.clone(), provider.clone())?;
            let started = Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(30),
                agent.send_and_collect(PROMPT, &mut |_| {}),
            )
            .await;
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            let accepted = matches!(&result, Ok(Ok(result)) if result.final_text == FINAL && result.stats.tool_calls as usize == FILE_COUNT)
                && provider.calls.load(Ordering::SeqCst) == if batch { 2 } else { FILE_COUNT + 1 };
            println!(
                "{}",
                json!({
                    "trial":trial+1,"schedule":if batch {"batch"} else {"serial"},"accepted":accepted,
                    "elapsed_ms":elapsed_ms,"model_requests":provider.calls.load(Ordering::SeqCst),
                    "fixture_files":FILE_COUNT,"simulated_request_delay_ms":delay_ms,
                    "scope":"offline scripted scheduling mechanism; not live model speed",
                    "version":env!("CARGO_PKG_VERSION"),
                })
            );
            if !accepted {
                return Err("offline benchmark acceptance failed (see trial result)".into());
            }
        }
    }
    Ok(())
}
