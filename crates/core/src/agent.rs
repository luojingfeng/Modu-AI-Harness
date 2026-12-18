//! Agent main-loop state machine.
//!
//! # Why split the state machine from the event loop
//!
//! "When to call the model, when to run tools, when to stop" is pure logic;
//! actually doing those things needs the network, processes, and the filesystem.
//! Extracting the former means the loop's **termination** can be exhaustively
//! tested — and that is the agent's most dangerous failure mode:
//! model and tools trigger each other with nobody calling stop, burning money
//! until someone notices.
//!
//! This module only answers "what next"; [`LoopAction`] is the instruction to the driver.

use crate::tool::ToolCall;

/// Why the loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Model gave a final answer; no pending tools.
    Completed,
    /// Hit the iteration cap — usually the model is stuck in a tool-call loop.
    MaxIterations,
    /// User interrupt.
    Interrupted,
    /// Stopped on error.
    Failed,
}

/// Current loop state.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum LoopState {
    /// Idle, waiting for user input.
    #[default]
    Idle,
    /// Model request in flight, waiting for the response.
    AwaitingModel,
    /// Model asked to run tools; waiting for them to finish.
    ExecutingTools { pending: Vec<ToolCall> },
    /// Terminated. Irreversible for late events of the drive that stopped;
    /// a new [`LoopEvent::UserMessage`] still starts a fresh one (see `apply`).
    Terminated { reason: StopReason },
}

/// Action the driver should take.
#[derive(Debug, Clone, PartialEq)]
pub enum LoopAction {
    /// Call the model.
    CallModel,
    /// Execute these tool calls.
    ExecuteTools(Vec<ToolCall>),
    /// Loop ended.
    Finish(StopReason),
    /// Nothing to do (e.g. an event arrived after termination).
    None,
}

/// External event.
#[derive(Debug, Clone, PartialEq)]
pub enum LoopEvent {
    /// User submitted a message.
    UserMessage,
    /// Model response finished; empty `tool_calls` means this is the final answer.
    ModelResponse { tool_calls: Vec<ToolCall> },
    /// All tools requested in the previous step have finished.
    ToolsCompleted,
    /// User interrupt.
    Interrupt,
    /// Unrecoverable error.
    Failed,
}

/// Runtime limits for the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LoopLimits {
    /// Max model calls allowed inside one user request. `None` — the default —
    /// is **no cap**: long agentic work runs until the model stops asking for
    /// tools, or the user interrupts.
    ///
    /// A cap is still available (`MODU_MAX_ROUNDS` in the CLI) because a model
    /// looping on a broken tool with nobody calling stop is the agent's classic
    /// runaway. It is off by default: a cap firing mid-task used to leave the
    /// work half-done, which costs more than the runaway it prevents.
    pub max_iterations: Option<u32>,
}

/// Counters accumulated across events.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoopCounters {
    /// Model calls inside the current user request.
    pub iterations: u32,
    /// Session-total tool calls, for stats and display.
    pub total_tool_calls: u32,
}

/// State machine.
#[derive(Debug, Clone, Default)]
pub struct AgentLoop {
    state: LoopState,
    limits: LoopLimits,
    counters: LoopCounters,
}

impl AgentLoop {
    pub fn new(limits: LoopLimits) -> Self {
        Self {
            state: LoopState::Idle,
            limits,
            counters: LoopCounters::default(),
        }
    }

    pub fn state(&self) -> &LoopState {
        &self.state
    }

    pub fn counters(&self) -> LoopCounters {
        self.counters
    }

    /// The limits this loop runs under.
    ///
    /// Read so a caller reporting a stop can name the actual cap instead of
    /// hard-coding the default — the message and the behaviour then cannot drift.
    pub fn limits(&self) -> LoopLimits {
        self.limits
    }

    pub fn is_terminated(&self) -> bool {
        matches!(self.state, LoopState::Terminated { .. })
    }

