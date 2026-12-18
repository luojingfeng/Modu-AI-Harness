//! Memory probe: check that 100 concurrent sessions stay within **1 GB** RSS.
//!
//! Usage:
//! ```text
//! cargo run --release -p xtask --bin mem-probe -- [session count] [target tokens per session]
//! ```
//!
//! Why this tool exists: memory numbers without a real measurement are empty
//! talk. This probe uses real RSS, not an estimate, and must run under
//! `--release` — debug struct layout and allocation behaviour do not represent
//! a release build.
//!
//! # What is loaded, and what is not
//!
//! This probe is meant to simulate "100 tasks happening at once", so what it
//! leaves on the heap must be **things that would actually be alive at the
//! same moment**:
//!
//! 1. **100 session histories** — resident, the only incompressible part.
//! 2. **100 assembled requests** — alive from the start of a turn to the end.
//! 3. **100 request bodies in flight** —— 请求体现在是**流式**发出去的：同一时刻
//!    每条只占"几个 16 KiB 的块"（实测 100 条共 8.4 MB，每条 84 KB）。改造前
//!    这一项是"100 份编码好的字节体" = 367 MB。
//!
//! # I got this wrong once; worth writing down
//!
//! The first probe left 100 wire-format structs and 100 `Value`s on the heap
//! together, measured **2102 MB, over the 2 GB budget**. I concluded that
//! `encode_body` detouring through `Value` was a 1.4 GB hole, and wrote that
//! into comments.
//!
//! It was fake. I treated things each request builds and immediately drops as
//! resident — that astronomical number was the probe inventing it. Weighed
//! by real lifetime: **1320 MB → 935 MB**. What we actually saved was **a
//! full body copy at assembly** (367 MB); the `Value` stretch is only 18 MB
//! on the real path.
//!
//! The conclusion was not wasted (that 367 MB is real, and the change stayed),
//! but measuring wrong once nearly made me prioritize a fictional number. The
//! rule here is: **first ask "how many copies of this are alive at once", then
//! decide whether to leave it on the heap.**
//!
//! # The real problem it caught
//!
//! Assembling a request **cloned each block into an independent string**.
//! Session history was already `Arc<str>` (`modu_core::Block` always was); it
//! was the provider-layer `ChatBlock` using `String` that broke sharing — so
//! at the moment of sending, the same conversation existed twice on the heap.
//! With 100 tasks each carrying 670k tokens, that item was **367 MB**.
//!
//! This is not an algorithm problem, it is a **representation problem** —
//! reading the code does not show it; only measuring does.
//!
//! # Why the memory assertion is not in `cargo test`
//!
//! Tried. The two `Arc::ptr_eq` checks stayed (they are exact; see the tests
//! below). The "live-byte delta before vs after encoding" one is not
//! trustworthy: the counter is process-wide, the test harness itself keeps
//! allocating and freeing next to it, and the same assertion can read more
//! than 2× apart across two runs — even a version that really detours through
//! `Value` still passes. An assertion that lets a mutation through is worse
//! than none: it makes people think there is a guard.
//!
//! So this one is left to this probe: it runs the real `client::encode_body`
//! path and exits non-zero on overshoot. Being slow is why it is not in
//! `cargo test`, not why it is unimportant.
//!
//! # 流式请求体这一项，踩过两次坑
//!
//! **第一次**：只把"字节"流式发出去、把 wire 树留着。那棵树在一个 670k token 的
//! 会话上是 **8.75 MB**（7882 条消息 / 10509 个块），比请求体还大——一次性编码时
//! 它只活一次序列化，流式发送时却要活满整个上传窗口。实测峰值 1446 MB，
//! **比改造前更差**。修法是不建整棵请求的树：按消息序列化
//! （`anthropic::AnthropicView` / `openai::OpenAiView`），同一时刻只有一条消息的树。
//!
//! **第二次**：body 流必须 `'static`（`reqwest::Body::wrap_stream`），于是想
//! "把请求克隆一份交给 body"——一个 670k token 的请求深拷 **5.3 MB**（7882 条
//! turn，每条一个 `Vec<ChatBlock>` 分配），100 并发 528 MB，比它要省掉的请求体
//! 还多。修法是让历史本身共享（`ChatRequest.messages: Arc<Vec<_>>`），克隆退化成
//! 一次引用计数（实测每个请求 3.8 KB）。
//!
//! 两次都不是"读代码能看出来"的问题：**只有量才知道**。

