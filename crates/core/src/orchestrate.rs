//! Orchestration intent: when a real task should become
//! "phase barriers + in-phase concurrent fan-out".
//!
//! The model still emits `RunWorkflow` (declarative phases, no JS runtime).
//! This module only answers two zero-I/O questions:
//!
//! 1. Should this turn carry an orchestration hint (session flag / keyword)?
//! 2. Is the prompt chat, a small job, or a substantial task?
//!
//! The system prompt is frozen at session start (prefix cache). Turning
//! ultracode on mid-session must inject the hint into **this user turn**,
//! never rewrite the system prompt.

/// Shape of one user request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    /// Chat / Q&A. Stay on a single agent.
    Chat,
    /// Small enough that splitting would be worse than doing it inline.
    Small,
    /// Substantial: phase barriers + in-phase concurrent subagents.
    Substantial,
}

/// Explicit orchestration intent in the prompt.
///
/// Recognizes `ultracode`, `ultra-code`, `/ultracode`, and the Chinese
/// aliases users still type. ASCII match is case-insensitive.
pub fn has_orchestration_keyword(prompt: &str) -> bool {
    let ascii = prompt.to_ascii_lowercase();
    ascii.contains("ultracode")
        || ascii.contains("ultra-code")
        || prompt.contains("编排模式")
        || prompt.contains("超级编排")
}

/// Session / env flag. `ultracode` is equivalent to `1`/`true`/`on`.
pub fn parse_orchestrate_flag(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "on" | "yes" | "ultracode" | "ultra"
    )
}

/// Whether to inject the orchestration hint into **this user message**.
///
/// `system_already_has_hint`: the hint was frozen into the system prompt
/// (`MODU_ORCHESTRATE=1`). Re-injecting would only add noise.
///
/// `session_override`: `/ultracode` turned on at runtime. The system
/// prompt cannot change, so substantial tasks take the inject path.
///
/// A keyword in the prompt injects even when the session flag is off.
pub fn should_inject_turn_hint(
    prompt: &str,
    system_already_has_hint: bool,
    session_override: bool,
) -> bool {
    if system_already_has_hint {
        return false;
    }
    let kind = classify_task(prompt);
    if has_orchestration_keyword(prompt) {
        return kind != TaskKind::Chat;
    }
    session_override && kind == TaskKind::Substantial
}

/// Classify a user request.
///
/// Prefer `Small` on the margin (one agent) over calling chat `Substantial`
/// (that makes the model spawn three subagents for nothing).
pub fn classify_task(prompt: &str) -> TaskKind {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return TaskKind::Chat;
    }

    let rest = strip_orchestration_markup(trimmed);
    let rest = rest.trim();
    let chars = rest.chars().count();

    if rest.is_empty() || (chars < 16 && is_greeting(rest)) {
        return TaskKind::Chat;
    }
    if chars < 28 && is_greeting(rest) {
        return TaskKind::Chat;
    }
    if chars < 24
        && !has_work_signal(rest)
        && !looks_multi_step(rest)
        && !looks_like_file_task(rest)
    {
        return TaskKind::Chat;
    }

    if has_work_signal(rest) || looks_multi_step(rest) || chars > 160 {
        return TaskKind::Substantial;
    }
    TaskKind::Small
}

/// Strip keywords / command prefixes; what remains is the actual task.
fn strip_orchestration_markup(prompt: &str) -> String {
    let mut s = prompt.to_string();
    for pat in [
        "/ultracode",
        "/Ultracode",
        "ultracode:",
        "Ultracode:",
        "ULTRACODE:",
        "ultracode",
        "Ultracode",
        "ULTRACODE",
        "ultra-code",
        "Ultra-code",
        "编排模式：",
        "编排模式:",
        "编排模式",
        "超级编排",
    ] {
        s = s.replace(pat, " ");
    }
    s
}

fn is_greeting(s: &str) -> bool {
    let t = s
        .trim()
        .trim_end_matches(['!', '！', '?', '？', '.', '。', ' ', '，', ',']);
    let ascii = t.to_ascii_lowercase();
    matches!(
        ascii.as_str(),
        "hi" | "hii"
            | "hello"
            | "hey"
            | "yo"
            | "thanks"
            | "thank you"
            | "thx"
            | "ping"
            | "ok"
            | "okay"
    ) || matches!(
        t,
        "你好" | "您好" | "嗨" | "哈喽" | "在吗" | "谢谢" | "感谢" | "早上好" | "晚上好" | "午安"
    )
}

fn has_work_signal(s: &str) -> bool {
    const MARKERS: &[&str] = &[
        "实现",
        "修复",
        "重构",
        "审查",
        "排查",
        "调查",
        "改写",
        "编写",
        "开发",
        "编译",
        "跑通",
        "补齐",
        "补上",
        "改成",
        "落地",
        "扇出",
        "工作流",
        "并行",
        "分阶段",
        "多路",
        "implement",
        "refactor",
        "investigate",
        "workflow",
        "parallel",
        "fan-out",
        "fanout",
        "fix the",
        "fix this",
        "build the",
        "review the",
        "debug",
    ];
    let ascii = s.to_ascii_lowercase();
    MARKERS.iter().any(|m| {
        if m.is_ascii() {
            ascii.contains(m)
        } else {
            s.contains(m)
        }
    })
}