    /// Apply an event and return the action the driver should take.
    ///
    /// Terminal state is irreversible for the events that **belong to the drive
    /// that stopped**: once `Terminated`, a late [`LoopEvent::ModelResponse`] or
    /// [`LoopEvent::ToolsCompleted`] returns [`LoopAction::None`]. That way a model
    /// response still in flight when the loop was interrupted cannot revive it.
    ///
    /// A [`LoopEvent::UserMessage`] is **not** one of those events. It is a new
    /// request from the person, so it always takes: the iteration cap is a pause
    /// in one request's automatic looping, not a death sentence for the session.
    /// Treating it as a late event is how a capped drive swallowed every later
    /// message — the driver returned an empty success, the front end printed a
    /// 0.0s turn, and the session sat there looking idle forever (未运行) with
    /// nothing said about why (see `drive_inner`).
    pub fn apply(&mut self, event: LoopEvent) -> LoopAction {
        // Before the terminal guard, for the reason above.
        if matches!(event, LoopEvent::UserMessage) {
            // A new user request resets the iteration budget — the cap
            // bounds the automatic loop *inside one request*, not session size.
            self.counters.iterations = 1;
            self.state = LoopState::AwaitingModel;
            return LoopAction::CallModel;
        }

        if self.is_terminated() {
            return LoopAction::None;
        }

        match event {
            LoopEvent::Interrupt => self.terminate(StopReason::Interrupted),
            LoopEvent::Failed => self.terminate(StopReason::Failed),

            // Handled above, before the terminal guard.
            LoopEvent::UserMessage => unreachable!("UserMessage is matched before the guard"),

            LoopEvent::ModelResponse { tool_calls } => {
                if tool_calls.is_empty() {
                    // Final answer: this request is done; go idle for the next user message.
                    self.state = LoopState::Idle;
                    LoopAction::Finish(StopReason::Completed)
                } else {
                    self.counters.total_tool_calls += tool_calls.len() as u32;
                    self.state = LoopState::ExecutingTools {
                        pending: tool_calls.clone(),
                    };
                    LoopAction::ExecuteTools(tool_calls)
                }
            }

            LoopEvent::ToolsCompleted => {
                if self
                    .limits
                    .max_iterations
                    .is_some_and(|max| self.counters.iterations >= max)
                {
                    return self.terminate(StopReason::MaxIterations);
                }
                self.counters.iterations += 1;
                self.state = LoopState::AwaitingModel;
                LoopAction::CallModel
            }
        }
    }

    fn terminate(&mut self, reason: StopReason) -> LoopAction {
        self.state = LoopState::Terminated { reason };
        LoopAction::Finish(reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: Arc::from(id),
            name: Arc::from("read"),
            arguments: Arc::from("{}"),
        }
    }

    #[test]
    fn starts_idle() {
        let l = AgentLoop::default();
        assert_eq!(*l.state(), LoopState::Idle);
        assert!(!l.is_terminated());
    }

    #[test]
    fn user_message_triggers_a_model_call() {
        let mut l = AgentLoop::default();
        assert_eq!(l.apply(LoopEvent::UserMessage), LoopAction::CallModel);
        assert_eq!(*l.state(), LoopState::AwaitingModel);
        assert_eq!(l.counters().iterations, 1);
    }

    #[test]
    fn plain_answer_ends_the_turn_and_returns_to_idle() {
        let mut l = AgentLoop::default();
        l.apply(LoopEvent::UserMessage);
        let action = l.apply(LoopEvent::ModelResponse { tool_calls: vec![] });
        assert_eq!(action, LoopAction::Finish(StopReason::Completed));
        // Back to Idle, not Terminated — the session still takes the next utterance.
        assert_eq!(*l.state(), LoopState::Idle);
        assert!(!l.is_terminated());
    }