use futures::StreamExt;
use std::sync::Arc;

use modu_core::{Role, Session};
use modu_provider::{CachePolicy, ChatBlock, ChatRequest, ChatRole, ChatTurn};

use xtask::{fill, human, rss_bytes};

fn main() {
    let mut args = std::env::args().skip(1);
    let sessions: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(100);
    let per_session_tokens: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(670_000);

    // Warmup: the first allocation triggers heap growth and page mapping; not
    // counted in the baseline
    let _warm: Vec<u8> = vec![0u8; 8 * 1024 * 1024];
    drop(_warm);

    let baseline = rss_bytes();
    println!("baseline RSS (empty runtime)  : {}", human(baseline));

    let mut all: Vec<Session> = Vec::with_capacity(sessions);
    for i in 0..sessions {
        let mut s = Session::new(1_000_000);
        let _ = fill(&mut s, per_session_tokens);
        all.push(s);
        // Report every 25 to watch whether growth is linear (non-linear means
        // unexpected amplification)
        if (i + 1) % 25 == 0 {
            let now = rss_bytes();
            println!(
                "  built {:>3} sessions : {}  (delta {})",
                i + 1,
                human(now),
                human(now.saturating_sub(baseline))
            );
        }
    }

    let loaded = rss_bytes();
    let total_tokens: u64 = all.iter().map(|s| s.used_tokens()).sum();
    let delta = loaded.saturating_sub(baseline);
    let per_session = delta / sessions.max(1) as u64;

    println!();
    println!("sessions                      : {sessions}");
    println!("target tokens per session     : {per_session_tokens}");
    println!("total tokens                  : {total_tokens}");
    println!("loaded RSS                    : {}", human(loaded));
    println!("session occupancy delta       : {}", human(delta));
    println!("per-session delta             : {}", human(per_session));

    // Key ratio: actual memory cost per token. The only metric comparable
    // across configs.
    if total_tokens > 0 {
        let bytes_per_token = delta as f64 / total_tokens as f64;
        println!("memory cost per token         : {bytes_per_token:.2} bytes");
    }

    // ── Stage 2: 100 requests in flight at once ──
    //
    // Load **things that would actually be alive at the same moment**, not
    // "accumulate every intermediate of every step". The first version fell
    // for this: it left 100 `Value` intermediates and 100 wire-format structs
    // on the heap together, measuring a 2.1 GB astronomical number, while on
    // the real path both are **built per request and immediately dropped**.
    //
    // Only three things are alive at once:
    //   1. 100 session histories (resident)
    //   2. 100 assembled requests (alive from the start of a turn to the end)
    //   3. 100 **streaming** request bodies, each parked at "upload in progress"
    //
    // 第三项以前是"100 份编码好的字节体"（100 × 3.6 MB = 367 MB）。现在生产路径
    // 是**流式**的：请求体边序列化边发，HTTP 层读走一块才继续算下一块。所以这里的
    // 忠实还原是"100 条流都开出去、每条都已经被取走一块、生产者正堵在通道上"——
    // 那一刻每条在飞的常驻量是 wire 树 + 两个块，不是 3.6 MB。
    //
    // Wire-format structs 在这里是真实存在的（它们被流持有），所以这一行量到的
    // 就是它们；`Value` 树上一次改造已经消掉了。
    println!();
    println!("── stage 2: 100 requests in flight at once ──");
    let mut requests: Vec<ChatRequest> = Vec::with_capacity(sessions);
    for s in &all {
        requests.push(to_request(s));
    }
    let after_assembly = rss_bytes();
    println!("RSS after assembling 100 reqs : {}", human(after_assembly));
    println!(
        "  delta per request            : {}",
        human(after_assembly.saturating_sub(loaded) / sessions.max(1) as u64)
    );

    // 先只数一遍长度（不落地），顺便算出"如果还按老办法物化，这 100 条是多少"——
    // 那个数字是这次改造省下来的量，指着它看结果。
    //
    // 运行时**留在作用域里**：生产者跑在它的阻塞池上（正堵在通道上等网络），
    // 一旦把 runtime 丢掉，drop 会等阻塞任务收尾——而那些任务正等着有人来读。
    // 全部留到最后一起 drop：先丢流（通道关闭 → 生产者收工）再丢 runtime。
    // 请求以 `Arc` 共享给请求体（body 流必须 `'static`，得拥有它）。这一步实测
    // 每个请求 **3.8 KB**；整份深拷是 5.3 MB（7882 条 turn 的 Vec 分配），
    // 100 并发就是 528 MB——比它要省掉的请求体还多。
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let shared: Vec<std::sync::Arc<modu_provider::ChatRequest>> = requests
        .iter()
        .map(|r| std::sync::Arc::new(r.clone()))
        .collect();
    let mut would_be: u64 = 0;
    let streams = rt.block_on(async {
        let mut streams = Vec::with_capacity(sessions);
        for req in &shared {
            // Walk the **production** path, not an equivalent written here —
            // the probe's value is entirely "measuring what actually runs".
            let len =
                modu_provider::body::count_body(&modu_provider::anthropic::AnthropicView::new(req))
                    .expect("count");
            would_be += len.bytes as u64;
            let req = std::sync::Arc::clone(req);
            streams.push(Box::pin(modu_provider::body::stream_body(
                len.bytes,
                move |w| modu_provider::anthropic::AnthropicView::new(&req).write_to(w),
            )));
        }
        // 每条取走一块 = "已经开始上传"；剩下的块还堵在通道里等网络。
        for stream in streams.iter_mut() {
            let _ = stream.next().await;
        }
        streams
    });
    let _streams = streams;
    let peak = rss_bytes();

    // ── 代价：这一版序列化跑**两遍**（数长度一遍、真写一遍） ──
    //
    // 拿一条请求当样本，把三条路径各测一遍。只测一条、再乘会话数——把 100 条都物化
    // 出来测，等于把这个探针要证明的 367 MB 又造回内存里一次。
    {
        let one = &shared[0];
        let mut sink = Vec::new();
        let t0 = std::time::Instant::now();
        let one_shot = modu_provider::client::encode_body(one, modu_provider::Protocol::Anthropic)
            .expect("encode");
        let t_encode = t0.elapsed();

        let t0 = std::time::Instant::now();
        let len =
            modu_provider::body::count_body(&modu_provider::anthropic::AnthropicView::new(one))
                .expect("count");
        let t_count = t0.elapsed();

        let t0 = std::time::Instant::now();
        rt.block_on(async {
            let req = std::sync::Arc::clone(one);
            let mut stream = Box::pin(modu_provider::body::stream_body(len.bytes, move |w| {
                modu_provider::anthropic::AnthropicView::new(&req).write_to(w)
            }));
            sink.clear();
            while let Some(chunk) = stream.next().await {
                sink.extend_from_slice(&chunk.expect("stream"));
            }
        });
        let t_stream = t0.elapsed();
        assert_eq!(sink.len(), one_shot.len(), "两条路必须产出同样的字节数");

        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        println!();
        println!(
            "── stage 3: 序列化的代价（单请求样本，{} 字节）──",
            sink.len()
        );
        println!("  一次性编码（旧路径）   : {:.1} ms", ms(t_encode));
        println!("  计数（新路径第一遍）   : {:.1} ms", ms(t_count));
        println!("  流式写（新路径第二遍） : {:.1} ms", ms(t_stream));
        println!(
            "  新路径合计             : {:.1} ms（比旧路径多 {:.1} ms）",
            ms(t_count + t_stream),
            ms(t_count + t_stream) - ms(t_encode)
        );
    }
    println!("RSS with 100 bodies in flight : {}", human(peak));
    println!(
        "  streaming, per request       : {}",
        human(peak.saturating_sub(after_assembly) / sessions.max(1) as u64)
    );
    println!(
        "  (a materialised body would have been {}, by counting)",
        human(would_be)
    );

    // ── Verdict ──
    //
    // Compare **peak**, not steady state: the budget is "100 tasks running at
    // once", and peak is the memory of that instant. Comparing against steady
    // state systematically underestimates.
    const BUDGET: u64 = 1024 * 1024 * 1024;
    println!();
    println!("steady RSS (history only)     : {}", human(loaded));
    println!("peak RSS (history+req+flight) : {}", human(peak));
    println!();
    if peak <= BUDGET {
        println!(
            "OK peak within 1 GB budget, headroom {} (used {:.1}%)",
            human(BUDGET - peak),
            peak as f64 / BUDGET as f64 * 100.0
        );
    } else {
        println!(
            "FAIL peak over 1 GB budget by {} (used {:.1}%)",
            human(peak - BUDGET),
            peak as f64 / BUDGET as f64 * 100.0
        );
        std::process::exit(1);
    }
}

