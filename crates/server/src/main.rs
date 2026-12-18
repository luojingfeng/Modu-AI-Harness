//! Modu entry point.
//!
//! ```text
//! modu-server serve [socket path]    # start the server
//! modu-server selftest [N]           # create N sessions and report memory
//! ```

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use modu_cli::Config;
use modu_server::{ApprovalPolicy, State, serve};

/// `--approvals=auto|ask`。默认 `auto`：没有客户端能回答就自动放行（无头部署
/// 开箱即用）。认不出来的值**报错退出**，不悄悄用默认值——一个拼错的开关
/// 变成"审批行为神秘地和配置无关"，比直接报错难查得多。
fn parse_approvals(args: &[String]) -> Result<ApprovalPolicy, String> {
    match args.iter().find_map(|a| a.strip_prefix("--approvals=")) {
        None | Some("auto") => Ok(ApprovalPolicy::Auto),
        Some("ask") => Ok(ApprovalPolicy::Ask),
        Some(other) => Err(format!("--approvals={other} (expected auto or ask)")),
    }
}

fn usage() -> String {
    "usage: modu-server [serve [socket] [--yolo] [--approvals=auto|ask] | selftest [N]]".to_string()
}

fn rss_bytes() -> u64 {
    let pid = std::process::id().to_string();
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .expect("ps failed");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .unwrap_or(0)
        * 1024
}

