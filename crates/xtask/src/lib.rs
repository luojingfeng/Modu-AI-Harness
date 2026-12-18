//! 探针共用的小工具：读 RSS、填会话历史、按人类习惯打印。
//!
//! 两个探针共用同一份填充代码是**故意**的：`mem-probe` 量的是"历史 + 请求 + 字节体"
//! 这条理论路径，`mem-live` 量的是"真进程、真会话、真回合"，两边要是各写一份填充，
//! 数字就没法互相印证了。

use std::process::Command;

use modu_core::{Role, Session, Turn, estimate_tokens};

/// 当前进程的常驻内存（字节）。
///
/// 用 `ps` 而不是平台 API：一次 fork 的开销对基准测试无所谓，还能省掉一个
/// libc/mach2 依赖，而且**与用户看到的那个 ps 是同一个数**。
pub fn rss_bytes() -> u64 {
    rss_of(std::process::id())
}

/// 指定进程的常驻内存（字节）。读不到（进程已退）返回 0。
pub fn rss_of(pid: u32) -> u64 {
    let out = match Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
    {
        Ok(out) => out,
        Err(_) => return 0,
    };
    let kb: u64 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    kb * 1024
}

pub fn human(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

/// 一段混合中英与代码的文本，形状像真实对话。
/// 保持 CJK 是为了让 token/字节比贴近中文会话。
pub const CHUNK: &str = "\
用户要求排查构建失败。我先看了 crates/core/src/history.rs 里的 compact 实现，\
发现 cutoff 计算在 recent 为空时会越界。修复方式是改用 saturating_sub。\
The error message was: thread 'main' panicked at src/history.rs:131 assertion failed. \
我已运行 cargo test 验证，54 个测试全部通过。";

/// 一次工具调用的参数，形状像真实的改文件补丁。
pub const ARGS: &str = r#"{"file_path":"crates/core/src/history.rs","old_string":"let cutoff = self.len() - keep;","new_string":"let cutoff = self.len().saturating_sub(keep);"}"#;

/// 把一个会话填成**真实的形状**。
///
/// 故意不是"全是纯文本的轮次"：真实长会话里大多数轮次是工具往返，而工具调用在组装
/// 请求时**必须被解析成 JSON 对象**（Anthropic 的 `input` 得是对象而不是字符串）。
/// 那棵树是原字符串的好几倍，且每回合重建——只填纯文本会完全漏掉这块成本。
pub fn fill(session: &mut Session, target_tokens: u64) -> u64 {
    let per_turn = u64::from(estimate_tokens(CHUNK));
    if per_turn == 0 {
        return 0;
    }
    let turns = target_tokens / per_turn;
    for i in 0..turns {
        // 三拍一循环：问 → 调工具 → 看结果。agent 会话的基本节奏。
        let turn = match i % 3 {
            0 => Turn::user(CHUNK),
            1 => Turn::new(
                Role::Assistant,
                [
                    modu_core::Block::Text(CHUNK.into()),
                    modu_core::Block::ToolCall {
                        id: format!("call_{i}").into(),
                        name: "Edit".into(),
                        args: ARGS.into(),
                    },
                ],
                per_turn as u32,
            ),
            // 结果必须引用**上一拍那个调用**的 id：写成自己这一拍的序号，
            // 两边永远配不上，`truncate_to_valid_pairing` 会把整段历史当成
            // "崩溃留下的半个工具调用"从尾部扔光（真实踩过：7882 轮只剩 1 轮）。
            _ => Turn::new(
                Role::Tool,
                [modu_core::Block::ToolResult {
                    call_id: format!("call_{}", i - 1).into(),
                    content: CHUNK.into(),
                    is_error: false,
                }],
                per_turn as u32,
            ),
        };
        session.push(turn);
    }
    session.used_tokens()
}