/// Assemble one session into a request, shaped like `Agent::build_request`.
///
/// Deliberately copy that logic rather than reuse it: the probe is measuring
/// the cost of **this assembly style**. If `build_request` one day borrows
/// instead of cloning, the numbers here should move with it — sharing the
/// implementation would hide that signal.
fn to_request(session: &Session) -> ChatRequest {
    let mut req = ChatRequest::new("probe", "system prompt", CachePolicy::Off);
    for turn in session.turns() {
        let role = match turn.role() {
            Role::Assistant => ChatRole::Assistant,
            Role::Tool => ChatRole::Tool,
            Role::System | Role::User => ChatRole::User,
        };
        let blocks = turn
            .blocks()
            .iter()
            .map(|b| match b {
                modu_core::Block::Text(t) => ChatBlock::Text(Arc::clone(t)),
                modu_core::Block::NativeResponse(t) => ChatBlock::NativeResponse(Arc::clone(t)),
                modu_core::Block::Reasoning(t) => ChatBlock::Reasoning(Arc::clone(t)),
                modu_core::Block::Image { media_type, data } => ChatBlock::Image {
                    media_type: media_type.clone(),
                    data: Arc::clone(data),
                },
                modu_core::Block::ToolCall { id, name, args } => ChatBlock::ToolCall {
                    id: Arc::clone(id),
                    name: Arc::clone(name),
                    args: Arc::clone(args),
                },
                modu_core::Block::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => ChatBlock::ToolResult {
                    call_id: Arc::clone(call_id),
                    content: Arc::clone(content),
                    is_error: *is_error,
                },
            })
            .collect();
        req.push(ChatTurn { role, blocks });
    }
    req
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Assembly **must share** the body, not copy it.
    ///
    /// # Why not assert on "how many extra bytes"
    ///
    /// At first I wrote a byte-count threshold; it let a real copy through:
    /// assembly also allocates **block structure** (one enum + one `Arc` header
    /// per block), which grows with block count and is independent of body
    /// length, about half the body. So a "copied some of it" delta lands
    /// between "copy nothing" and "copy everything", and any threshold is
    /// luck.
    ///
    /// And this is not a matter of degree: either it points at the same
    /// memory, or it does not. `Arc::ptr_eq` asks that question directly,
    /// needs no threshold, and does not drift with sample shape.
    #[test]
    fn assembling_a_request_shares_the_text_instead_of_copying_it() {
        let mut session = Session::new(1_000_000);
        fill(&mut session, 120_000);

        let req = to_request(&session);

        let from_session: Vec<&modu_core::Block> =
            session.turns().flat_map(|t| t.blocks().iter()).collect();
        let from_request: Vec<&ChatBlock> =
            req.messages.iter().flat_map(|t| t.blocks.iter()).collect();
        assert_eq!(
            from_session.len(),
            from_request.len(),
            "assembly must not add or drop blocks, only change representation"
        );

        let mut checked = 0usize;
        for (a, b) in from_session.iter().zip(&from_request) {
            match (a, b) {
                (modu_core::Block::Text(x), ChatBlock::Text(y)) => {
                    assert!(
                        Arc::ptr_eq(x, y),
                        "text block was copied: assembly should share the same allocation"
                    );
                    checked += 1;
                }
                (
                    modu_core::Block::ToolCall { id, name, args },
                    ChatBlock::ToolCall {
                        id: i2,
                        name: n2,
                        args: a2,
                    },
                ) => {
                    assert!(Arc::ptr_eq(id, i2), "tool-call id was copied");
                    assert!(Arc::ptr_eq(name, n2), "tool name was copied");
                    assert!(Arc::ptr_eq(args, a2), "tool args were copied");
                    checked += 1;
                }
                (
                    modu_core::Block::ToolResult {
                        call_id, content, ..
                    },
                    ChatBlock::ToolResult {
                        call_id: c2,
                        content: t2,
                        ..
                    },
                ) => {
                    assert!(Arc::ptr_eq(call_id, c2), "tool-result id was copied");
                    assert!(Arc::ptr_eq(content, t2), "tool-result body was copied");
                    checked += 1;
                }
                (x, y) => panic!("block shapes do not match: {x:?} vs {y:?}"),
            }
        }
        assert!(
            checked > 1000,
            "sample too small ({checked} blocks) to detect copying"
        );

        // Same for the wire format: translation must not copy either.
        let wire = modu_provider::anthropic::to_wire(&req);
        let from_wire: Vec<&modu_provider::WireBlock> = wire
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .collect();
        let mut wired = 0usize;
        // The wire format merges Anthropic user turns and expands images, so
        // block counts no longer line up 1:1 with the request; walk in order
        // rather than pairing by index.
        let mut cursor = 0usize;
        'outer: for w in from_wire {
            while cursor < from_request.len() {
                let r = from_request[cursor];
                cursor += 1;
                match (r, w) {
                    (ChatBlock::Text(x), modu_provider::WireBlock::Text { text, .. }) => {
                        assert!(Arc::ptr_eq(x, text), "wire format copied text");
                        wired += 1;
                        continue 'outer;
                    }
                    (
                        ChatBlock::ToolCall { id, name, .. },
                        modu_provider::WireBlock::ToolUse {
                            id: wi, name: wn, ..
                        },
                    ) => {
                        assert!(Arc::ptr_eq(id, wi), "wire format copied tool-call id");
                        assert!(Arc::ptr_eq(name, wn), "wire format copied tool name");
                        wired += 1;
                        continue 'outer;
                    }
                    (
                        ChatBlock::ToolResult {
                            call_id, content, ..
                        },
                        modu_provider::WireBlock::ToolResult {
                            tool_use_id,
                            content: wc,
                            ..
                        },
                    ) => {
                        assert!(
                            Arc::ptr_eq(call_id, tool_use_id),
                            "wire format copied result id"
                        );
                        assert!(Arc::ptr_eq(content, wc), "wire format copied result body");
                        wired += 1;
                        continue 'outer;
                    }
                    // This request block produces no wire-format block (e.g. image took another branch)
                    _ => continue,
                }
            }
        }
        assert!(
            wired > 1000,
            "wire format only matched {wired} blocks; coverage is insufficient"
        );
    }

    /// In the bytes actually sent, tool arguments must be a **raw JSON object**.
    ///
    /// That is the whole point of `RawValue`: if it is degraded to a string
    /// at some step, the request body goes from `{"path":"a.rs"}` to
    /// `"{\"path\":\"a.rs\"}"`, and the provider rejects the whole turn
    /// because "input must be an object". The memory assertion above will not
    /// catch this (the two shapes have similar byte counts).
    #[test]
    fn tool_arguments_reach_the_wire_as_a_json_object_not_a_string() {
        let mut session = Session::new(1_000_000);
        fill(&mut session, 10_000);
        let req = to_request(&session);
        let wire = modu_provider::anthropic::to_wire(&req);

        let body = serde_json::to_string(&wire).expect("encode");
        assert!(
            body.contains(r#""input":{"file_path""#),
            "tool args did not enter the body as an object — they were degraded to a string"
        );
        assert!(
            !body.contains(r#""input":"{"#),
            "tool args were serialized as a string; the provider will reject"
        );
    }
}