fn looks_like_file_task(s: &str) -> bool {
    s.contains("README")
        || s.contains(".rs")
        || s.contains(".toml")
        || s.contains(".md")
        || s.contains(".py")
        || s.contains("Cargo.toml")
        || s.contains('/')
}

fn looks_multi_step(s: &str) -> bool {
    let ascii = s.to_ascii_lowercase();
    s.contains('；')
        || s.contains("然后")
        || s.contains("并且")
        || s.contains("，并")
        || s.contains("同时")
        || s.contains("接着")
        || s.contains("再汇总")
        || s.contains("分头")
        || ascii.contains(" then ")
        || ascii.contains(" and then ")
        || ascii.contains("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_are_recognized_in_the_documented_spellings() {
        for s in [
            "ultracode",
            "ULTRACODE: 开工",
            "请用 ultra-code 做",
            "/ultracode 实现 x",
            "开启编排模式",
            "超级编排：拆开做",
        ] {
            assert!(has_orchestration_keyword(s), "{s}");
        }
        assert!(!has_orchestration_keyword("普通地改一行"));
        assert!(!has_orchestration_keyword("ultra violet"));
    }

    #[test]
    fn the_flag_treats_ultracode_as_on() {
        for s in [
            "1",
            "true",
            "ON",
            "yes",
            "ultracode",
            "Ultra",
            " ULTRACODE ",
        ] {
            assert!(parse_orchestrate_flag(s), "{s}");
        }
        for s in ["0", "false", "off", "no", "", "maybe"] {
            assert!(!parse_orchestrate_flag(s), "{s}");
        }
    }

    #[test]
    fn greetings_and_one_shot_questions_stay_chat() {
        for s in ["你好", "hi", "谢谢", "2+2 等于几？", "在吗"] {
            assert_eq!(classify_task(s), TaskKind::Chat, "{s}");
        }
    }

    #[test]
    fn a_bare_ultracode_token_is_not_a_task() {
        assert_eq!(classify_task("ultracode"), TaskKind::Chat);
        assert_eq!(classify_task("ultracode 你好"), TaskKind::Chat);
        assert_eq!(classify_task("/ultracode"), TaskKind::Chat);
    }

    #[test]
    fn a_small_single_action_is_not_worth_splitting() {
        assert_eq!(classify_task("读一下 README 的第一段"), TaskKind::Small);
        assert_eq!(
            classify_task("Cargo.toml 里 workspace members 有几个"),
            TaskKind::Small
        );
    }

    #[test]
    fn a_real_engineering_task_is_substantial() {
        assert_eq!(
            classify_task("把 mem-probe 的硬顶改成 1GB，并补上 ultracode 编排开关"),
            TaskKind::Substantial
        );
        assert_eq!(
            classify_task("同时调查 A 模块和 B 模块，再汇总差异"),
            TaskKind::Substantial
        );
        assert_eq!(
            classify_task("实现一个工作流编排器，阶段内并发、阶段之间屏障"),
            TaskKind::Substantial
        );
        assert_eq!(
            classify_task("ultracode: 实现工作流编排并修好续跑"),
            TaskKind::Substantial
        );
        assert_eq!(
            classify_task("implement a workflow orchestrator with phase barriers"),
            TaskKind::Substantial
        );
        assert_eq!(
            classify_task("investigate A and B in parallel, then summarize"),
            TaskKind::Substantial
        );
    }

    #[test]
    fn english_chat_and_small_jobs_are_not_split() {
        assert_eq!(classify_task("hello"), TaskKind::Chat);
        assert_eq!(classify_task("what is 2+2?"), TaskKind::Chat);
        assert_eq!(
            classify_task("read the first paragraph of README"),
            TaskKind::Small
        );
    }

    #[test]
    fn a_long_brief_without_verbs_is_still_substantial() {
        let long = "Please follow the existing session, compact, cache, swarm, and modu \
                    paths in this repo, and make long-running work resume from on-disk \
                    state after an interrupt instead of redoing stages that already spent \
                    tokens, and finish that whole job in one pass without leaving gaps.";
        assert!(long.chars().count() > 160);
        assert_eq!(classify_task(long), TaskKind::Substantial);
    }

    #[test]
    fn a_frozen_system_hint_never_re_injects() {
        assert!(!should_inject_turn_hint(
            "实现一个编排器并补测试",
            true,
            true
        ));
        assert!(!should_inject_turn_hint("ultracode: 实现 x", true, false));
    }

    #[test]
    fn a_keyword_on_a_real_task_injects_when_the_system_hint_is_off() {
        assert!(should_inject_turn_hint(
            "ultracode: 实现工作流编排并修好续跑",
            false,
            false
        ));
    }

    #[test]
    fn a_keyword_on_chat_does_not_inject() {
        assert!(!should_inject_turn_hint("ultracode 你好", false, false));
    }

    #[test]
    fn an_override_only_injects_substantial_tasks() {
        assert!(should_inject_turn_hint(
            "同时调查缓存抖动和槽位泄漏，再汇总",
            false,
            true
        ));
        assert!(!should_inject_turn_hint("你好", false, true));
        assert!(!should_inject_turn_hint(
            "读一下 README 的第一段",
            false,
            true
        ));
    }

    #[test]
    fn neither_flag_nor_keyword_means_no_injection() {
        assert!(!should_inject_turn_hint(
            "实现一个编排器并补测试",
            false,
            false
        ));
    }
}