    #[test]
    fn tool_calls_are_dispatched_then_loop_back_to_the_model() {
        let mut l = AgentLoop::default();
        l.apply(LoopEvent::UserMessage);

        let calls = vec![call("c1"), call("c2")];
        assert_eq!(
            l.apply(LoopEvent::ModelResponse {
                tool_calls: calls.clone()
            }),
            LoopAction::ExecuteTools(calls.clone())
        );
        assert_eq!(*l.state(), LoopState::ExecutingTools { pending: calls });
        assert_eq!(l.counters().total_tool_calls, 2);

        // After tools finish, call the model again to feed the results back.
        assert_eq!(l.apply(LoopEvent::ToolsCompleted), LoopAction::CallModel);
        assert_eq!(l.counters().iterations, 2);
    }

    #[test]
    fn runaway_tool_loop_is_stopped_at_the_limit() {
        // The important test: when model and tools trigger each other and never
        // give a final answer, someone must stop it.
        let mut l = AgentLoop::new(LoopLimits {
            max_iterations: Some(5),
        });
        l.apply(LoopEvent::UserMessage);

        let mut model_calls = 1; // UserMessage already triggered one
        loop {
            let action = l.apply(LoopEvent::ModelResponse {
                tool_calls: vec![call("c")],
            });
            assert!(matches!(action, LoopAction::ExecuteTools(_)));

            match l.apply(LoopEvent::ToolsCompleted) {
                LoopAction::CallModel => {
                    model_calls += 1;
                    assert!(
                        model_calls <= 5,
                        "still calling the model after exceeding the iteration cap"
                    );
                }
                LoopAction::Finish(reason) => {
                    assert_eq!(reason, StopReason::MaxIterations);
                    break;
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }

        assert!(l.is_terminated());
        assert_eq!(
            *l.state(),
            LoopState::Terminated {
                reason: StopReason::MaxIterations
            }
        );
    }

    #[test]
    fn new_user_message_resets_the_iteration_budget() {
        // The cap bounds the automatic loop inside one request, not session size.
        // Otherwise a long conversation would mysteriously stop working after tens of turns.
        let mut l = AgentLoop::new(LoopLimits {
            max_iterations: Some(3),
        });
        l.apply(LoopEvent::UserMessage);
        for _ in 0..2 {
            l.apply(LoopEvent::ModelResponse {
                tool_calls: vec![call("c")],
            });
            l.apply(LoopEvent::ToolsCompleted);
        }
        assert_eq!(l.counters().iterations, 3);

        // Another user message → budget resets
        assert_eq!(l.apply(LoopEvent::UserMessage), LoopAction::CallModel);
        assert_eq!(l.counters().iterations, 1);
    }

    #[test]
    fn interrupt_terminates_from_any_live_state() {
        for prep in [
            vec![],
            vec![LoopEvent::UserMessage],
            vec![
                LoopEvent::UserMessage,
                LoopEvent::ModelResponse {
                    tool_calls: vec![call("c")],
                },
            ],
        ] {
            let mut l = AgentLoop::default();
            for e in prep {
                l.apply(e);
            }
            assert_eq!(
                l.apply(LoopEvent::Interrupt),
                LoopAction::Finish(StopReason::Interrupted)
            );
            assert!(l.is_terminated());
        }
    }

    #[test]
    fn failure_terminates_the_loop() {
        let mut l = AgentLoop::default();
        assert_eq!(
            l.apply(LoopEvent::Failed),
            LoopAction::Finish(StopReason::Failed)
        );
        assert!(l.is_terminated());
    }

    #[test]
    fn terminated_loop_ignores_late_events() {
        // Race guard: after interrupt, an in-flight model response must not revive the loop.
        let mut l = AgentLoop::default();
        l.apply(LoopEvent::UserMessage);
        l.apply(LoopEvent::Interrupt);

        assert_eq!(
            l.apply(LoopEvent::ModelResponse {
                tool_calls: vec![call("c")]
            }),
            LoopAction::None
        );
        assert_eq!(l.apply(LoopEvent::ToolsCompleted), LoopAction::None);
        assert_eq!(
            *l.state(),
            LoopState::Terminated {
                reason: StopReason::Interrupted
            }
        );
        // Counters must not be rewritten by late events
        assert_eq!(l.counters().iterations, 1);
    }

    #[test]
    fn the_default_loop_has_no_round_cap() {
        // 默认不设上限：一次请求跑到模型不再要工具为止，只有用户打断能提前结束。
        // 上限只在显式配置时存在（`MODU_MAX_ROUNDS`），因为「跑到一半被砍」的代价
        // 比它挡住的失控更高。
        let mut l = AgentLoop::default();
        assert_eq!(l.limits().max_iterations, None);

        l.apply(LoopEvent::UserMessage);
        for round in 0..10_000 {
            assert!(
                matches!(
                    l.apply(LoopEvent::ModelResponse {
                        tool_calls: vec![call("c")]
                    }),
                    LoopAction::ExecuteTools(_)
                ),
                "round {round} stopped dispatching tools"
            );
            assert_eq!(
                l.apply(LoopEvent::ToolsCompleted),
                LoopAction::CallModel,
                "round {round} stopped calling the model"
            );
        }
        assert!(!l.is_terminated());
        assert_eq!(l.counters().total_tool_calls, 10_000);
    }

    #[test]
    fn a_message_after_the_iteration_cap_still_starts_a_new_drive() {
        // 撞上限之后的会话不许变成哑巴。上限是**一次请求内**自动循环的保险丝，
        // 人再说一句话就是新的一次请求：必须有动作、有预算，否则前端拿到的是一次
        // 「成功的空回合」，屏幕上只剩 `0.0s`，会话看起来永远停着（未运行）。
        let mut l = AgentLoop::new(LoopLimits {
            max_iterations: Some(1),
        });
        l.apply(LoopEvent::UserMessage);
        l.apply(LoopEvent::ModelResponse {
            tool_calls: vec![call("c")],
        });
        assert_eq!(
            l.apply(LoopEvent::ToolsCompleted),
            LoopAction::Finish(StopReason::MaxIterations)
        );
        assert!(l.is_terminated());

        assert_eq!(l.apply(LoopEvent::UserMessage), LoopAction::CallModel);
        assert_eq!(*l.state(), LoopState::AwaitingModel);
        // Fresh budget: the cap bounds one request, not the session's total rounds.
        assert_eq!(l.counters().iterations, 1);
        // Tool accounting stays cumulative — it is the session's cost, not this request's.
        assert_eq!(l.counters().total_tool_calls, 1);
    }

    #[test]
    fn total_tool_calls_accumulate_across_user_turns() {
        let mut l = AgentLoop::default();
        l.apply(LoopEvent::UserMessage);
        l.apply(LoopEvent::ModelResponse {
            tool_calls: vec![call("a"), call("b")],
        });
        l.apply(LoopEvent::ToolsCompleted);
        l.apply(LoopEvent::ModelResponse { tool_calls: vec![] });

        l.apply(LoopEvent::UserMessage);
        l.apply(LoopEvent::ModelResponse {
            tool_calls: vec![call("c")],
        });

        // Cumulative stats persist across user turns for cost accounting
        assert_eq!(l.counters().total_tool_calls, 3);
        // Iteration count resets on a new request
        assert_eq!(l.counters().iterations, 1);
    }

    #[test]
    fn limit_of_one_allows_exactly_one_model_call_per_request() {
        let mut l = AgentLoop::new(LoopLimits {
            max_iterations: Some(1),
        });
        l.apply(LoopEvent::UserMessage);
        // After the first tool round, another model call is already over the cap → stop.
        l.apply(LoopEvent::ModelResponse {
            tool_calls: vec![call("c")],
        });
        assert_eq!(
            l.apply(LoopEvent::ToolsCompleted),
            LoopAction::Finish(StopReason::MaxIterations)
        );
    }
}