fn human(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_048_576.0)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("serve");
    if cmd == "--job-protocol" {
        println!(
            "{}",
            serde_json::json!({"protocol":"modu-job", "version":1,
            "binary_version":env!("CARGO_PKG_VERSION"), "images":true,
            "audit_log":true,"audit_format":"modu-session-v1","session_resume":true})
        );
        return Ok(());
    }

    let workers = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(2).max(2))
        .unwrap_or(4);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?;

    match cmd {
        "job" => runtime.block_on(modu_server::job::serve())?,
        "serve" => {
            let socket = args
                .iter()
                .skip(1)
                .find(|arg| !arg.starts_with("--"))
                .map(PathBuf::from)
                .unwrap_or_else(default_socket_path);
            let base_config = Config::from_env()?;
            let store = modu_cli::ModelStore::open_default();
            let (config, failover) = store.apply_startup(&base_config);
            let policy = match parse_approvals(&args) {
                Ok(policy) => policy,
                Err(message) => {
                    eprintln!("modu-server: {message}");
                    eprintln!("{}", usage());
                    std::process::exit(2);
                }
            };
            let yolo = args.iter().any(|arg| arg == "--yolo");
            let state = Arc::new(
                State::new(config, 100)
                    .with_failover(failover)
                    .with_yolo(yolo)
                    .with_approvals(policy),
            );
            let (_tx, rx) = tokio::sync::watch::channel(false);

            // 服务端没有屏幕，但它的 stderr 可能就是**另一个进程**正在画的全屏 TUI 所用的
            // 同一个终端设备：供应商重试诊断裸写过去会落在光标处——在 TUI 里就是输入框
            // （实测 `[retry 1/5, waiting 5s] HTTP error: …` 覆盖了 `❯ ` 后的占位符）。
            // 因此诊断一律落到自己的日志文件，`MODU_SERVER_LOG` 可覆盖；接管失败时保持
            // stderr 行为，并在启动横幅里如实写明，不静默。
            let diagnostics_log = std::env::var("MODU_SERVER_LOG")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| socket.with_file_name("modu-server.log"));
            let diagnostics = modu_provider::diagnostics::capture_to_file(&diagnostics_log);

            println!("modu server");
            println!("  socket  {}", socket.display());
            println!("  concurrency limit 100");
            println!(
                "  approvals {policy:?} (no client attached -> {})",
                match policy {
                    ApprovalPolicy::Auto => "allow",
                    ApprovalPolicy::Ask => "deny",
                }
            );
            println!("  yolo    {}", if yolo { "on" } else { "off" });
            println!(
                "  diagnostics {}",
                match &diagnostics {
                    Ok(_) => diagnostics_log.display().to_string(),
                    Err(error) => format!("stderr ({error})"),
                }
            );
            println!("  resident memory {}", human(rss_bytes()));

            runtime.block_on(serve(state, &socket, rx))?;
        }

        "selftest" => {
            let n: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(100);
            // selftest does not issue network requests; use a config that will not actually connect
            let config = Config::from_env().unwrap_or(Config {
                compaction: modu_core::CompactionPolicy::default(),
                compaction_latency: None,
                prewarm_parallel: false,
                base_url: "http://127.0.0.1:1".into(),
                api_key: "selftest".into(),
                model: "selftest".into(),
                protocol: modu_cli::Protocol::Anthropic,
                auth_mode: modu_cli::AuthMode::ApiKey,
                max_tokens: Some(64),
                context_window: 670_000,
                cache: modu_cli::CachePolicy::Off,
                retry_max: 0,
                network_retry: modu_cli::NetworkRetry::disabled(),
                workflow_size: modu_core::WorkflowSize::default(),
                max_subagents: 200,
                root_subagents: 3,
                task_timeout: None,
                max_rounds: None,
                goal_token_budget: None,
                goal_limits: modu_cli::GoalLimits::default(),
                orchestrate: false,
                effort: modu_core::Effort::default(),
                responses_transport: modu_provider::ResponsesTransport::Sse,
                responses_verbosity: None,
                responses_parallel_tool_calls: true,
                responses_async_mode: modu_cli::config::NativeAsyncMode::Auto,
                responses_steering_mode: modu_cli::config::NativeAsyncMode::Auto,
                responses_service_tier: None,
                responses_transport_override: None,
                responses_verbosity_override: None,
                responses_parallel_override: None,
                cache_override: None,
                custom_headers: Vec::new(),
                session_affinity_header: None,
                review_policy: modu_cli::config::ReviewPolicy::OnMutation,
            });

            runtime.block_on(async move {
                let baseline = rss_bytes();
                let state = State::new(config, 1000);

                let mut ids = Vec::with_capacity(n);
                for i in 0..n {
                    ids.push(
                        state
                            .create_session_for_test(&format!("/tmp/selftest{i}"))
                            .await,
                    );
                }

                let loaded = rss_bytes();
                let delta = loaded.saturating_sub(baseline);
                println!("sessions            {n}");
                println!("baseline RSS        {}", human(baseline));
                println!("loaded RSS          {}", human(loaded));
                println!("session delta       {}", human(delta));
                println!("per-session delta   {}", human(delta / n.max(1) as u64));

                const BUDGET: u64 = 1024 * 1024 * 1024;
                if loaded <= BUDGET {
                    println!(
                        "\nOK within 1 GB budget (used {:.1}%)",
                        loaded as f64 / BUDGET as f64 * 100.0
                    );
                } else {
                    println!("\nFAIL over 1 GB budget");
                    std::process::exit(1);
                }
            });
        }

        other => {
            eprintln!("{}, got {other:?}", usage());
            std::process::exit(2);
        }
    }

    Ok(())
}

/// Default socket path.
///
/// Fixed per **user**, not per process: clients must find the same modu. A
/// pid in the path would change on every start and clients could not reconnect.
/// Socket mode is 0600, so a shared path does not create a cross-user access
/// problem.
fn default_socket_path() -> PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("modu.sock")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn approvals_default_to_auto() {
        assert_eq!(parse_approvals(&args(&[])).unwrap(), ApprovalPolicy::Auto);
        assert_eq!(
            parse_approvals(&args(&["/tmp/x.sock"])).unwrap(),
            ApprovalPolicy::Auto
        );
    }

    #[test]
    fn approvals_can_be_asked_instead() {
        assert_eq!(
            parse_approvals(&args(&["--approvals=ask"])).unwrap(),
            ApprovalPolicy::Ask
        );
        assert_eq!(
            parse_approvals(&args(&["--approvals=auto"])).unwrap(),
            ApprovalPolicy::Auto
        );
    }

    #[test]
    fn an_unrecognised_approvals_value_is_reported_not_ignored() {
        // 拼错的开关不许变成"配置没生效但也不报错"。
        let message = parse_approvals(&args(&["--approvals=maybe"])).unwrap_err();
        assert!(message.contains("maybe"), "{message}");
        assert!(message.contains("auto or ask"), "要说清合法值：{message}");
    }
}
