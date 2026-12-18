//! 真实进程下的内存：真 `modu-server`、真会话、真回合。
//!
//! ```text
//! cargo run --release -p xtask --bin mem-live -- [会话数] [每会话 token] [server 二进制]
//! ```
//!
//! # 与 `mem-probe` 的分工
//!
//! `mem-probe` 在**同一个进程里**造 100 份 `Session`，量的是"历史 + 组装请求 + 编码
//! 字节体"这条理论路径——它能精确切分每一段，但它不是真实的服务端：
//!
//! - 会话外壳不在里面（真实的每个 session 还有一个 `Agent`：工具表、权限、swarm、
//!   会话日志句柄、provider 句柄……）；
//! - 它假设 100 个回合**同时**在发请求；真实路径上每个 body 活多久、有多少个碰巧
//!   重叠，它管不着。
//!
//! 这个探针反过来：**不解释，直接量那个真在跑的进程**——真 `modu-server serve`
//! 子进程、真 Unix socket 协议、真 provider 路径、真回合。
//!
//! 1. 临时 `HOME` 里先写好 N 份会话日志（填充与 `mem-probe` 完全一致，数字才可互证）；
//! 2. 派生真的 `modu-server serve`（**子进程**，所以 `ps` 量到的是一个真实服务端）；
//! 3. 按协议开会话、订阅、`ResumeSession` 把历史读进内存；
//! 4. 一次把所有会话的回合全发出去（本地假后端慢慢地流式吐字，好让它们真的同时在飞）；
//! 5. 全程采样**那个子进程**的 RSS。
//!
//! 假后端跑在本进程里（线程），它的内存不算在服务端头上——量的是 agent 进程。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use modu_cli::persist::{SessionHeader, SessionLog};
use modu_core::Session;
use modu_protocol::{Event, Op};
use modu_server::server::{read_event, write_op};
use tokio::net::UnixStream;

use xtask::{fill, human, rss_of};

/// 假后端：每个请求慢慢地吐 `chunks` 段，好让回合在采样窗口里一直"在飞"。
/// 返回端口。跑在本进程的线程里。
fn spawn_mock(chunks: usize, delay: Duration) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            std::thread::spawn(move || serve_mock(stream, chunks, delay));
        }
    });
    port
}

fn serve_mock(mut s: TcpStream, chunks: usize, delay: Duration) {
    // 读完整请求（头 + Content-Length 指定的体）再回，免得半截读把对端顶复位。
    let mut head = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match s.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        head.extend_from_slice(&buf[..n]);
        if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            let text = String::from_utf8_lossy(&head[..pos]).to_ascii_lowercase();
            let declared = text
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if head.len() >= pos + 4 + declared {
                break;
            }
        }
    }

    if s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
        .is_err()
    {
        return;
    }
    for i in 0..chunks {
        let frame = format!(
            "data: {{\"id\":\"q\",\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"第 {i} 段。\"}},\"finish_reason\":null}}]}}\n\n"
        );
        if s.write_all(frame.as_bytes()).is_err() || s.flush().is_err() {
            return;
        }
        std::thread::sleep(delay);
    }
    let _ = s.write_all(b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n");
    let _ = s.flush();
}

