//! Compact live telemetry panels using the same events as the terminal client.
use super::*;
use modu_app::status::{AgentState, duration_label, timestamp_label};

impl Desktop {
    pub(super) fn status_bar_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = &self.sessions[self.active];
        let activity = &s.activity;
        let done = s
            .plan
            .iter()
            .filter(|item| item.status == PlanItemStatus::Completed)
            .count();
        let running = activity
            .agents
            .iter()
            .filter(|agent| agent.state == AgentState::Running)
            .count();
        super::ui::chrome_footer(cx)
            .px_5()
            .gap_4()
            .text_size(px(11.))
            .text_color(cx.theme().muted_foreground)
            .child(
                div()
                    .text_color(cx.theme().foreground)
                    .child(s.phase.clone()),
            )
            .child(
                Button::new("status-todo")
                    .ghost()
                    .small()
                    .accessibility_label(format!("TODO {done}/{}", s.plan.len()))
                    // Button 的内容层自行指定字号，必须在文字子元素覆盖。
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::NORMAL)
                            .child(format!("TODO {done}/{}", s.plan.len())),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.details = true;
                        this.detail_tab = 0;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("status-agents")
                    .ghost()
                    .small()
                    .accessibility_label(format!("Agents {running}/{}", activity.agents.len()))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::NORMAL)
                            .child(format!("Agents {running}/{}", activity.agents.len())),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.details = true;
                        this.detail_tab = 3;
                        cx.notify();
                    })),
            )
            .when(activity.started_at_ms.is_some(), |el| {
                el.child(format!("用时 {}", duration_label(activity.elapsed())))
            })
            .when_some(activity.started_at_ms, |el, ms| {
                el.child(format!("开始 {}", timestamp_label(ms)))
            })
            .when_some(activity.finished_at_ms, |el, ms| {
                el.child(format!("结束 {}", timestamp_label(ms)))
            })
            .when_some(activity.usage, |el, usage| {
                el.child(format!(
                    "本轮输入 {} / 输出 {} tokens",
                    usage.prompt_tokens, usage.completion_tokens
                ))
            })
            .when_some(activity.context, |el, (used, window)| {
                el.child(format!("上下文 {used} / {window}"))
            })
            .when_some(activity.goal.as_ref(), |el, goal| {
                el.child(
                    div()
                        .max_w(px(320.))
                        .truncate()
                        .child(format!("目标：{goal}")),
                )
            })
            .child(
                div()
                    .ml_auto()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(format!("App v{}", env!("CARGO_PKG_VERSION")))
                    .child(match self.harness_version.as_deref() {
                        Some(version) => format!("Harness v{version}"),
                        None => "Harness 未知".to_string(),
                    }),
            )
            .into_any_element()
    }

    pub(super) fn todo_status_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = &self.sessions[self.active];
        let done = s
            .plan
            .iter()
            .filter(|item| item.status == PlanItemStatus::Completed)
            .count();
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(12.))
                            .child(format!("TODO LIST  {done}/{}", s.plan.len())),
                    )
                    .when(!s.busy && !s.plan.is_empty() && done < s.plan.len(), |el| {
                        el.child(
                            div()
                                .text_size(px(11.))
                                .text_color(cx.theme().warning)
                                .child("回合已结束 · 计划尚未完成"),
                        )
                    }),
            )
            .when(s.plan.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(12.))
                        .text_color(cx.theme().muted_foreground)
                        .child("暂无服务端计划；创建后将在这里更新。"),
                )
            })
            .child(
                div()
                    .id("todo-status-scroll")
                    .max_h(px(180.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(s.plan.iter().map(|item| {
                        let label = match item.status {
                            PlanItemStatus::Completed => "已完成",
                            PlanItemStatus::InProgress => "进行中",
                            PlanItemStatus::Pending => "待办",
                        };
                        div()
                            .flex()
                            .items_start()
                            .gap_3()
                            .text_size(px(12.))
                            .child(
                                div()
                                    .w(px(42.))
                                    .flex_shrink_0()
                                    .text_color(if item.status == PlanItemStatus::InProgress {
                                        cx.theme().foreground
                                    } else {
                                        cx.theme().muted_foreground
                                    })
                                    .child(label),
                            )
                            .child(div().flex_1().min_w_0().child(item.step.clone()))
                    })),
            )
            .into_any_element()
    }

    pub(super) fn agent_status_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = &self.sessions[self.active];
        let activity = &s.activity;
        let running = activity
            .agents
            .iter()
            .filter(|agent| agent.state == AgentState::Running)
            .count();
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(12.))
                    .child(format!(
                        "SUBAGENTS  {running} 运行中 / {} 已记录",
                        activity.agents.len()
                    )),
            )
            .when_some(activity.swarm, |el, (concurrent, total, depth)| {
                el.child(
                    div()
                        .text_size(px(11.))
                        .text_color(cx.theme().muted_foreground)
                        .child(format!(
                            "服务端配额：并发 {concurrent} · 总量 {total} · 深度 {depth}"
                        )),
                )
            })
            .when(activity.agents.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(12.))
                        .text_color(cx.theme().muted_foreground)
                        .child("本窗口尚未收到子代理状态。"),
                )
            })
            .when(activity.overflowed, |el| {
                el.child(
                    div()
                        .text_size(px(11.))
                        .text_color(cx.theme().warning)
                        .child("仅保留最多 64 个子代理状态；较早记录可能已省略。"),
                )
            })
            .child(
                div()
                    .id("agent-status-scroll")
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(activity.agents.iter().map(|agent| {
                        div()
                            .pl(px(agent.depth.saturating_sub(1).min(4) as f32 * 10.))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .text_size(px(12.))
                                    .child(
                                        div()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(format!("子代理 #{}", agent.id)),
                                    )
                                    .child(
                                        div()
                                            .text_color(match agent.state {
                                                AgentState::Failed => cx.theme().danger,
                                                AgentState::Unknown => cx.theme().warning,
                                                _ => cx.theme().muted_foreground,
                                            })
                                            .child(agent.state.label()),
                                    )
                                    .child(div().text_color(cx.theme().muted_foreground).child(
                                        format!(
                                            "{} · {} tokens",
                                            duration_label(agent.elapsed()),
                                            agent.tokens
                                        ),
                                    ))
                                    .when_some(agent.parent, |el, id| {
                                        el.child(
                                            div()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(format!("父代理 #{id}")),
                                        )
                                    }),
                            )
                            .when(!agent.topic.is_empty(), |el| {
                                el.child(div().text_size(px(12.)).child(agent.topic.clone()))
                            })
                            .when(!agent.last_activity.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(cx.theme().muted_foreground)
                                        .truncate()
                                        .child(agent.last_activity.clone()),
                                )
                            })
                    })),
            )
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(cx.theme().muted_foreground)
                    .child("状态来自 harness 实时流；计时从本窗口收到事件开始。"),
            )
            .into_any_element()
    }
}