fn main() {
    let mut args = std::env::args().skip(1);
    let sessions: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(100);
    let tokens: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(670_000);
    let server_bin = args
        .next()
        .unwrap_or_else(|| "target/release/modu-server".to_string());

    let root = std::env::temp_dir().join(format!("modu-mem-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    let sessions_dir = home.join(".modu").join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("session dir");
    let sock = root.join("modu.sock");

    // ── 1. 先把 N 份历史写到盘上（与 mem-probe 同一种填充） ──
    let mut ids = Vec::with_capacity(sessions);
    for i in 0..sessions {
        let id = format!("memlive-{i:03}");
        let log = SessionLog::open(
            &sessions_dir,
            SessionHeader::new(&id, "/tmp", "mock-model", "openai"),
        )
        .expect("open log");
        let mut session = Session::new(1_000_000);
        fill(&mut session, tokens);
        for turn in session.turns() {
            log.append(turn).expect("append");
        }
        ids.push(id);
    }
    let on_disk: u64 = std::fs::read_dir(&sessions_dir)
        .expect("read dir")
        .filter_map(|e| e.ok())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum();
    println!("会话数 / 每会话 token       : {sessions} / {tokens}");
    println!("盘上的历史合计              : {}", human(on_disk));
    println!();

    // ── 2. 派生真实服务端 ──
    let port = spawn_mock(60, Duration::from_millis(100)); // 一个回合 ~6 秒
    let mut server: Child = Command::new(&server_bin)
        .arg("serve")
        .arg(&sock)
        .env("HOME", &home)
        .env("MODU_BASE_URL", format!("http://127.0.0.1:{port}"))
        .env("MODU_PROTOCOL", "openai")
        .env("MODU_API_KEY", "mem-live")
        .env("MODU_MODEL", "mock-model")
        .env("MODU_CONTEXT_WINDOW", "1000000")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn modu-server");
    let pid = server.id();
    let wait_until = Instant::now() + Duration::from_secs(30);
    while !sock.exists() {
        if Instant::now() > wait_until {
            let _ = server.kill();
            panic!("modu-server 没把 socket 建起来");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let baseline = rss_of(pid);
    println!("服务端刚起、零会话          : {}", human(baseline));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();

    let (empty, loaded, peak, settled) = rt.block_on(async {
        // ── 3a. 开会话（空） ──
        // 会话 id 与连接绑在一起存着：id 一旦按顺序猜，就多了一个"注册顺序 == 创建顺序"
        // 的隐含假设，改了服务端就悄悄错位。
        let mut conns: Vec<(u64, String, UnixStream)> = Vec::with_capacity(sessions);
        for id in &ids {
            let mut s = UnixStream::connect(&sock).await.expect("connect");
            write_op(
                &mut s,
                &Op::CreateSession {
                    cwd: "/tmp".into(),
                    model: String::new(),
                },
            )
            .await
            .expect("create");
            let session = match read_event(&mut s).await.expect("created") {
                Event::SessionCreated { session } => session,
                other => panic!("expected SessionCreated, got {other:?}"),
            };
            // 开会话时后端补报两条（权限态 + 配额），跟着读完，免得后面串位
            let _ = read_event(&mut s).await;
            let _ = read_event(&mut s).await;
            write_op(&mut s, &Op::Subscribe { session })
                .await
                .expect("subscribe");
            conns.push((session, id.clone(), s));
        }
        let empty = rss_of(pid);

        // ── 3b. 把历史读进内存 ──
        let trace = std::env::var("MEM_LIVE_TRACE").is_ok();
        for (n, (session, id, s)) in conns.iter_mut().enumerate() {
            write_op(
                s,
                &Op::ResumeSession {
                    session: *session,
                    id: id.clone(),
                },
            )
            .await
            .expect("resume");
            loop {
                match read_event(s).await.expect("resumed") {
                    Event::SessionResumed { .. } => {
                        if trace {
                            println!("  resume #{n} 后 RSS {}", human(rss_of(pid)));
                        }
                        break;
                    }
                    Event::Error { message, .. } => panic!("resume failed: {message}"),
                    _ => {}
                }
            }
        }
        let loaded = rss_of(pid);

        // ── 4. 所有会话同时开跑 ──
        for (session, _id, s) in conns.iter_mut() {
            write_op(
                s,
                &Op::SendMessage {
                    session: *session,
                    text: "跑一轮".into(),
                },
            )
            .await
            .expect("send");
        }
        let sent = rss_of(pid);

        let done = Arc::new(AtomicUsize::new(0));
        for (_session, _id, mut s) in conns {
            let done = Arc::clone(&done);
            tokio::spawn(async move {
                loop {
                    match read_event(&mut s).await {
                        Ok(Event::TurnComplete { .. }) | Ok(Event::TurnFailed { .. }) => break,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                done.fetch_add(1, Ordering::SeqCst);
            });
        }

        let mut peak = sent;
        let deadline = Instant::now() + Duration::from_secs(60);
        while done.load(Ordering::SeqCst) < sessions && Instant::now() < deadline {
            peak = peak.max(rss_of(pid));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // 全部收工后再等一拍：看 RSS 会不会回落（macOS 上不会）
        tokio::time::sleep(Duration::from_secs(2)).await;
        let settled = rss_of(pid);
        (empty, loaded, peak, settled)
    });

    println!(
        "开 {sessions} 个空会话          : {}  (每会话 {})",
        human(empty),
        human(empty.saturating_sub(baseline) / sessions.max(1) as u64)
    );
    println!(
        "历史读进来（全部空闲）      : {}  (每会话 {})",
        human(loaded),
        human(loaded.saturating_sub(baseline) / sessions.max(1) as u64)
    );
    println!("{sessions} 个回合同时在飞（峰值）   : {}", human(peak));
    println!("全部收工、等 2 秒后         : {}", human(settled));
    println!();
    // 合成探针的数字**不写死在这里**：它随生产路径一起变（请求体改成流式之后就
    // 从 937.5 掉到 579 了），写死的那份只会变成一句过期的话。跑
    // `cargo run --release -p xtask --bin mem-probe -- <会话数> <token>` 看当前值。
    println!("—— 与 mem-probe 的同规模对照 ——");
    println!("  （合成探针的数字请现跑 mem-probe；它跟着生产路径变）");

    let _ = server.kill();
    let _ = server.wait();
    let _ = std::fs::remove_dir_all(&root);
}
