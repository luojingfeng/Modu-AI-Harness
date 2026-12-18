//! Event loop and rendering.
//!
//! # Redraw strategy
//!
//! During streaming, tokens can arrive hundreds of times per second. Redrawing
//! the screen on every token wastes CPU and makes the terminal flicker. Here
//! we **coalesce within a frame**: block for the first event, then drain every
//! already-ready message, and redraw once.
//!
//! When idle the loop blocks on `select!` and burns no CPU — no fixed-rate
//! polling.

use std::path::PathBuf;

use std::time::{Duration, Instant};

use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEventKind,
    KeyModifiers, MouseButton, MouseEventKind,
};
use futures::StreamExt;

use modu_protocol::{ApprovalChoice, Event as ModuEvent, Op, RoleView};

use crate::app::{App, TabState};
use crate::client::ModuHandle;
use crate::clipboard;
use crate::pool_setup::{self, PoolSetupAction, PoolSetupForm};
use crate::settings::{TranscriptMode, UiSettings};
use crate::setup::{self, SetupAction, SetupForm};
use crate::todo::TodoStatus;
use crate::ui::{self, Chrome, Focus, Overlay, PickAction, PickItem, Picker, model_label};
use modu_protocol::Effort;

/// The approval keys, said **once** for the whole program.
///
/// It was written out in three places — the shortcut bar, the transcript line
/// and the key handler — and they disagreed: the bar promised `1 / enter` while
/// the handler matched only `y`. A blocking prompt whose instructions are wrong
/// is worse than one with none, because the interface looks like it is working
/// while the session waits forever.
pub(crate) const APPROVAL_KEYS: &str =
    "↑↓ / Tab select · enter confirm · y / 1 once · a scope · n / esc deny · PgUp/PgDn scroll";

/// What the TUI asks its launcher to do after the terminal has been restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunAction {
    Exit,
    Reboot { id: String },
}

/// Which decision a key means while an approval is pending, if any.
///
/// A function rather than a `match` inside the key handler so it can be tested:
/// this is where a blocking prompt went wrong. The shortcut bar advertised
/// `1 / enter` while the handler matched only `y`, so following the on-screen
/// instruction did nothing at all and the session waited forever — with the
/// interface looking perfectly healthy, which is the worst way for a blocking
/// prompt to fail.
fn approval_choice(code: KeyCode) -> Option<ApprovalChoice> {
    match code {
        KeyCode::Char('y') | KeyCode::Char('1') | KeyCode::Enter => Some(ApprovalChoice::Once),
        KeyCode::Char('a') | KeyCode::Char('2') => Some(ApprovalChoice::Always),
        KeyCode::Char('n') | KeyCode::Char('3') | KeyCode::Esc => Some(ApprovalChoice::Deny),
        _ => None,
    }
}

/// Start the TUI and connect to the given modu.
pub async fn run(socket: PathBuf, cwd: String, model: String) -> std::io::Result<RunAction> {
    run_with_resume(socket, cwd, model, None).await
}

/// Start the TUI and optionally resume the exact persistent log after startup.
/// What to do once the first session exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupResume {
    /// Restore this saved conversation into it (`modu resume <id>`, `--continue`).
    Session(String),
    /// Open the saved-conversation picker (`modu resume`).
    Pick,
}

pub async fn run_with_resume(
    socket: PathBuf,
    cwd: String,
    model: String,
    resume_id: Option<String>,
) -> std::io::Result<RunAction> {
    let mut client = ModuHandle::connect(&socket).await.map_err(|e| {
        // A version mismatch is a server that is running — telling the user
        // to start one would send them the wrong way.
        let hint = if e.kind() == std::io::ErrorKind::InvalidData {
            ""
        } else {
            "\nrun `modu-server serve` first"
        };
        std::io::Error::new(
            e.kind(),
            format!(
                "cannot connect to modu-server ({}): {e}{hint}",
                socket.display()
            ),
        )
    })?;

    let shutdown = TerminalShutdown::new()?;
    // ratatui::init does not touch bracketed paste. `init_terminal` turns it
    // on explicitly, so the terminal wraps a whole paste as **one** Paste
    // event; otherwise a long paste becomes hundreds of key events, each
    // triggering a full-screen redraw. `set_terminal_modes` 同一处还推键盘
    // 协议，理由见它自己的注释。
    let mut terminal = init_terminal();
    // Restore the terminal on both normal exit and panic, otherwise a garbled
    // screen is left behind
    let _guard = TerminalGuard;

    let result = shutdown
        .run(event_loop(
            &mut terminal,
            &mut client,
            cwd,
            model,
            resume_id.map(StartupResume::Session),
            None,
        ))
        .await;
    drop(_guard);
    result
}

/// Same TUI, but the other end of the bus is an in-process Agent (`modu` default).
pub async fn run_handle(
    client: ModuHandle,
    cwd: String,
    model: String,
) -> std::io::Result<RunAction> {
    run_handle_with_resume(client, cwd, model, None).await
}

/// Same TUI, but the other end of the bus is an in-process Agent (`modu` default).
pub async fn run_handle_with_resume(
    mut client: ModuHandle,
    cwd: String,
    model: String,
    resume_id: Option<String>,
) -> std::io::Result<RunAction> {
    let shutdown = TerminalShutdown::new()?;
    let mut terminal = init_terminal();
    let _guard = TerminalGuard;
    let result = shutdown
        .run(event_loop(
            &mut terminal,
            &mut client,
            cwd,
            model,
            resume_id.map(StartupResume::Session),
            None,
        ))
        .await;
    drop(_guard);
    result
}

/// Whether the render loop must wake on its own timer.
///
/// The loop otherwise blocks with no deadline, which is what keeps it at zero
/// CPU when idle. Anything that changes **without an event** has to be listed
/// here or it stops changing: the activity bar's stopwatch, and the toast,
/// whose expiry is only checked in the loop body.
///
/// The toast was the live bug — with no tick while idle, a 3-second notice
/// stayed on screen until the next keypress, sitting on top of the transcript
/// it was covering. Measured in tmux: still there after 6 seconds.
fn needs_tick(app: &App, chrome: &Chrome) -> bool {
    // 子代理即使没有新输出，也需要定时刷新呼吸圆点与耗时。
    app.any_active() || has_running_agents(app) || chrome.toast.is_some()
}

/// 可见子代理运行时保持圆点动画刷新。
fn has_running_agents(app: &App) -> bool {
    app.subagent_tree()
        .iter()
        .any(|row| row.agent.status == crate::subagent::SubagentStatus::Running)
}

/// How often the clock-driven parts are redrawn.
///
/// A running turn gets the faster tick because its spinner has six frames.
fn tick_interval(app: &App, chrome: &Chrome) -> Duration {
    if app.any_active() || has_running_agents(app) || chrome.toast.is_some() {
        Duration::from_millis(100)
    } else {
        Duration::from_millis(200)
    }
}

/// 重连的退避：0.5s、1s、2s、4s、8s、16s，之后每 30s 试一次。
///
/// 前几次必须**快**：本机 unix socket 上的 server 重启是秒级的事，用户按完
/// `modu-server serve` 就希望它自己接上，而不是等半分钟。封顶 30s 是给"server
/// 一时半会儿起不来"的情况留的余地——继续重试，但别把日志/屏幕刷满。
fn reconnect_delay(attempt: u32) -> Duration {
    const BASE_MS: u64 = 500;
    const CAP: Duration = Duration::from_secs(30);
    let ms = BASE_MS.saturating_mul(1u64 << attempt.min(6));
    Duration::from_millis(ms).min(CAP)
}

/// 重连之后，每个标签页要补发什么。
///
/// 两件：**重新订阅**（订阅是跟着连接走的，新连接没订阅就收不到任何事件，会话在屏幕上
/// 会像冻住一样）和**重取历史**（断开期间服务端可能跑完了一整个回合）。
///
/// 计划**不在这里发**：`Window` 处理器本来就会在历史回来之后取一次计划
/// （见 `apply_modu_event` 里 `ModuEvent::Window` 的注释），重连这条路走的是同一个
/// 处理器，多发一次只是重复请求。
///
/// 会话没活下来（server 重启会丢掉所有内存里的会话）时，`Subscribe` 会换来一条
/// `session N does not exist`——那一条由 `ModuEvent::Error` 如实显示，并说明下一步。
fn reattach_ops(app: &App) -> Vec<Op> {
    let mut ops = Vec::new();
    for session in app.tabs_in_order() {
        ops.push(Op::Subscribe { session });
        ops.push(Op::GetWindow {
            session,
            from: 0,
            len: 5000,
        });
    }
    ops
}

/// 重连后那份转录是重取的：断线期间服务端照推、推不出去的字节就没了。
///
/// 这句话必须出现——用户记得自己看到过"跑了半句"，重连后那半句不在，
/// 不解释就等于"它悄悄丢了我的东西"。收在 100 列以内，免得在 110 宽的窗口里折行。
const RECONNECTED_REFETCH_NOTE: &str =
    "[/reconnected — transcript refetched; output streamed while offline was not delivered]";

/// 重连成功之后要做的两件事，合成一个函数：**先清空**，再给出重新订阅的请求。
///
/// 顺序不能反——`GetWindow` 是**追加**语义，请求发出去之后历史就往转录后面接，
/// 那时候再清就是把刚取回来的东西擦掉。合在一起是为了让"清空"这件事跟着
/// 请求一起被测试钉住：分成两个函数、调用点漏掉一个，屏幕上是整段对话重复
/// 一遍（不会报错，只会看着像见鬼了）。
fn on_reconnected(app: &mut App) -> Vec<Op> {
    clear_tabs_for_reattach(app);
    app.mark_reattach_pending();
    reattach_ops(app)
}

/// 重连成功、发重新订阅的请求**之前**：把每个标签页的转录清空（草稿留着）。
///
/// `GetWindow` 是**追加**语义——历史回来就往转录后面接。断开时屏幕上已经有的那些
/// 内容还在（我们没退），不清空就会把整段历史再写一遍：一份一模一样的对话。
/// 草稿是用户敲的、跟后端无关，清转录不能顺手把它抹掉（与 `SessionResumed` 同一套）。
fn clear_tabs_for_reattach(app: &mut App) {
    for session in app.tabs_in_order() {
        let draft = app
            .tab_for_mut(session)
            .map(|t| t.pane_mut().take_input())
            .unwrap_or_default();
        app.reset_tab(session);
        if let Some(pane) = app.pane_for(session) {
            pane.insert_str(&draft);
        }
    }
}

/// 断开之后的重连状态（在主循环里推进，不另开任务）。
struct Reconnecting {
    attempt: u32,
    next_at: std::time::Instant,
}

impl Reconnecting {
    fn start() -> Self {
        Self {
            attempt: 0,
            next_at: std::time::Instant::now(),
        }
    }

    /// 一次尝试失败之后：排下一次。
    fn failed(&mut self) {
        self.attempt += 1;
        self.next_at = std::time::Instant::now() + reconnect_delay(self.attempt);
    }
}

/// 进入全屏之前要打开的终端开关，以及它们的逆操作。
///
/// 写成一对函数而不是在 `run`/`run_handle`/`Drop` 三处各列一遍：这三个地方迟早会
/// 漂移，而少关一个开关的症状很难查——上一次漏掉 `DECSET 2004` 的表现是**下一个**
/// 程序收到莫名其妙的粘贴标记。
///
/// 键盘协议（kitty）是这里唯一一个"推了才有"的开关：不推，`Ctrl+Enter` 与
/// Enter 在终端眼里就是同一个字节，前端再怎么绑都收不到。**不先问终端支不支持**：
/// Orca 的终端对 `CSI ? u` 回答"一个标志位都不支持"（实测 `CSI ? 0 u`），但它
/// 照样按应用推上去的标志位来编码按键——先问再推会把这条唯一的通路掐掉。不认识的
/// 终端会忽略这个 CSI 序列，代价是零。
fn set_terminal_modes(on: bool) {
    let mut out = std::io::stdout();
    let _ = if on {
        crossterm::execute!(
            out,
            crossterm::event::EnableBracketedPaste,
            EnableMouseCapture,
            crossterm::event::PushKeyboardEnhancementFlags(
                crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            )
        )
    } else {
        crossterm::execute!(
            out,
            crossterm::event::DisableBracketedPaste,
            DisableMouseCapture,
            crossterm::event::PopKeyboardEnhancementFlags
        )
    };
}

/// 进入 TUI：安装 panic 清理钩子、初始化 ratatui、打开终端开关。
///
/// 三个入口（`run` / `run_handle_with_resume` / `run_handle_with_diagnostics`）
/// 都走这里，免得又漂移成三份。
fn init_terminal() -> ratatui::DefaultTerminal {
    install_terminal_panic_hook();
    let terminal = ratatui::init();
    set_terminal_modes(true);
    terminal
}

/// 安装终端清理钩子，只装一次。
///
/// release 是 `panic = "abort"`：panic hook 会执行，`TerminalGuard::drop` 不会。
/// ratatui 自带的钩子只负责离开备用屏、关 raw mode；鼠标捕获、括号粘贴、键盘协议
/// 和 OSC 7501 状态都是我们自己开的，漏掉一项，崩溃后终端就会留下乱码（鼠标报告
/// 被 shell 逐字节回显成一屏 `35;25;1M`）。
///
/// 先装我们的、再让 `ratatui::init` 把它的恢复钩子包在外面：ratatui 先恢复屏幕，
/// 再调用我们关掉其余开关，最后才打印 panic 信息。
fn install_terminal_panic_hook() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            crate::status_report::clear_now();
            set_terminal_modes(false);
            hook(info);
        }));
    });
}

/// 先注册退出信号，再进入 raw/鼠标模式。系统直接终止进程不会执行 Drop；
/// 将可捕获信号接回正常返回路径，保证清理后才把终端交还 shell。
/// SIGSTOP/SIGKILL 无法捕获，外部强制停止者仍须负责恢复所属终端。
struct TerminalShutdown {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    hangup: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
}

impl TerminalShutdown {
    fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                terminate: signal(SignalKind::terminate())?,
                hangup: signal(SignalKind::hangup())?,
                interrupt: signal(SignalKind::interrupt())?,
            })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }

    async fn wait(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = self.terminate.recv() => {},
            _ = self.hangup.recv() => {},
            _ = self.interrupt.recv() => {},
        }
        #[cfg(not(unix))]
        std::future::pending::<()>().await;
    }

    async fn run(
        mut self,
        event_loop: impl std::future::Future<Output = std::io::Result<RunAction>>,
    ) -> std::io::Result<RunAction> {
        tokio::select! {
            result = event_loop => result,
            _ = self.wait() => Ok(RunAction::Exit),
        }
    }
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        // 先把状态清掉：Herdr 这类终端靠 OSC 7501 画 agent 状态，程序退出时
        // 主动清比等终端发现“程序没了”快一步（异常退出、挂起也走这里）。
        crate::status_report::clear_now();
        set_terminal_modes(false);
        ratatui::restore();
    }
}

/// 挂起相关信号的一次事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuspendEvent {
    /// Ctrl+Z（SIGTSTP）。
    Stop,
    /// 后台进程组读终端（SIGTTIN）。
    BackgroundRead,
}

/// 挂起流程用到的两条信号流。
///
/// tokio 一旦注册处理器，SIGTSTP/SIGTTIN 默认的“停止进程”就不再生效；不接管的话
/// 这两个信号等于被吞掉。接管之后必须在停之前把终端还回去，再用不可捕获的 SIGSTOP
/// 真正停下——这正是 zsh 挂起任务时期望的语义。
struct SuspendSignals {
    #[cfg(unix)]
    stop: tokio::signal::unix::Signal,
    #[cfg(unix)]
    background_read: tokio::signal::unix::Signal,
}

impl SuspendSignals {
    fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                stop: signal(SignalKind::from_raw(libc::SIGTSTP))?,
                background_read: signal(SignalKind::from_raw(libc::SIGTTIN))?,
            })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }
}

/// 等下一个挂起信号；非 Unix 平台永远等下去。
async fn next_suspend_event(signals: &mut SuspendSignals) -> SuspendEvent {
    #[cfg(unix)]
    {
        tokio::select! {
            _ = signals.stop.recv() => SuspendEvent::Stop,
            _ = signals.background_read.recv() => SuspendEvent::BackgroundRead,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = signals;
        std::future::pending().await
    }
}

/// 我们这个进程组当前是不是终端前台。
///
/// `tcgetpgrp` 失败（stdin 不是 tty）时按前台处理：没有 job control 可言，
/// 把界面接回来总比停在一个没人能唤醒的状态强。
#[cfg(unix)]
fn process_is_foreground() -> bool {
    let foreground = unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) };
    foreground < 0 || foreground == unsafe { libc::getpgrp() }
}

#[cfg(not(unix))]
fn process_is_foreground() -> bool {
    true
}

/// Ctrl+Z / 被后台化：把终端还给 shell，真正停下；只有回到前台才重进界面。
///
/// 背景（2026-12-01 23:48 的现场）：zsh 在任务停下时会恢复自己的 tty 设置，
/// 但**终端侧**的鼠标捕获、括号粘贴、键盘协议不会自动关闭——不关，鼠标一动
/// shell 就把 `35;25;1M` 这样的报告逐字节回显出来，屏幕看起来像崩了。
async fn suspend_until_foreground(terminal: &mut ratatui::DefaultTerminal) -> std::io::Result<()> {
    let _ = suspend_terminal();
    loop {
        // tokio 接管了 SIGTSTP/SIGTTIN，默认停止行为不会发生；SIGSTOP 不可捕获、
        // 对线程组整体生效，正是 job control 需要的语义。
        unsafe { libc::kill(libc::getpid(), libc::SIGSTOP) };
        if process_is_foreground() {
            // 回到前台（`fg`）：重建 raw mode / 备用屏 / 终端开关，下一帧重画。
            return resume_terminal(terminal);
        }
        // 被 `bg` 继续：仍在后台。再停一次，别在后台读键盘或画屏。
    }
}

#[cfg(not(unix))]
async fn suspend_until_foreground(_: &mut ratatui::DefaultTerminal) -> std::io::Result<()> {
    std::future::pending().await
}

/// 暂时把终端交给交互式 Codex CLI。
///
/// `codex login` 可能需要打开浏览器并等待回调，所以不能把它的 stdin/stdout 接到
/// 后台 pipe；必须离开 raw/alternate screen，让 CLI 拿到真实终端。命令结束后再把同一
/// 个 TUI 终端恢复，并重新向后端请求模型清单，让后端重新判断 auth.json 是否可用。
async fn run_codex_login(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    chrome: &mut Chrome,
    client: &mut ModuHandle,
    session: modu_protocol::SessionId,
) -> std::io::Result<()> {
    if let Err(error) = suspend_terminal() {
        finish_codex_login(
            chrome,
            Some(format!(
                "could not suspend the TUI for Codex login: {error}"
            )),
        );
        return Ok(());
    }

    let command =
        tokio::task::spawn_blocking(|| std::process::Command::new("codex").arg("login").status())
            .await;
    let resume_error = resume_terminal(terminal);
    if let Err(error) = resume_error {
        finish_codex_login(
            chrome,
            Some(format!(
                "could not restore the TUI after Codex login: {error}"
            )),
        );
        return Err(error);
    }

    match command {
        Ok(Ok(status)) if status.success() => {
            finish_codex_login(chrome, None);
            chrome.toast("Codex login finished · checking the existing credential");
            send(app, client, Op::ListModels { session });
        }
        Ok(Ok(status)) => {
            let detail = status
                .code()
                .map(|code| format!("exit status {code}"))
                .unwrap_or_else(|| "terminated by signal".to_string());
            finish_codex_login(
                chrome,
                Some(format!("Codex login did not complete ({detail})")),
            );
        }
        Ok(Err(error)) => {
            finish_codex_login(
                chrome,
                Some(format!("could not start `codex login`: {error}")),
            );
        }
        Err(error) => {
            finish_codex_login(chrome, Some(format!("Codex login task failed: {error}")));
        }
    }
    Ok(())
}

fn finish_codex_login(chrome: &mut Chrome, error: Option<String>) {
    if let Overlay::Setup(form) = &chrome.overlay {
        let mut form: SetupForm = (**form).clone();
        form.login_running = false;
        form.error = error;
        chrome.overlay = Overlay::Setup(Box::new(form));
    }
}

fn suspend_terminal() -> std::io::Result<()> {
    // 终端要交给别的程序（`codex login`）：状态先清，否则外层终端会一直显示
    // "modu 在跑"，而前台已经换成别人了。
    crate::status_report::clear_now();
    crate::status_report::invalidate();
    set_terminal_modes(false);
    ratatui::try_restore()?;
    crossterm::execute!(std::io::stdout(), crossterm::cursor::Show)?;
    Ok(())
}

fn resume_terminal(terminal: &mut ratatui::DefaultTerminal) -> std::io::Result<()> {
    // 回来之后第一帧要把状态整包重发：跟清掉之前一样的状态不算"变了"，
    // 得让上报器忘掉"我刚才说过"这件事。
    crate::status_report::invalidate();
    crossterm::terminal::enable_raw_mode()?;
    crossterm::execute!(std::io::stdout(), crossterm::terminal::EnterAlternateScreen)?;
    set_terminal_modes(true);
    terminal.clear()?;
    Ok(())
}

/// 进程内供应商的后台诊断走独立通道，不冒充回合失败或用户输入。
pub async fn run_handle_with_diagnostics(
    mut client: ModuHandle,
    cwd: String,
    model: String,
    startup: Option<StartupResume>,
    diagnostics: tokio::sync::mpsc::UnboundedReceiver<String>,
) -> std::io::Result<RunAction> {
    let shutdown = TerminalShutdown::new()?;
    let mut terminal = init_terminal();
    let guard = TerminalGuard;
    let result = shutdown
        .run(event_loop(
            &mut terminal,
            &mut client,
            cwd,
            model,
            startup,
            Some(diagnostics),
        ))
        .await;
    drop(guard);
    result
}

async fn receive_diagnostic(
    diagnostics: &mut Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
) -> Option<String> {
    match diagnostics {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

/// Append a provider diagnostic to the conversation.
///
/// A retry is **bookkeeping, not a failure**: 0.3.125 wrote the same line to stderr, where a
/// full-screen TUI either hid it or let it land in the input box. Routing it into history made it
/// visible — but a `✗` prefix classified it as an error row (red block, error counts), so a
/// self-healing retry read as a fault. The provider's line already starts with `[retry`, which the
/// transcript classifies as system bookkeeping; consecutive attempts collapse into one row.
fn append_diagnostic(app: &mut App, message: &str) {
    if let Some(session) = app.active_tab().map(|tab| tab.session)
        && let Some(pane) = app.pane_for(session)
    {
        for line in message.lines() {
            let line = line.trim_end();
            if line.is_empty() {
                continue;
            }
            if pane.replace_trailing_notice("[retry", line) {
                continue;
            }
            pane.push_line(line);
        }
    }
}

async fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    client: &mut ModuHandle,
    cwd: String,
    model: String,
    startup: Option<StartupResume>,
    mut diagnostics: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
) -> std::io::Result<RunAction> {
    let mut app = App::new();
    let mut chrome = Chrome::new(cwd.clone(), model.clone());
    // 模型清单**不再读本机文件**：它由后端给（`Op::ListModels`，会话建好之后就要一次）。
    // TUI 连的可能是另一台机器上的 server，本机那份 `models.json` 不是它在用的。
    chrome.startup_yolo = std::env::args().any(|arg| arg == "--yolo");
    // Preferences are read once at startup; a change is written through in the
    // command handler. A missing or corrupt file leaves the defaults in place.
    load_settings(&mut chrome, UiSettings::default_path());
    let mut events = EventStream::new();
    let mut quit_armed: Option<Instant> = None;
    let mut new_armed: Option<Instant> = None;
    // In-flight clipboard read. `handle_key_inner` only asks for one; the loop owns the blocking
    // thread and inserts the payload when it arrives.
    let (paste_tx, mut paste_rx) = tokio::sync::mpsc::channel::<Option<String>>(1);
    let mut paste_pending = false;
    // 断线之后不退出：server 是本机 unix socket 上的进程，重启是秒级的事，而它会话
    // 状态都在服务端——重连上就能把历史与计划都取回来（以前这里直接 return Err，
    // 一整屏内容连同正在跑的回合一起没了，用户只能自己重开）。
    let mut reconnecting: Option<Reconnecting> = None;
    let mut startup_resume_id = startup;
    // 状态上报器（OSC 7501 + 窗口标题）：终端不认就当没发，见 `status_report`。
    let mut reporter = crate::status_report::Reporter::new();
    // Ctrl+Z / 后台化：停之前归还终端，醒来按前台/后台决定是否重进界面。
    let mut suspend = SuspendSignals::new()?;

    // Create a session first so the user can talk as soon as they enter
    if !client.send(Op::CreateSession {
        cwd: cwd.clone(),
        model: model.clone(),
    }) {
        return Err(std::io::Error::other("modu connection lost"));
    }

    publish_terminal_status(&mut reporter, &app, &chrome);
    terminal.draw(|f| ui::draw(f, &mut app, &mut chrome))?;

    loop {
        // Block for the first event — zero CPU when idle
        tokio::select! {
            message = receive_diagnostic(&mut diagnostics) => {
                if let Some(message) = message {
                    append_diagnostic(&mut app, &message);
                } else {
                    diagnostics = None;
                }
            }
            // The clipboard read is deliberately separate from the key event: the composer stays
            // usable (and shows "reading clipboard…") while the helpers run.
            Some(payload) = paste_rx.recv() => {
                paste_pending = false;
                match payload {
                    Some(text) => {
                        let flow = handle_key(
                            Event::Paste(text),
                            &mut app,
                            &mut chrome,
                            client,
                            &mut quit_armed,
                            &mut new_armed,
                        );
                        match flow {
                            Flow::Quit => break Ok(RunAction::Exit),
                            Flow::Reboot { id } => break Ok(RunAction::Reboot { id }),
                            Flow::OpenLink { target } => {
                                if let Err(error) = crate::links::open(&target, &chrome.cwd) {
                                    chrome.toast(format!("could not open link: {error}"));
                                }
                            }
                            // A pasted payload cannot start a login or a second read: those need
                            // a key press of their own.
                            Flow::CodexLogin { .. } | Flow::Continue | Flow::ReadClipboard => {}
                        }
                    }
                    None => chrome.toast("clipboard has no text, file or image"),
                }
            }
            _ = tokio::time::sleep(tick_interval(&app, &chrome)), if needs_tick(&app, &chrome) => {}
            // 重连计时：到点就试一次（见循环下面的 `retry_reconnect`）
            _ = tokio::time::sleep_until(
                reconnecting.as_ref().map(|r| r.next_at.into()).unwrap_or_else(tokio::time::Instant::now)
            ), if reconnecting.is_some() => {}
            // Ctrl+Z / 后台化：先把终端还原再停，醒来按前台/后台决定是否重进界面。
            // 没有这条路径时，zsh 挂起任务后鼠标捕获还开着，终端会一直回显
            // `35;25;1M` 这样的鼠标报告（2026-12-01 23:48 的现场）。
            suspend_event = next_suspend_event(&mut suspend) => {
                match suspend_event {
                    SuspendEvent::Stop | SuspendEvent::BackgroundRead => {
                        suspend_until_foreground(terminal).await?;
                    }
                }
            }
            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(ev)) => {
                        let flow = handle_key(
                            ev,
                            &mut app,
                            &mut chrome,
                            client,
                            &mut quit_armed,
                            &mut new_armed,
                        );
                        match flow {
                            Flow::Quit => break Ok(RunAction::Exit),
                            Flow::Reboot { id } => break Ok(RunAction::Reboot { id }),
                            Flow::OpenLink { target } => {
                                if let Err(error) = crate::links::open(&target, &chrome.cwd) {
                                    chrome.toast(format!("could not open link: {error}"));
                                }
                            }
                            Flow::CodexLogin { session } => {
                                run_codex_login(terminal, &mut app, &mut chrome, client, session).await?;
                            }
                            Flow::ReadClipboard => {
                                // One read at a time: a second shortcut while the first is still
                                // running would spawn another osascript for the same payload.
                                if !paste_pending {
                                    paste_pending = true;
                                    chrome.toast("reading clipboard…");
                                    let sender = paste_tx.clone();
                                    tokio::task::spawn_blocking(move || {
                                        let _ = sender.blocking_send(clipboard::read_for_paste());
                                    });
                                }
                            }
                            Flow::Continue => {}
                        }
                    }
                    Some(Err(_)) | None => break Ok(RunAction::Exit),
                }
            }
            // 断开之后不再轮询这条通道：它已经返回过 `None`，再 poll 会立刻返回，
            // 把一个"等重连"的循环变成忙等（CPU 打满、每帧都在重画）。
            maybe_modu = client.recv(), if reconnecting.is_none() => {
                match maybe_modu {
                    Some(ev) => handle_startup_resume(
                        ev,
                        &mut app,
                        &mut chrome,
                        client,
                        &mut startup_resume_id,
                    ),
                    // Losing the server must **error**, not just break: break
                    // would make `event_loop` return Ok, `run` return Ok, and
                    // the process vanish with exit code 0 — running work and
                    // on-screen content get no hint at all. The guard restores
                    // the terminal before we return to main, so this message
                    // displays cleanly.
                    None => {
                        let why = client
                            .disconnect_reason()
                            .unwrap_or("modu closed the connection")
                            .to_string();
                        // 能重连就重连；重连不了（进程内后端）才是真的结束，如实报错。
                        if client.reconnect_target().is_some() {
                            app.set_connected(false);
                            for session in app.tabs_in_order() {
                                if let Some(pane) = app.pane_for(session) {
                                    pane.push_line(format!("[/reconnecting — {why}]"));
                                    pane.push_line("");
                                }
                            }
                            chrome.toast("connection lost — reconnecting…".to_string());
                            reconnecting = Some(Reconnecting::start());
                        } else {
                            return Err(std::io::Error::other(format!(
                                "{why}\nrunning work was lost with the connection. reconnect: start `modu-server serve`, then modu-tui"
                            )));
                        }
                    }
                }
            }
        }

        // Drain events already ready in this frame: that is the key of
        // "same-frame coalesce" — hundreds of tokens trigger one redraw
        while let Some(ev) = client.try_recv() {
            handle_startup_resume(ev, &mut app, &mut chrome, client, &mut startup_resume_id);
        }

        // A reboot requested during a turn waits for the backend's completion
        // event. The assistant output is then on disk before the old process
        // is replaced, so the new process can render the same transcript.
        if !app.any_active()
            && let Some(id) = chrome.reboot_pending.take()
        {
            break Ok(RunAction::Reboot { id });
        }

        // 重连到点了就试一次
        if let Some(state) = &mut reconnecting
            && Instant::now() >= state.next_at
        {
            let Some(path) = client.reconnect_target().map(|p| p.to_path_buf()) else {
                reconnecting = None;
                continue;
            };
            match ModuHandle::connect(&path).await {
                Ok(fresh) => {
                    *client = fresh;
                    app.set_connected(true);
                    let ops = on_reconnected(&mut app);
                    let tabs = ops.len() / 2;
                    let mut ok = true;
                    for op in ops {
                        ok &= client.send(op);
                    }
                    for session in app.tabs_in_order() {
                        if let Some(pane) = app.pane_for(session) {
                            pane.push_line(if ok {
                                format!("[/reconnected — re-subscribed and refetching {tabs} session(s)]")
                            } else {
                                "[/reconnected, but the re-subscribe failed — press Ctrl+T for a fresh session]".to_string()
                            });
                            pane.push_line("");
                            pane.scroll_to_bottom();
                        }
                    }
                    chrome.toast(if ok {
                        "reconnected".to_string()
                    } else {
                        "reconnected (partial)".to_string()
                    });
                    reconnecting = None;
                }
                // Another protocol version: retrying cannot make the two agree,
                // so stop and say which side to upgrade.
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    return Err(std::io::Error::other(format!(
                        "{e}\nthe server was replaced by another Modu version; restart modu-tui from the same build"
                    )));
                }
                Err(_) => {
                    state.failed();
                    // 状态行要一直看得见：用户得知道它在后台重试，而不是又卡住了
                    chrome.toast(format!(
                        "reconnecting… attempt {} (next in {:.0}s)",
                        state.attempt + 1,
                        reconnect_delay(state.attempt).as_secs_f32()
                    ));
                }
            }
        }

        app.set_connected(client.is_alive());
        if let Some((_, at)) = &chrome.toast
            && at.elapsed() > Duration::from_secs(3)
        {
            chrome.toast = None;
        }
        publish_terminal_status(&mut reporter, &app, &chrome);
        terminal.draw(|f| ui::draw(f, &mut app, &mut chrome))?;
    }
}

/// 把这一帧的状态发给终端：OSC 7501 + 窗口标题。
///
/// 状态只在**变化**时真写，所以每帧调一次是安全的（普通心跳帧几乎什么都不写）。
fn publish_terminal_status(
    reporter: &mut crate::status_report::Reporter,
    app: &App,
    chrome: &Chrome,
) {
    let report = crate::status_report::snapshot(app, chrome);
    // 标题单独一条（OSC 2）：它是给标签栏用的，不属于状态记录。
    reporter.set_title(report.title.as_deref());
    reporter.publish(&report);
}

#[derive(Debug, PartialEq, Eq)]
enum Flow {
    Continue,
    Quit,
    Reboot {
        id: String,
    },
    OpenLink {
        target: String,
    },
    CodexLogin {
        session: modu_protocol::SessionId,
    },
    /// The native clipboard has to be read, and that costs real time (one `osascript` spawn is
    /// ~0.75s on this machine). The event loop runs it on a blocking thread instead of freezing
    /// the composer for the duration of the read.
    ReadClipboard,
}

/// Rebuild a pane from a history window.
///
/// The server keeps a call on the assistant turn and its result on the tool
/// turn after it. 0.4.13 read call summaries only from the tool turn — where a
/// real server never puts them — so a restored session showed result previews
/// with no call above them. Calls are now paired with results by id, one row
/// per call, each carrying its outcome, which is the shape a live turn has.
///
/// A server older than protocol 6 sends no ids: calls are then taken from the
/// assistant turn (or the tool turn, as old fixtures do) one line each, and the
/// preview follows as text.
fn replay_turns(pane: &mut crate::pane::Pane, turns: Vec<modu_protocol::TurnView>) {
    use crate::transcript::{ToolInfo, ToolStatus, preview_lines};
    let mut calls: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut legacy_calls: Vec<String> = Vec::new();
    for t in turns {
        // Replayed history has to carry turn boundaries too, or a restored or
        // refilled pane would collapse differently from one that streamed live.
        // No timing comes with a window fetch, so captions show no duration.
        if t.role == RoleView::User {
            pane.begin_restored_turn();
        }
        if !t.is_tool_result {
            if t.role == RoleView::User {
                pane.push_text("› ");
            }
            pane.push_text(&t.text);
            pane.push_line("");
            if t.tool_call_ids.len() == t.tool_calls.len() && !t.tool_call_ids.is_empty() {
                for (id, headline) in t.tool_call_ids.iter().zip(&t.tool_calls) {
                    calls.insert(id.clone(), headline.clone());
                }
            } else {
                legacy_calls.extend(t.tool_calls.iter().cloned());
            }
            continue;
        }
        if !t.tool_results.is_empty() {
            for result in &t.tool_results {
                let headline = calls
                    .remove(&result.call_id)
                    .unwrap_or_else(|| "tool".to_string());
                let name = headline.split('(').next().unwrap_or_default().to_string();
                let mut info = ToolInfo::running(result.call_id.clone(), name, headline);
                info.status = if result.ok {
                    ToolStatus::Ok
                } else {
                    ToolStatus::Failed
                };
                info.preview = preview_lines(&result.preview);
                pane.push_tool(info);
            }
            pane.push_line("");
            continue;
        }
        let mut shown = std::mem::take(&mut legacy_calls);
        if shown.is_empty() {
            shown = t.tool_calls.clone();
        }
        for call in shown {
            pane.push_line(format!("⚙ {call}"));
        }
        // The modu already truncated and indented the preview; just put it in
        pane.push_text(t.output_preview.trim_end_matches('\n'));
        if !t.output_preview.is_empty() {
            pane.push_line("");
        }
    }
}

/// Handle a server event: apply it to UI state, and return a request to send
/// back to the server if needed.
///
/// Split into "apply state + return a pending request" rather than sending
/// directly so this can be a **pure function** — event routing is the easiest
/// TUI place to get wrong (a session-id / tab mapping mismatch dumps output
/// into another session) and is worth covering with tests.
///
/// Events carry a session id; panes are stored per tab; routing uses
/// [`App::pane_for`].
pub fn apply_modu_event(ev: ModuEvent, app: &mut App) -> Option<Op> {
    match ev {
        // Desktop requests cursor-based pages; this TUI still uses GetWindow.
        ModuEvent::HistoryPage { .. } => None,
        ModuEvent::SessionCreated { session } => {
            if app.index_of(session).is_none() {
                app.open_tab(session, format!("session {session}"));
                return Some(Op::Subscribe { session });
            }
            None
        }
        ModuEvent::SessionIdentity { session, id } => {
            if let Some(tab) = app.tab_for_mut(session) {
                tab.persistent_id = Some(id);
            }
            None
        }
        ModuEvent::Interrupted { session } => {
            app.stop_subagents(session);
            app.clear_approvals(session);
            // 这一次是我们自己按插队键打断的，还是用户按 Esc 停的？
            // 事件长得一样，差别只在前端刚做过什么。
            let interjected = app
                .tab_for_mut(session)
                .map(|tab| std::mem::take(&mut tab.interjected))
                .unwrap_or(false);
            if let Some(tab) = app.tab_for_mut(session) {
                tab.questions.clear();
                tab.pane_mut().settle_tools();
                // 按 Esc 停的是"别干了"——队列也停，不然刚排的那几条会立刻把活接上，
                // 停等于没停。插队是"先办这条"，一个字都没提队列：那次暂停是用户自己
                // 按下的决定，插一句不该顺手把它解开，所以这里只**置位**、不清位。
                if !interjected {
                    tab.queue_paused = true;
                }
                tab.pane_mut().push_line(if interjected {
                    "[interjected · the run in flight was stopped]"
                } else {
                    "[interrupted · queued messages paused; Ctrl+L to review]"
                });
                // 插队这一条后面**紧接着**就是模型对这一轮的回复，而整块是当
                // markdown 画的——单换行在那里是软换行，会把这句提示和回复的第一句
                // 连成一行（实测就是这么出来的）。空一行才是两段。
                if interjected {
                    tab.pane_mut().push_line("");
                }
                // 插队那条消息在本地的行已经落下了、新一轮的块也开了：这里再收口
                // 就会把**新一轮**的块合上，回复落到一个已经关掉的块里。
                if !interjected {
                    tab.pane_mut().finish_local_turn();
                }
            }
            // 插队之后**不能**回到 Idle：新一轮紧接着就在跑，而 Idle 会让队列立刻
            // 放行下一条——后端那时正忙，回一句"session is already running"，那条
            // 消息已经从队列里弹出去了，等于丢掉。
            if !interjected {
                app.set_state(session, TabState::Idle);
            } else {
                app.set_activity(session, modu_protocol::ActivityState::Thinking);
            }
            None
        }
        ModuEvent::SessionsListed { .. } => None,
        ModuEvent::SessionResumed { session, .. } => {
            let draft = app.tab_for_mut(session).map(|t| t.pane_mut().take_input()).unwrap_or_default();
            app.reset_tab(session);
            if let Some(pane) = app.pane_for(session) { pane.insert_str(&draft); }
            Some(Op::GetWindow { session, from: 0, len: 5000 })
        }
        ModuEvent::SessionReset { session } => {
            let draft = app.tab_for_mut(session).map(|t| t.pane_mut().take_input()).unwrap_or_default();
            app.reset_tab(session);
            if let Some(pane) = app.pane_for(session) { pane.insert_str(&draft); }
            None
        }
        ModuEvent::Delta { session, text } => {
            let display = app.ingest_delta(session, &text);
            if let Some(pane) = app.pane_for(session) {
                if !display.is_empty() {
                    pane.push_text(&display);
                }
            }
            None
        }
        ModuEvent::ActivityState { session, state } => {
            app.set_activity(session, state);
            None
        }
        // The handshake is answered inside `ModuHandle::connect`.
        ModuEvent::HelloAck { .. } => None,
        ModuEvent::McpServers { session, servers } => {
            // A login URL the user may need to open by hand if the browser
            // did not come up: say it once, in the transcript.
            for server in &servers {
                if let Some(url) = &server.login_url {
                    let seen = app
                        .mcp
                        .iter()
                        .any(|s| s.name == server.name && s.login_url.as_deref() == Some(url));
                    if !seen && let Some(pane) = app.pane_for(session) {
                        pane.push_line(format!(
                            "[mcp] {} login — if the browser did not open, visit: {url}",
                            server.name
                        ));
                    }
                }
            }
            app.mcp = servers;
            app.mcp_revision = app.mcp_revision.wrapping_add(1);
            None
        }
        ModuEvent::ToolStarted {
            session,
            call_id,
            name,
            headline,
        } => {
            if let Some(pane) = app.pane_for(session) {
                pane.tool_started(call_id, name, headline);
            }
            None
        }
        ModuEvent::ToolFinished {
            session,
            call_id,
            ok,
            preview,
            diff,
        } => {
            if let Some(pane) = app.pane_for(session) {
                pane.tool_finished(&call_id, ok, &preview, diff);
            }
            None
        }
        ModuEvent::InterjectionContinuing { session, message } => {
            if let Some(tab) = app.tab_for_mut(session) {
                tab.interjected = false;
                if let Some(message) = message {
                    tab.pane_mut().push_line(format!("[steering] {message}"));
                }
            }
            // Preserve the current run, child frames, approvals and queued input.
            // A late acknowledgement must not reopen a turn that already finished.
            None
        }
        ModuEvent::TurnComplete { session, usage } => {
            app.clear_approvals(session);
            if let Some(tab) = app.tab_for_mut(session) {
                tab.questions.clear();
                // 回合真的跑完了：插队那一轮至此结束。标记在这里也收一次，
                // 免得后端因为"本来就没在跑"而没发 `Interrupted` 时它留在原地，
                // 让下一次按 Esc 停不下来队列。
                tab.interjected = false;
            }
            app.set_state(session, TabState::Idle);
            if let Some(pane) = app.pane_for(session) {
                // `finish_turn` flushes a final delta with its receipt time.
                // Preserve the separator when that delta had been waiting
                // in the pane's streaming buffer.
                let had_pending_line = !pane.current_line().is_empty();
                pane.finish_turn_with_model_time(
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    usage.cache_read_tokens,
                    usage.cache_write_tokens,
                    usage.model_ms,
                );
                if had_pending_line {
                    pane.push_line("");
                }
            }
            // 回合结束对一次账：这一轮里计划变过的话条带要跟上——流过去的清单块
            // 万一被分片或折叠吞掉，这里就是兜底。
            Some(Op::GetPlan { session })
        }
        ModuEvent::Compacted { session, freed_tokens, .. } => {
            if let Some(pane) = app.pane_for(session) {
                pane.push_line(format!("[context compacted, freed {freed_tokens} tokens]"));
            }
            None
        }
        ModuEvent::Window { session, turns, .. } => {
            // 重连后的那一份：转录是从服务端重取的，**断线期间流过去的文本不在里面**
            // （ws 断了以后服务端照推、推送失败被丢掉，那些字节没有第二次机会）。
            // 说清楚比让用户自己发现少了半段要好。
            if app.take_reattach_pending() {
                if let Some(pane) = app.pane_for(session) {
                    pane.push_line(RECONNECTED_REFETCH_NOTE.to_string());
                    pane.push_line("");
                }
            }
            // 历史回来了，**计划也要一起回来**：条带此前只认"流过去的清单文本"，
            // 而窗口重放走的是另一条路（`ingest_delta` 之外），于是恢复会话、或者
            // 切回被冻结的标签页之后，条带是空的——哪怕后端一直握着那份计划。
            let mut fetch_plan = Some(session);
            // Used to refill a frozen tab when switching back
            if let Some(pane) = app.pane_for(session) {
                pane.replay_history(|pane| replay_turns(pane, turns));
            }
            fetch_plan.take().map(|session| Op::GetPlan { session })
        }
        ModuEvent::ApprovalNeeded { session, request_id, preview, reason, agent, .. } => {
            // Several children may ask at once: say which one this is, by the
            // same name the strip shows.
            let who = agent
                .map(|tag| {
                    let tree = app.subagent_tree();
                    let name = tree
                        .iter()
                        .find(|row| row.agent.id == tag.id)
                        .map(|row| row.headline())
                        .unwrap_or_else(|| {
                            let kind = if tag.agent_type.is_empty() || tag.agent_type == "general-purpose" {
                                String::new()
                            } else {
                                format!(" · {}", tag.agent_type)
                            };
                            format!("agent #{}{kind}  {}", tag.id, tag.topic)
                        });
                    format!(" from {name}")
                })
                .unwrap_or_default();
            // The session is **stopped** here waiting; without an answer it
            // does not move, so the prompt must be too visible to miss
            if let Some(pane) = app.pane_for(session) {
                pane.push_line("");
                pane.push_line(format!("⚠ approval needed: {preview}"));
                if !who.is_empty() {
                    pane.push_line(format!("  ↳{who}"));
                }
                pane.push_line(format!("  {reason}"));
                pane.push_line(format!("  {APPROVAL_KEYS}"));
                pane.push_line("");
                pane.scroll_to_bottom();
            }
            let asked_by = if who.is_empty() { String::new() } else { format!("\n↳{who}") };
            app.set_pending_approval(session, Some((request_id, format!("{preview}{asked_by}\n{reason}"))));
            app.set_state(session, TabState::AwaitingApproval);
            None
        }
        ModuEvent::ContextUsage { session, used_tokens, window } => {
            if let Some(pane) = app.pane_for(session) {
                pane.status_mut().context_tokens = used_tokens;
                if window > 0 {
                    pane.status_mut().context_window = window;
                }
            }
            None
        }
        // Chrome state, not tab state: `handle_modu_event` records it, since
        // this router is deliberately pure and sees only `App`.
        ModuEvent::EffortSet { .. }
        | ModuEvent::YoloSet { .. }
        | ModuEvent::AutoCompactSet { .. } => None,
        // 服务端没问人就定了（无头 / yolo）。往转录里写一行，别让它无声无息。
        ModuEvent::ApprovalAuto { .. } => None,
        // goal 的生命周期以后端为准：它知道循环是完成、停下还是被打断。
        ModuEvent::GoalState { session, objective } => {
            if objective.is_some() {
                mark_goal_running(app, session);
            }
            app.set_goal(session, objective);
            None
        }
        // 快照清单、还原结果、技能清单三条都在 `handle_modu_event` 里处理：打开选择器
        // 与往转录里写一行都需要 `chrome`，而这里是一个不碰 `chrome` 的纯函数。
        ModuEvent::UndoList { .. }
        | ModuEvent::FileRestored { .. }
        | ModuEvent::SkillsListed { .. }
        | ModuEvent::AgentsListed { .. }
        // 模型清单与"现在在用哪个"都要落到 `chrome` 上（选择器、表单、状态行），
        // 而这个函数按约定不碰 chrome——与上面三条同样的理由。
        | ModuEvent::ModelsListed { .. }
        | ModuEvent::ModelInUse { .. }
        | ModuEvent::ModelDeleted { .. }
        | ModuEvent::ModelGroupsListed { .. }
        | ModuEvent::ModelGroupSaved { .. }
        | ModuEvent::ModelGroupDeleted { .. }
        | ModuEvent::SubscriptionFailover { .. }
        | ModuEvent::LiveSessionsListed { .. }
        // 计划是**持续状态**，不是一次性回答：下面单独一处按它刷新条带，
        // 走事件返回值没地方放它。
        | ModuEvent::PlanState { .. } => None,
        // 后端报的配额就是**唯一**的真相：弹窗显示它，不显示客户端发出去的那个数。
        ModuEvent::SwarmLimits { session, root_limit, max_concurrent, max_total, max_depth } => {
            app.set_swarm_limits(
                session,
                crate::app::SwarmLimits { root_limit, max_concurrent, max_total, max_depth },
            );
            None
        }
        ModuEvent::QuestionNeeded { session, request_id, prompt } => {
            match crate::question::QuestionDialog::new(request_id, prompt) {
                Ok(dialog) => {
                    if let Some(tab) = app.tab_for_mut(session) { tab.questions.push_back(dialog); }
                    app.set_state(session, TabState::AwaitingApproval);
                }
                Err(_) => return Some(Op::QuestionResponse { session, request_id,
                    answer: modu_protocol::QuestionAnswer { selections: vec![], cancelled: true, texts: vec![] } }),
            }
            None
        },
        ModuEvent::Error { session, message, fatal } => {
            // 插队没落地（后端说这个会话没了之类）：那一轮根本不会开始，而本地的
            // "正在跑"是**发送时自己打上的**——不摘掉的话转圈会一直转下去。摘成
            // Idle 之后由下面那条普通规则接着处理：空闲时报的错就是 Error 状态。
            //
            // 只有"还停在 Streaming"才算这一种：真正跑起来的插队会先来
            // `Interrupted`，标记在那时就被取走了，半路报错的工具走不到这里。
            let stale_interject = app
                .tab_for_mut(session)
                .map(|tab| {
                    tab.resetting = false;
                    std::mem::take(&mut tab.interjected) && tab.state() == TabState::Streaming
                })
                .unwrap_or(false);
            if stale_interject {
                app.set_state(session, TabState::Idle);
            }
            if fatal || app.state_of(session) == Some(TabState::Idle) {
                app.set_state(session, TabState::Error);
            }
            if let Some(pane) = app.pane_for(session) {
                pane.push_line(format!("✗ {message}"));
                // 重连之后遇到"这个会话不存在"是**正常**的：server 重启会丢掉所有
                // 内存里的会话（历史在盘上，会话不在）。这时要说清"不是你的操作有问题，
                // 是这个会话没了"，并给出下一步——不然用户只会看到一个红叉。
                if message.contains("does not exist") {
                    pane.push_line(
                        "  — this session did not survive the restart; press Ctrl+T for a new one (history is still on disk)"
                            .to_string(),
                    );
                    pane.push_line("");
                }
            }
            None
        }
        ModuEvent::TurnFailed { session, message } => {
            app.stop_subagents(session);
            app.clear_approvals(session);
            if let Some(tab) = app.tab_for_mut(session) {
                tab.questions.clear();
                tab.interjected = false;
            }
            app.set_state(session, TabState::Error);
            if let Some(tab) = app.tab_for_mut(session) { tab.queue_paused = true; }
            if let Some(pane) = app.pane_for(session) {
                pane.settle_tools();
                pane.push_line(format!("✗ {message}"));
            }
            None
        }
        ModuEvent::Subagent { session, update } => {
            app.apply_subagent(session, update);
            None
        }
        // The backend opened a turn by itself: background agents reported
        // back. It looks like any other turn, minus the prompt.
        ModuEvent::AutoTurn { session, .. } => {
            // No `begin_user_message`: the children that just finished are the
            // subject of this turn and stay on the strip.
            if let Some(pane) = app.pane_for(session) {
                pane.begin_turn();
                pane.push_line("[Background agents finished · continuing]");
                pane.push_line("");
                pane.scroll_to_bottom();
                pane.mark_turn_start();
            }
            app.set_state(session, TabState::Streaming);
            None
        }
    }
}

/// Ask the backend to stop one sub-agent (protocol 10). Finished ones are
/// left alone with a toast rather than a round trip that can only fail.
fn stop_subagent(app: &mut App, chrome: &mut Chrome, client: &mut ModuHandle, id: u64) {
    let Some(session) = app.active_tab().map(|tab| tab.session) else {
        return;
    };
    let running = app.running_subagent_ids().contains(&id);
    if !running {
        chrome.toast("that agent is not running");
        return;
    }
    send(app, client, Op::CancelSubagent { session, agent: id });
    chrome.toast("stopping agent…");
}

/// Apply the event and hand any pending request to the server.
fn handle_modu_event(ev: ModuEvent, app: &mut App, chrome: &mut Chrome, client: &mut ModuHandle) {
    if matches!(ev, ModuEvent::McpServers { .. }) {
        let _ = apply_modu_event(ev, app);
        chrome.mcp_prompts = mcp_prompt_commands(app);
        refresh_mcp_overlay(app, chrome);
        return;
    }
    // A session we already have a tab for, arriving in answer to a *new*
    // session request. The in-process backend (`modu`, the default) owns a
    // single session and answers every `CreateSession` with that same id, so
    // `Ctrl+T` and `/new` used to do nothing at all — silently, which reads as
    // a broken key rather than a backend that has no second session to give.
    if let ModuEvent::SessionCreated { session } = &ev
        && std::mem::take(&mut chrome.expecting_session)
        && app.index_of(*session).is_some()
    {
        chrome.toast("no new session — this backend serves one; use modu-server for tabs");
    }
    // 模型清单：**每一条** `SessionCreated` 都要问一次，不放进下面那个带
    // `app.index_of(..).is_some()` 的门里。
    //
    // 那道门等的是"订阅回声"——只有进程内后端（embed）会回它；`modu-server` 对
    // `Subscribe` 回的是空，于是那些发送永远轮不到。服务器后端下模型清单会一直是空的，
    // 而它恰恰是**最需要**这份清单的那条线（凭据在服务器上，客户端本机什么都没有）。
    if let ModuEvent::SessionCreated { session } = &ev {
        send(app, client, Op::ListModels { session: *session });
    }
    if let ModuEvent::SessionCreated { session } = &ev
        && app.index_of(*session).is_some()
    {
        // The session exists now, so it can be told. Sent here rather than by
        // `apply_modu_event` because that function is pure and cannot see
        // `chrome` — and not by widening `CreateSession`, which would be a
        // second wire change for one value.
        send(
            app,
            client,
            Op::SetEffort {
                session: *session,
                level: chrome.effort.as_str().to_string(),
            },
        );
        // 自动压缩的阈值也是"客户端偏好 + 后端事实"：设过就报上去，没设过不发，
        // 让后端用自己的默认值（它可能是靠 `MODU_COMPACT_SOFT_TOKENS` 配的）。
        if let Some(limit) = chrome.auto_compact {
            send(
                app,
                client,
                Op::SetAutoCompact {
                    session: *session,
                    limit,
                },
            );
        }
        // 配额偏好同样在会话建好之后报上去；没设置过就一个字都不发，让后端用自己的默认值。
        if chrome.swarm_root_limit.is_some()
            || chrome.swarm_concurrency.is_some()
            || chrome.swarm_total.is_some()
            || chrome.swarm_depth.is_some()
        {
            send(
                app,
                client,
                Op::SetSwarm {
                    session: *session,
                    root_limit: chrome.swarm_root_limit,
                    max_concurrent: chrome.swarm_concurrency,
                    max_total: chrome.swarm_total,
                    max_depth: chrome.swarm_depth,
                },
            );
        }
    }
    if let ModuEvent::SessionCreated { session } = &ev
        && app.index_of(*session).is_none()
        && chrome.startup_yolo
    {
        send(
            app,
            client,
            Op::SetYolo {
                session: *session,
                enabled: true,
            },
        );
    }
    if let ModuEvent::AutoCompactSet { limit, .. } = &ev {
        // 显示后端回答的那一档，不是我们发出去的那个：对面可能把 `auto` 夹到
        // 128k–256k 之间，或者干脆没有这条 op。
        chrome.auto_compact = Some(*limit);
        chrome.toast(format!(
            "auto compact: {}",
            ui::auto_compact_label(Some(*limit))
        ));
    }
    if let ModuEvent::EffortSet {
        requested, ladder, ..
    } = &ev
    {
        // The backend's own answer to what it will honour. Keeping the
        // *requested* value too matters: they differ on backends that fold the
        // ladder (DeepSeek runs `xhigh` as `high`), and the picker shows both
        // rather than pretending the higher rung was used.
        if let Some(r) = Effort::parse(requested) {
            chrome.effort = r;
        }
        // Only a full ladder is usable: a short one would leave rows annotated
        // with another row's answer, which is worse than no annotation.
        let parsed: Vec<Effort> = ladder.iter().filter_map(|s| Effort::parse(s)).collect();
        chrome.effort_ladder = (parsed.len() == Effort::ALL.len()).then_some(parsed);
    }
    // 可还原的文件清单 → 打开选择器。空清单**不是**错误：说明这个会话还没改过文件，
    // 那就照实说一句，而不是弹一个空框让用户对着空气按回车。
    if let ModuEvent::UndoList { session, files } = &ev
        && app.active_tab().is_some_and(|t| t.session == *session)
    {
        if files.is_empty() {
            if let Some(tab) = app.tab_for_mut(*session) {
                tab.pane_mut()
                    .push_line("[/undo — this session has not changed any files yet]".to_string());
                tab.pane_mut().push_line("");
                tab.pane_mut().scroll_to_bottom();
            }
            chrome.overlay = Overlay::None;
        } else {
            let items = files
                .iter()
                .map(|f| PickItem {
                    // 提交的是**路径**：还原要的是它，而界面上那一列是给人看的
                    id: f.path.clone(),
                    label: f.path.clone(),
                    // "还能往回退几步"，不是"存了几版"：`/undo` 现在是**一步一退**
                    // （每还一版就消费掉它），所以这个数会随着每次还原变小。
                    hint: match f.versions {
                        1 => "1 step back".to_string(),
                        n => format!("{n} steps back"),
                    },
                })
                .collect();
            chrome.overlay = Overlay::Pick {
                picker: Picker::new("restore file", items, ""),
                action: PickAction::UndoFile,
            };
        }
    }
    // 还原完了：说清是哪一种"还原"——写回旧内容、删掉（原本不存在）、还是根本没记录过。
    if let ModuEvent::FileRestored {
        session,
        path,
        outcome,
    } = &ev
        && app.active_tab().is_some_and(|t| t.session == *session)
    {
        let what = match outcome {
            modu_protocol::RestoreOutcome::Restored { bytes } => {
                format!("{path} restored ({bytes} bytes)")
            }
            modu_protocol::RestoreOutcome::Deleted => {
                format!("{path} deleted — it did not exist before the agent touched it")
            }
            modu_protocol::RestoreOutcome::NotRecorded => {
                format!("{path} was not recorded by this session")
            }
        };
        if let Some(tab) = app.tab_for_mut(*session) {
            tab.pane_mut().push_line(format!("[/undo — {what}]"));
            tab.pane_mut().push_line("");
            tab.pane_mut().scroll_to_bottom();
        }
        chrome.overlay = Overlay::None;
        chrome.toast(what);
    }
    // 后端那份计划是**权威**的：条带此前只认流过的文本（模型的清单块），
    // 于是会话一恢复、或者某一轮里模型没重发清单，列表就停在旧版本上。
    if let ModuEvent::PlanState { session, items } = &ev {
        let items: Vec<(String, TodoStatus)> = items
            .iter()
            .map(|i| {
                let status = match i.status {
                    modu_protocol::PlanItemStatus::Pending => TodoStatus::Pending,
                    modu_protocol::PlanItemStatus::InProgress => TodoStatus::InProgress,
                    modu_protocol::PlanItemStatus::Completed => TodoStatus::Completed,
                };
                (i.step.clone(), status)
            })
            .collect();
        app.set_plan(*session, items);
    }
    if let ModuEvent::SkillsListed { session, skills } = &ev
        && app.active_tab().is_some_and(|t| t.session == *session)
    {
        let pane = app.tab_for_mut(*session).map(|tab| tab.pane_mut());
        if let Some(pane) = pane {
            if skills.is_empty() {
                pane.push_line("[/skills — none discovered in this session]".to_string());
            } else {
                pane.push_line(format!("[/skills — {} discovered. A skill also answers to `/<name>` in the REPL; in the TUI its body is expanded on the backend.]", skills.len()));
                for s in skills {
                    let note = if s.description.is_empty() {
                        String::new()
                    } else {
                        format!("  {}", s.description)
                    };
                    pane.push_line(format!("  {}—{note}", s.name));
                }
            }
            pane.push_line("");
            pane.scroll_to_bottom();
        }
    }
    if let ModuEvent::AgentsListed {
        session,
        agents,
        errors,
    } = &ev
        && let Some(pane) = app.tab_for_mut(*session).map(|tab| tab.pane_mut())
    {
        pane.push_line(format!(
            "[/agents — {} agent types. Definitions live in ~/.modu/agents/ and .modu/agents/ (.claude/agents/ also read)]",
            agents.len()
        ));
        for a in agents {
            let mut traits = vec![a.source.clone()];
            if a.read_only {
                traits.push("read-only".into());
            }
            if let Some(model) = &a.model {
                traits.push(format!("model {model}"));
            }
            if let Some(tools) = &a.tools {
                traits.push(format!("tools {}", tools.join(", ")));
            }
            let description: String = a.description.chars().take(120).collect();
            pane.push_line(format!(
                "  {} — {description} ({})",
                a.name,
                traits.join(" · ")
            ));
        }
        for e in errors {
            pane.push_line(format!("  ✗ {e}"));
        }
        pane.push_line("");
        pane.scroll_to_bottom();
    }
    if let ModuEvent::SessionsListed { session, sessions } = &ev
        && app.active_tab().is_some_and(|t| t.session == *session)
    {
        chrome.history_session = Some(*session);
        let items = sessions
            .iter()
            .map(|saved| PickItem {
                id: saved.id.clone(),
                label: format!(
                    "{} · {}",
                    history_age(saved.updated_at_ms),
                    if saved.title.is_empty() {
                        "(empty conversation)"
                    } else {
                        &saved.title
                    }
                ),
                hint: format!("{} · {} · {}", saved.id, saved.model, saved.cwd),
            })
            .collect();
        chrome.overlay = Overlay::Pick {
            picker: Picker::new("resume conversation", items, ""),
            action: PickAction::ResumeSession,
        };
    }
    if let ModuEvent::SessionResumed {
        session,
        id,
        model,
        cwd,
    } = &ev
        && app.active_tab().is_some_and(|t| t.session == *session)
    {
        chrome.model_label = model.clone();
        chrome.next_model = model.clone();
        chrome.cwd = cwd.clone();
        chrome.viewing = None;
        chrome.overlay = Overlay::None;
        chrome.focus = Focus::Prompt;
        chrome.toast(format!("resumed {id}"));
    }
    if let ModuEvent::ApprovalAuto {
        session,
        preview,
        approved,
        reason,
        ..
    } = &ev
    {
        // 服务端替用户做了决定。只有写进转录才算"看得见"——toast 会叠，
        // 而这种决定在一次无人值守的跑动里可能连着来很多条。
        if let Some(pane) = app.pane_for(*session) {
            let verdict = if *approved {
                "auto-approved"
            } else {
                "auto-denied"
            };
            pane.push_line(format!("[{verdict} — {reason}: {preview}]"));
            pane.push_line("");
            pane.scroll_to_bottom();
        }
    }
    // 后端手上的档清单。它是选择器与设置表单的**唯一**来源——TUI 不再读本机的
    // `models.json`（它连的可能是另一台机器上的 server）。
    if matches!(ev, ModuEvent::SessionReset { .. }) {
        chrome.expecting_session = false;
    }
    if let ModuEvent::ModelDeleted { name, .. } = &ev {
        chrome.toast(format!("Deleted saved model `{name}`"));
    }
    // 后台刷新可能晚到；非当前会话的目录不能覆盖当前选择器。
    if let ModuEvent::ModelsListed { session, rows } = &ev
        && app.active_tab().is_some_and(|tab| tab.session == *session)
    {
        chrome.models = rows.clone();
        // 表单先开、清单后到：把还没被碰过的格子补上。
        if let Overlay::Setup(form) = &chrome.overlay
            && form.session == *session
        {
            let mut form: SetupForm = (**form).clone();
            form.set_rows(rows.clone());
            chrome.overlay = Overlay::Setup(Box::new(form));
        }
        if let Overlay::PoolSetup(form) = &chrome.overlay
            && form.session == *session
        {
            let mut form: PoolSetupForm = (**form).clone();
            form.set_context(chrome.models.clone(), chrome.groups.clone());
            chrome.overlay = Overlay::PoolSetup(Box::new(form));
        }
        // 选择器开着（`/model`）时按 id 保留高亮重建，否则屏幕上是打开那一刻的旧清单。
        if let Overlay::Pick { picker, action } = &chrome.overlay
            && *action == PickAction::SetModel
        {
            let keep = picker.selected().map(str::to_string);
            let mut rebuilt = model_picker(chrome);
            if let Some(id) = keep
                && let Some(i) = rebuilt.items.iter().position(|item| item.id == id)
            {
                rebuilt.sel = i;
            }
            chrome.overlay = Overlay::Pick {
                picker: rebuilt,
                action: *action,
            };
        }
    }
    if let ModuEvent::ModelInUse { session, row } = &ev {
        chrome.model_label = model_label(row);
        // `next_model` 是**必须**更新的，不是顺手：`/new` 会把 `next_model` 发回去当
        // `Op::ResetSession { model }`，而两个后端在那个 model 与当前不同时会拿**现在**的
        // 端点套上去——停在旧值就等于下一次 `/new` 把新端点配上旧模型 id。
        chrome.next_model = row.model.clone();
        // 清单里那一行的"在用"标记跟着换，免得下次开选择器还指着旧的。
        for m in &mut chrome.models {
            m.active = m.name.eq_ignore_ascii_case(&row.name);
        }
        let saving = matches!(&chrome.overlay, Overlay::Setup(form) if form.saving);
        if saving {
            chrome.overlay = Overlay::None;
            chrome.focus = Focus::Prompt;
        }
        // 端点可能换了：`/effort` 的刻度是**按端点**定的（DeepSeek 把 xhigh 折成 high），
        // 后端缓存的那份 base_url 也要跟着走，所以再报一次当前档位，让后端回一条新的刻度。
        if app.tab_for_mut(*session).is_some() {
            let level = chrome.effort.as_str().to_string();
            send(
                app,
                client,
                Op::SetEffort {
                    session: *session,
                    level,
                },
            );
        }
        let line = if row.ready {
            format!(
                "[model setup — using {} ({}) at {}]",
                row.model, row.protocol, row.base_url
            )
        } else if row.auth_mode == "codex_subscription" {
            format!(
                "[model setup — saved `{}`, but Codex is not signed in: run `codex login` before sending]",
                row.name
            )
        } else {
            format!(
                "[model setup — saved `{}`, but it has no API key yet: requests will fail until you add one]",
                row.name
            )
        };
        if let Some(pane) = app.pane_for(*session) {
            pane.push_line(line);
            pane.push_line("");
            pane.scroll_to_bottom();
        }
        chrome.toast(if row.ready {
            format!("now using {}", row.name)
        } else if row.auth_mode == "codex_subscription" {
            format!("saved {} · run codex login", row.name)
        } else {
            format!("saved {} · needs an API key", row.name)
        });
    }
    // 提交失败：把话说在**用户刚填的那张表里**，别把人赶出去再让他重填一遍。
    //
    // 对不上号的可能只有一条：这条错误不是冲着这次提交来的（比如另一条 op 犯了错），
    // 而表单恰好在等——那时错误会显示在表里，用户按回车重试即可，代价是白看一眼。
    // 用请求 id 对齐的话，协议里得再加一个只为这件事存在的字段。
    if let ModuEvent::Error { message, .. } = &ev
        && let Overlay::Setup(form) = &chrome.overlay
        && form.saving
    {
        let mut form: SetupForm = (**form).clone();
        form.set_error(message.clone());
        chrome.overlay = Overlay::Setup(Box::new(form));
    }
    if let ModuEvent::ModelGroupsListed { session, groups } = &ev {
        chrome.groups = groups.clone();
        if let Overlay::PoolSetup(form) = &chrome.overlay
            && form.session == *session
        {
            let mut form: PoolSetupForm = (**form).clone();
            form.set_context(chrome.models.clone(), chrome.groups.clone());
            chrome.overlay = Overlay::PoolSetup(Box::new(form));
        }
        if let Overlay::Pick { picker, action } = &chrome.overlay {
            if *action == PickAction::ManagePool {
                let keep = picker.selected().map(str::to_string);
                let mut rebuilt = pool_picker(chrome);
                if let Some(id) = keep
                    && let Some(i) = rebuilt.items.iter().position(|item| item.id == id)
                {
                    rebuilt.sel = i;
                }
                chrome.overlay = Overlay::Pick {
                    picker: rebuilt,
                    action: *action,
                };
            } else if *action == PickAction::SetModel {
                let keep = picker.selected().map(str::to_string);
                let mut rebuilt = model_picker(chrome);
                if let Some(id) = keep
                    && let Some(i) = rebuilt.items.iter().position(|item| item.id == id)
                {
                    rebuilt.sel = i;
                }
                chrome.overlay = Overlay::Pick {
                    picker: rebuilt,
                    action: *action,
                };
            }
        }
    }
    if let ModuEvent::ModelGroupSaved { session, group } = &ev {
        let saving = matches!(&chrome.overlay, Overlay::PoolSetup(form) if form.saving);
        if saving {
            chrome.overlay = Overlay::None;
            chrome.focus = Focus::Prompt;
        }
        if let Some(pane) = app.pane_for(*session) {
            pane.push_line(format!(
                "[pool saved — `{}` ({}/{} ready · {} · {}s)]",
                group.name,
                group.ready_count,
                group.total_count,
                group.strategy,
                group.cooldown_secs
            ));
            pane.push_line("");
            pane.scroll_to_bottom();
        }
        chrome.toast(format!("saved pool {}", group.name));
    }
    if let ModuEvent::ModelGroupDeleted { name, .. } = &ev {
        chrome.toast(format!("deleted pool {name}"));
    }
    if let ModuEvent::LiveSessionsListed { sessions, .. } = &ev {
        if let Some(tab) = app.active_tab_mut() {
            let pane = tab.pane_mut();
            if sessions.is_empty() {
                pane.push_line("[live sessions: none]");
            } else {
                pane.push_line(format!("[live daemon sessions ({}):]", sessions.len()));
                for s in sessions {
                    let state = if s.running { "running" } else { "idle" };
                    pane.push_line(format!(
                        "  #{}  {}  {}  ({} · {} sub)  — /attach {}",
                        s.session, s.model, s.cwd, state, s.subscribers, s.session
                    ));
                }
            }
            pane.scroll_to_bottom();
        }
    }
    if let ModuEvent::SubscriptionFailover {
        session,
        group,
        to,
        model,
        ..
    } = &ev
    {
        chrome.model_label = format!("{group} → {to}  {model}");
        chrome.next_model = model.clone();
        chrome.toast(format!("failover → {to} ({model})"));
        let _ = session;
    }
    if let ModuEvent::Error { message, .. } = &ev
        && let Overlay::PoolSetup(form) = &chrome.overlay
        && form.saving
    {
        let mut form: PoolSetupForm = (**form).clone();
        form.set_error(message.clone());
        chrome.overlay = Overlay::PoolSetup(Box::new(form));
    }
    if let ModuEvent::YoloSet { session, enabled } = &ev {
        if let Some(tab) = app.tab_for_mut(*session) {
            tab.yolo = *enabled;
        }
        if *enabled {
            let waiting = app.state_of(*session) == Some(TabState::AwaitingApproval);
            app.clear_approvals(*session);
            if waiting {
                app.refresh_wait_state(*session);
            }
        }
        chrome.toast(if *enabled {
            "YOLO on · all permission requests approved"
        } else {
            "YOLO off"
        });
    }
    let limits_reported = matches!(ev, ModuEvent::SwarmLimits { .. });
    if let Some(op) = apply_modu_event(ev, app) {
        send(app, client, op);
    }
    // 清单是开弹窗时**一次性**造好的，后端回来的新配额落不到它身上。改完一个值要
    // 留在弹窗里接着改下一个，就得在这里重建：否则右列一直印着打开那一刻的旧数，
    // 用户看着"没变"，只会以为又没保存上。
    if limits_reported
        && matches!(
            chrome.overlay,
            Overlay::Pick {
                action: PickAction::SetSwarm,
                ..
            }
        )
    {
        reopen_swarm_menu(app, chrome);
    }
    dispatch_queued(app, chrome, client);
}

/// Apply a startup event and resume the exact conversation selected before reboot.
fn handle_startup_resume(
    ev: ModuEvent,
    app: &mut App,
    chrome: &mut Chrome,
    client: &mut ModuHandle,
    startup_resume_id: &mut Option<StartupResume>,
) {
    // Until the next draw, old coordinates may now point at different text.
    chrome.link_hits.clear();
    let created_session = match &ev {
        ModuEvent::SessionCreated { session } => Some(*session),
        _ => None,
    };
    handle_modu_event(ev, app, chrome, client);

    if let Some(session) = created_session
        && let Some(startup) = startup_resume_id.take()
    {
        match startup {
            StartupResume::Session(id) => {
                if let Some(tab) = app.tab_for_mut(session) {
                    tab.resetting = true;
                    tab.queue_paused = true;
                }
                send(app, client, Op::ResumeSession { session, id });
            }
            // The list answer opens the picker for the active tab.
            StartupResume::Pick => {
                send(app, client, Op::ListSessions { session });
            }
        }
    }
}

fn handle_key(
    ev: Event,
    app: &mut App,
    chrome: &mut Chrome,
    client: &mut ModuHandle,
    quit_armed: &mut Option<Instant>,
    new_armed: &mut Option<Instant>,
) -> Flow {
    // The event loop batches events before redrawing. A scroll, resize, tab
    // switch or keystroke can change the viewport within that batch, so a
    // subsequent click must wait for a fresh hit map.
    if !matches!(&ev, Event::Mouse(m) if matches!(m.kind, MouseEventKind::Down(MouseButton::Left)))
    {
        chrome.link_hits.clear();
    }
    if let Event::Mouse(m) = ev {
        if matches!(m.kind, MouseEventKind::Down(MouseButton::Left))
            && matches!(chrome.overlay, Overlay::None)
            && app.active_pending_approval().is_none()
            && app.active_tab().is_none_or(|tab| tab.questions.is_empty())
        {
            if let Some(target) = chrome.link_at(m.column, m.row) {
                return Flow::OpenLink {
                    target: target.to_string(),
                };
            }
            let point = ratatui::layout::Position::new(m.column, m.row);
            if chrome.todo_area.contains(point) {
                if crate::todo::is_close_hit(chrome.todo_area, point) {
                    if let Some(session) = app.active_tab().map(|t| t.session) {
                        let count = app.todos(session).map_or(0, Vec::len);
                        app.set_plan(session, Vec::new());
                        send(
                            app,
                            client,
                            Op::ClearPlan {
                                session,
                                completed_only: false,
                            },
                        );
                        chrome.toast(if count > 0 {
                            format!("cleared {count} todo item(s)")
                        } else {
                            "todo list cleared".into()
                        });
                    }
                    return Flow::Continue;
                }
                chrome.todos_collapsed = !chrome.todos_collapsed;
                return Flow::Continue;
            }
            if chrome.agent_area.contains(point) {
                chrome.agents_collapsed = !chrome.agents_collapsed;
                return Flow::Continue;
            }
        }
        if matches!(m.kind, MouseEventKind::Down(MouseButton::Left))
            && let Overlay::Setup(form) = &chrome.overlay
            && form.value(setup::AUTH_MODE) == "codex_subscription"
            && setup_login_hit(m.column, m.row, form)
        {
            let mut form: SetupForm = (**form).clone();
            form.sel = setup::API_KEY;
            chrome.overlay = Overlay::Setup(Box::new(form));
            let flow = handle_overlay(KeyCode::Enter, false, app, chrome, client);
            if matches!(flow, Flow::CodexLogin { .. }) {
                return flow;
            }
        }
        if matches!(m.kind, MouseEventKind::Down(_)) {
            chrome.focus = Focus::Prompt;
        }
        if matches!(m.kind, MouseEventKind::ScrollUp) {
            if chrome.overlay != Overlay::None {
                return Flow::Continue;
            }
            if chrome.viewing.is_some() {
                chrome.viewing_scroll = chrome.viewing_scroll.saturating_add(3);
            } else {
                active_pane(app, |p| p.scroll_up(3));
                chrome.focus = Focus::Scrollback;
            }
        }
        if matches!(m.kind, MouseEventKind::ScrollDown) {
            if chrome.overlay != Overlay::None {
                return Flow::Continue;
            }
            if chrome.viewing.is_some() {
                chrome.viewing_scroll = chrome.viewing_scroll.saturating_sub(3);
            } else {
                active_pane(app, |p| p.scroll_down(3));
            }
        }
        return Flow::Continue;
    }
    let flow = handle_key_inner(ev, app, chrome, client, quit_armed, new_armed);
    if matches!(flow, Flow::Continue) {
        dispatch_queued(app, chrome, client);
    }
    flow
}

/// Copy the latest assistant reply from the active tab to the system clipboard
/// (falling back to OSC 52 escape sequence for SSH/remote terminals).
fn copy_last_assistant_reply(app: &App, chrome: &mut Chrome) {
    let Some(tab) = app.active_tab() else {
        chrome.toast("nothing to copy");
        return;
    };
    let rows = tab.pane().rows();
    let last_turn = rows
        .iter()
        .rev()
        .find(|r| r.kind == crate::transcript::LineKind::Assistant && !r.text.trim().is_empty())
        .map(|r| r.turn);
    let Some(turn) = last_turn else {
        chrome.toast("no assistant reply to copy");
        return;
    };
    let text: String = rows
        .iter()
        .filter(|r| r.turn == turn && r.kind == crate::transcript::LineKind::Assistant)
        .map(|r| r.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if crate::clipboard::write_text(&text) {
        chrome.toast(format!("copied {} chars", text.chars().count()));
    } else {
        use std::io::Write as _;
        let seq = crate::clipboard::osc52_sequence(&text);
        let _ = std::io::stdout().write_all(seq.as_bytes());
        let _ = std::io::stdout().flush();
        chrome.toast(format!("copied {} chars (OSC 52)", text.chars().count()));
    }
}

/// Hit-test the subscription login row using the same centred geometry as
/// `ui::draw_setup`. The button remains keyboard-first, but a real mouse click
/// should activate the same action instead of merely moving prompt focus.
fn setup_login_hit(column: u16, row: u16, form: &SetupForm) -> bool {
    let Ok((width, height)) = crossterm::terminal::size() else {
        return false;
    };
    let w = 94u16.min(width.saturating_sub(4).max(width.min(10)));
    let h = form
        .modal_height()
        .min(height.saturating_sub(4).max(height.min(5)));
    let x = width.saturating_sub(w) / 2;
    let y = height.saturating_sub(h) / 2;
    let login_row = y + 1 + 2; // inner top + name + auth channel
    row == login_row && column >= x + 2 && column < x + w.saturating_sub(2)
}

fn handle_key_inner(
    ev: Event,
    app: &mut App,
    chrome: &mut Chrome,
    client: &mut ModuHandle,
    quit_armed: &mut Option<Instant>,
    new_armed: &mut Option<Instant>,
) -> Flow {
    // Bracketed paste. Without handling it, the whole text is silently
    // dropped — the user pastes a long prompt, nothing appears, no error.
    if let Event::Paste(text) = ev {
        if app.active_pending_approval().is_some()
            || app.active_tab().is_some_and(|t| !t.questions.is_empty())
        {
            return Flow::Continue;
        }
        // 表单开着的时候，粘贴进**表单**。api key 基本只有粘贴这一个入口，落到背后的
        // 输入框里就等于：屏幕上什么都没发生，而那串密钥躺在用户看不见的地方。
        if let Overlay::Setup(form) = &chrome.overlay {
            let mut form: SetupForm = (**form).clone();
            form.paste(&text);
            chrome.overlay = Overlay::Setup(Box::new(form));
            return Flow::Continue;
        }
        if let Overlay::PoolSetup(form) = &chrome.overlay {
            let mut form: PoolSetupForm = (**form).clone();
            form.paste(&text);
            chrome.overlay = Overlay::PoolSetup(Box::new(form));
            return Flow::Continue;
        }
        edit_selected_swarm_setting(app, chrome);
        if let Overlay::Number {
            value,
            replace,
            error,
            ..
        } = &mut chrome.overlay
        {
            let pasted = text.trim();
            if !pasted.is_empty()
                && pasted.len() <= 10
                && pasted.chars().all(|c| c.is_ascii_digit())
            {
                *value = pasted.to_string();
                *replace = false;
                *error = None;
            } else {
                *error = Some("Paste a whole number".into());
            }
            return Flow::Continue;
        }
        if chrome.overlay != Overlay::None {
            return Flow::Continue;
        }
        if let Some(tab) = app.active_tab_mut() {
            // The input box is single-line: fold newlines into spaces.
            // Inserting them as-is would render as a run-on with no
            // separators (Paragraph does not interpret inline `\n`), which
            // is harder to read than wrapping.
            chrome.focus = Focus::Prompt;
            let text = crate::clipboard::normalize_text(&text);
            tab.pane_mut().insert_str(&text.replace(['\n', '\r'], " "));
        }
        return Flow::Continue;
    }

    let Event::Key(mut key) = ev else {
        return Flow::Continue;
    };
    if key.kind != KeyEventKind::Press {
        return Flow::Continue;
    }

    if let KeyCode::Char(c) = key.code {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            key.code = KeyCode::Char(c.to_ascii_lowercase());
        } else if key.modifiers.contains(KeyModifiers::SHIFT) && c.is_ascii_lowercase() {
            key.code = KeyCode::Char(c.to_ascii_uppercase());
        }
    }
    if key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT) {
        key.code = KeyCode::BackTab;
    }

    // Some terminals deliver Cmd/Ctrl+V as a key instead of a bracketed `Event::Paste`, most
    // noticeably for Finder files and images. The native read is **not** done here: one
    // `osascript` spawn costs ~0.75s, and doing it inline froze the composer for seconds on a
    // WeChat screenshot. The event loop performs it off-thread and inserts the chip when ready.
    if clipboard::is_paste_shortcut(key) {
        if app.active_pending_approval().is_some()
            || app.active_tab().is_some_and(|t| !t.questions.is_empty())
            || chrome.viewing.is_some()
        {
            return Flow::Continue;
        }
        chrome.focus = Focus::Prompt;
        return Flow::ReadClipboard;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    if ctrl
        && matches!(key.code, KeyCode::Char('b' | 'm' | 'p' | 'x' | '.' | 'l'))
        && (app.active_pending_approval().is_some()
            || app.active_tab().is_some_and(|t| !t.questions.is_empty()))
    {
        chrome.toast("Answer the pending question or approval first · Ctrl+C stops the turn");
        return Flow::Continue;
    }

    if key.code == KeyCode::Esc && !ctrl {
        let now = Instant::now();
        let busy = app
            .active_tab()
            .is_some_and(|t| matches!(t.state(), TabState::Streaming | TabState::AwaitingApproval));
        if busy
            && chrome
                .escape_armed
                .is_some_and(|at| now.duration_since(at) <= Duration::from_secs(1))
        {
            chrome.escape_armed = None;
            chrome.overlay = Overlay::None;
            if let Some(tab) = app.active_tab_mut() {
                tab.queue_paused = true;
                let session = tab.session;
                send(app, client, Op::Interrupt { session });
            }
            chrome.toast("stopping current task · queued messages paused");
            return Flow::Continue;
        }
        chrome.escape_armed = busy.then_some(now);
    } else {
        chrome.escape_armed = None;
    }
    if !ctrl
        && app.active_pending_approval().is_none()
        && let Some(tab) = app.active_tab_mut()
        && let Some(dialog) = tab.questions.front_mut()
    {
        let session = tab.session;
        let request_id = dialog.request_id;
        if let Some(answer) = dialog.handle_key(key) {
            tab.questions.pop_front();
            app.refresh_wait_state(session);
            send(
                app,
                client,
                Op::QuestionResponse {
                    session,
                    request_id,
                    answer,
                },
            );
        }
        return Flow::Continue;
    }
    if app.active_pending_approval().is_some() && !ctrl {
        let tab = app.active_tab_mut().unwrap();
        match key.code {
            KeyCode::Up | KeyCode::Left | KeyCode::BackTab => {
                tab.approval_selected = (tab.approval_selected + 2) % 3;
                return Flow::Continue;
            }
            KeyCode::Down | KeyCode::Right | KeyCode::Tab => {
                tab.approval_selected = (tab.approval_selected + 1) % 3;
                return Flow::Continue;
            }
            KeyCode::PageUp => {
                tab.approval_scroll = tab.approval_scroll.saturating_sub(3);
                return Flow::Continue;
            }
            KeyCode::PageDown => {
                tab.approval_scroll = tab.approval_scroll.saturating_add(3);
                return Flow::Continue;
            }
            _ => {}
        }
    }
    // While an approval is pending, y/a/n are answers, not typed characters —
    // this must come before ordinary input, otherwise those letters are
    // swallowed into the input box and the request never gets a reply.
    if !ctrl
        && let Some((request_id, _)) = app.active_pending_approval()
        && let Some(decision) = if key.code == KeyCode::Enter {
            Some(
                match app.active_tab().map(|t| t.approval_selected).unwrap_or(0) {
                    1 => ApprovalChoice::Always,
                    2 => ApprovalChoice::Deny,
                    _ => ApprovalChoice::Once,
                },
            )
        } else {
            approval_choice(key.code)
        }
    {
        if let Some(tab) = app.active_tab() {
            let session = tab.session;
            let label = match decision {
                ApprovalChoice::Once => "approved (once)",
                ApprovalChoice::Always => "approved (always this session)",
                ApprovalChoice::Deny => "denied",
            };
            if let Some(pane) = app.pane_for(session) {
                pane.push_line(format!("  → {label}"));
                pane.push_line("");
            }
            app.set_pending_approval(session, None);
            if let Some(pane) = app.pane_for(session) {
                pane.mark_turn_start();
            }
            app.refresh_wait_state(session);
            send(
                app,
                client,
                Op::ApprovalResponse {
                    session,
                    request_id,
                    decision,
                },
            );
        }
        return Flow::Continue;
    }

    if app.active_pending_approval().is_some() && !ctrl {
        return Flow::Continue;
    }

    // Ctrl+C 是**通用刹车**，弹窗不吃它。
    //
    // 弹窗按约定抢键（下一行那句 Grok steal-keys 说的就是这件事），但"停下来"是全局的：
    // 表单开着的时候，后端刚拒绝过一次"这一轮还在跑，先停下它"，而那句话让人按 Esc 停
    // ——Esc 在表单里是"关掉表单"。一个可以关掉的东西把刹车键吃掉，是最不该有的组合。
    // When inspecting a framed subagent, Ctrl+C stops ONLY that child instead
    // of hijacking and aborting the parent session turn.
    if ctrl && matches!(key.code, KeyCode::Char('c')) {
        if let Some(viewing) = chrome.viewing {
            stop_subagent(app, chrome, client, viewing);
            return Flow::Continue;
        }
        return interrupt_or_clear(app, chrome, client, quit_armed);
    }

    if ctrl && key.code == KeyCode::Char('q') {
        return arm_quit(quit_armed, chrome);
    }

    // The backend accepts one request at a time. A forced queue send combines
    // all queued items into one turn, even when the queue editor is open.
    if ctrl && key.code == KeyCode::Enter {
        return force_send_queued(app, chrome, client);
    }

    // Overlay takes keys first (Grok steal-Esc / steal-keys).
    if chrome.overlay != Overlay::None {
        return handle_overlay(key.code, ctrl, app, chrome, client);
    }

    // Subagent framed view: observational. q/Esc close. x or Ctrl+C stops
    // this child alone (and its own children); the parent keeps going.
    if let Some(viewing) = chrome.viewing {
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc if !ctrl => {
                chrome.viewing = None;
                chrome.focus = Focus::Scrollback;
            }
            KeyCode::Char('c') if ctrl => stop_subagent(app, chrome, client, viewing),
            KeyCode::Char('x') if !ctrl => stop_subagent(app, chrome, client, viewing),
            // Scrolls the **frame**, never the pane behind it. Driving the
            // hidden pane instead meant leaving this view silently moved the
            // scrollback the user was not looking at, and the frame itself
            // never moved at all.
            KeyCode::Up | KeyCode::Char('k') => {
                chrome.viewing_scroll = chrome.viewing_scroll.saturating_add(1)
            }
            KeyCode::Down | KeyCode::Char('j') => {
                chrome.viewing_scroll = chrome.viewing_scroll.saturating_sub(1)
            }
            KeyCode::PageUp => {
                chrome.viewing_scroll = chrome
                    .viewing_scroll
                    .saturating_add(chrome.page_rows.max(1))
            }
            KeyCode::PageDown => {
                chrome.viewing_scroll = chrome
                    .viewing_scroll
                    .saturating_sub(chrome.page_rows.max(1))
            }
            KeyCode::Char('q') if ctrl => return arm_quit(quit_armed, chrome),
            _ => {}
        }
        return Flow::Continue;
    }

    if ctrl {
        match key.code {
            // `c` 在上面的通用刹车分支里处理（它要在弹窗之前拿到键）。
            KeyCode::Char('q') | KeyCode::Char('d') => return arm_quit(quit_armed, chrome),
            KeyCode::Char('p') => {
                chrome.overlay = Overlay::Pick {
                    picker: palette_picker(),
                    action: PickAction::RunPalette,
                };
                return Flow::Continue;
            }
            KeyCode::Char('b' | 'm') => {
                chrome.overlay = Overlay::Pick {
                    picker: model_picker(chrome),
                    action: PickAction::SetModel,
                };
                return Flow::Continue;
            }
            KeyCode::Char('g') => {
                chrome.tasks_open = !chrome.tasks_open;
                chrome.focus = if chrome.tasks_open {
                    Focus::Tasks
                } else {
                    Focus::Prompt
                };
                return Flow::Continue;
            }
            // Detail toggle: show / hide every tool call's output.
            // Always-approve moved to `/yolo` and the palette.
            KeyCode::Char('o') => {
                let next = chrome.transcript.toggled();
                set_transcript_mode(app, chrome, next);
                return Flow::Continue;
            }
            KeyCode::Char('x') | KeyCode::Char('.') => {
                chrome.overlay = Overlay::Help;
                return Flow::Continue;
            }
            KeyCode::Char('t') => {
                chrome.expecting_session = true;
                send(
                    app,
                    client,
                    Op::CreateSession {
                        cwd: chrome.cwd.clone(),
                        model: chrome.next_model.clone(),
                    },
                );
                return Flow::Continue;
            }
            KeyCode::Char('n') => return arm_new(new_armed, app, chrome, client),
            KeyCode::Char('w') => {
                if let Some(tab) = app.active_tab() {
                    let session = tab.session;
                    send(app, client, Op::CloseSession { session });
                }
                let idx = app.active_index();
                app.close_tab(idx);
                refill_if_frozen(app, client);
                return Flow::Continue;
            }
            KeyCode::Char('j') if chrome.focus == Focus::Prompt => {
                if let Some(tab) = app.active_tab_mut() {
                    tab.pane_mut().insert_char('\n');
                }
                return Flow::Continue;
            }
            KeyCode::Char('l') => {
                chrome.overlay = Overlay::Pick {
                    picker: queue_picker(app),
                    action: PickAction::EditQueued,
                };
                return Flow::Continue;
            }
            KeyCode::Char(_) => return Flow::Continue,
            _ => {}
        }
    }

    // Multi-tab switching (`Alt+]` next tab, `Alt+[` prev tab) so background
    // tabs created via Ctrl+T are always reachable.
    if key.modifiers.contains(KeyModifiers::ALT) && !ctrl {
        match key.code {
            KeyCode::Char(']') => {
                if app.len() > 1 {
                    app.next_tab();
                    refill_if_frozen(app, client);
                    chrome.toast(format!("tab {}/{}", app.active_index() + 1, app.len()));
                }
                return Flow::Continue;
            }
            KeyCode::Char('[') => {
                if app.len() > 1 {
                    app.prev_tab();
                    refill_if_frozen(app, client);
                    chrome.toast(format!("tab {}/{}", app.active_index() + 1, app.len()));
                }
                return Flow::Continue;
            }
            _ => {}
        }
    }

    if key.code == KeyCode::Char('?') && chrome.focus != Focus::Prompt {
        chrome.overlay = Overlay::Pick {
            picker: palette_picker(),
            action: PickAction::RunPalette,
        };
        return Flow::Continue;
    }

    // One page = one viewport, published by the renderer. Read here rather than
    // recomputed: the height depends on the terminal, the wrapped draft and
    // whether the task pane is open, and a second copy of that arithmetic would
    // drift from the one that actually draws.
    let page = chrome.page_rows.max(1);

    match key.code {
        // Shift+Tab arrives as **`BackTab`**, not as a `Tab` carrying the
        // SHIFT flag: terminals send the `kbt` capability (`\x1b[Z`) and
        // crossterm decodes that into its own variant with no modifiers. Matching
        // only the flag meant the key did nothing at all — which is exactly what
        // was reported. Both spellings are accepted because a terminal that does
        // set the flag is not wrong either.
        KeyCode::BackTab => set_effort(app, chrome, client, chrome.effort.next()),
        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
            set_effort(app, chrome, client, chrome.effort.next());
        }
        KeyCode::Tab => {
            chrome.focus = match chrome.focus {
                Focus::Prompt => Focus::Scrollback,
                Focus::Scrollback | Focus::Tasks => Focus::Prompt,
            };
        }
        KeyCode::Esc => {
            // Grok: Esc never cancels a turn.
            if app.any_streaming() {
                chrome.toast("Esc again within 1s to stop · Ctrl+C also stops");
            } else if chrome.tasks_open {
                chrome.tasks_open = false;
                chrome.focus = Focus::Prompt;
            } else {
                chrome.toast("press Esc again to clear / rewind");
            }
        }
        KeyCode::Enter => {
            // 插队的第二个入口：`Shift+Enter`（以及它没有 kitty 协议时的编码
            // `ESC CR`，在 crossterm 眼里就是 **Alt+Enter**）。
            //
            // 终端对同一个键的编码分两种，两种都得认：推了协议的终端发
            // `CSI 13;2u`，没推的发 `ESC CR`。用户按的是同一个键，不该因为终端
            // 支持哪种协议而时灵时不灵。
            //
            // 只在输入框里接管：滚动区/任务面板里的回车是"打开选中的那个"，
            // 带上修饰键也该照开不误。
            if chrome.focus == Focus::Prompt
                && key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
            {
                return interject(app, chrome, client);
            }
            if chrome.focus == Focus::Scrollback {
                open_selected_subagent(app, chrome);
                chrome.viewing_scroll = 0;
            } else if chrome.focus == Focus::Tasks {
                // 面板里画的是**树序**，这里必须按同一个顺序取：按记录顺序取，
                // 高亮在第 3 行、回车打开的却是另一个代理。
                let rows = app.subagent_tree();
                let sel = chrome
                    .subagent_sel
                    .unwrap_or(0)
                    .min(rows.len().saturating_sub(1));
                if let Some(node) = rows.get(sel) {
                    chrome.viewing = Some(node.agent.id);
                    chrome.viewing_scroll = 0;
                }
            } else {
                return submit(app, chrome, client);
            }
        }
        KeyCode::Char(c) => {
            // Tasks pane: `x` stops the highlighted child.
            if chrome.focus == Focus::Tasks && c == 'x' {
                let rows = app.subagent_tree();
                let sel = chrome
                    .subagent_sel
                    .unwrap_or(0)
                    .min(rows.len().saturating_sub(1));
                if let Some(id) = rows.get(sel).map(|node| node.agent.id) {
                    drop(rows);
                    stop_subagent(app, chrome, client, id);
                }
                return Flow::Continue;
            }
            if chrome.focus == Focus::Scrollback {
                if c == 'y' {
                    copy_last_assistant_reply(app, chrome);
                    return Flow::Continue;
                }
                if chrome.vim {
                    match c {
                        'j' => active_pane(app, |p| p.scroll_down(1)),
                        'k' => active_pane(app, |p| p.scroll_up(1)),
                        'g' => active_pane(app, |p| p.scroll_to_top()),
                        'G' => active_pane(app, |p| p.scroll_to_bottom()),
                        'i' => chrome.focus = Focus::Prompt,
                        _ => {}
                    }
                    return Flow::Continue;
                }
                if c == 'r' {
                    chrome.raw_markdown = !chrome.raw_markdown;
                    chrome.toast(if chrome.raw_markdown {
                        "raw markdown"
                    } else {
                        "formatted markdown"
                    });
                    return Flow::Continue;
                }
                chrome.focus = Focus::Prompt;
            }
            if chrome.focus == Focus::Prompt {
                // 键盘协议只带**修饰位**、不带布局后的字符时（我们只推
                // `DISAMBIGUATE` 的那一档就是这样），`Shift+A` 到手的是"基础码位 +
                // SHIFT"——小写字母加一个标志位。终端发的是布局后的字符时这条路
                // 永远不会命中（那时 crossterm 已经给出 `A`，也没有 SHIFT 位），
                // 所以这一步只是把那一种编码补回它本该有的样子：不然就是打不出大写。
                let c = if key.modifiers.contains(KeyModifiers::SHIFT) && c.is_ascii_lowercase() {
                    c.to_ascii_uppercase()
                } else {
                    c
                };
                if let Some(tab) = app.active_tab_mut() {
                    tab.pane_mut().insert_char(c);
                    maybe_open_slash(chrome, tab.pane().input());
                }
            }
        }
        KeyCode::Backspace => {
            if chrome.focus == Focus::Prompt {
                if let Some(tab) = app.active_tab_mut() {
                    tab.pane_mut().backspace();
                    maybe_open_slash(chrome, tab.pane().input());
                }
            }
        }
        KeyCode::Delete => {
            if let Some(tab) = app.active_tab_mut() {
                tab.pane_mut().delete_forward();
            }
        }
        KeyCode::Left => active_pane(app, |p| p.move_cursor_left()),
        KeyCode::Right => active_pane(app, |p| p.move_cursor_right()),
        // Ctrl+Home is the one way back to the oldest row: plain Home belongs
        // to the draft, and the scroll offset counts display rows, so nothing
        // else can express "all the way up".
        KeyCode::Home => {
            if ctrl {
                active_pane(app, |p| p.scroll_to_top());
            } else {
                active_pane(app, |p| p.move_cursor_home());
            }
        }
        // Ctrl+End: back to the newest output (the status line names it while
        // the view is scrolled).
        KeyCode::End => {
            if ctrl {
                active_pane(app, |p| p.scroll_to_bottom());
            } else {
                active_pane(app, |p| p.move_cursor_end());
            }
        }
        KeyCode::Up => {
            if chrome.focus == Focus::Prompt {
                // In a wrapped draft Up walks the caret first and only scrolls
                // the transcript once there is no row above it. A single-row
                // draft never reports a row, so this stays what it always was.
                if !composer_move(app, true) {
                    active_pane(app, |p| p.scroll_up(1));
                }
            } else {
                step_subagent(app, chrome, true);
                active_pane(app, |p| p.scroll_up(1));
            }
        }
        KeyCode::Down => {
            if chrome.focus == Focus::Prompt {
                // Handled means the key was consumed, so the scrollback
                // selection must not move as well.
                if !composer_move(app, false) {
                    step_subagent(app, chrome, false);
                    active_pane(app, |p| p.scroll_down(1));
                }
            } else {
                step_subagent(app, chrome, false);
                active_pane(app, |p| p.scroll_down(1));
            }
        }
        // A page is one **viewport**, not a fixed number of rows: the height
        // changes with the terminal, the composer and whether a task pane is
        // open, and a hardcoded count makes one press move a different
        // distance than the user can see. The renderer publishes it each frame.
        KeyCode::PageUp => active_pane(app, |p| p.scroll_up(page)),
        KeyCode::PageDown => active_pane(app, |p| p.scroll_down(page)),
        _ => {}
    }
    Flow::Continue
}

/// The effort ladder as a picker.
///
/// The `hint` column carries what the **backend** will do with the row, taken
/// from the last `Event::EffortSet` — DeepSeek folds several rungs onto one, so
/// without it the list would claim a resolution that is not there. With no
/// answer yet the column stays empty rather than guessing.
fn effort_picker(chrome: &Chrome) -> Picker {
    let items = Effort::ALL
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let hint = match &chrome.effort_ladder {
                Some(map) if map[i] != *e => format!("→ {}", map[i].as_str()),
                _ => String::new(),
            };
            PickItem {
                label: e.as_str().to_string(),
                hint,
                id: e.as_str().to_string(),
            }
        })
        .collect();
    Picker::new("effort", items, "")
}

/// `/subagent` 第一层：三行设置，右列是**后端正在用的值**。
///
/// 值取自后端回报的 `SwarmLimits`（[`App::swarm_limits`]），不是客户端发出去的那个数，
/// 也不是把默认值再抄一份放在前端——抄一份就等于多一个会和后端对不上的地方。
/// 后端还没回报时显示 `—`：宁可说"还不知道"，也不要编一个数出来。
fn swarm_picker(app: &App) -> Picker {
    let current = app.swarm_limits();
    let show = |f: fn(crate::app::SwarmLimits) -> u32| match current {
        Some(l) => f(l).to_string(),
        None => "—".to_string(),
    };
    let items = vec![
        PickItem {
            label: "Max depth".into(),
            hint: format!("{}  child levels; main session = 0", show(|l| l.max_depth)),
            id: "depth".into(),
        },
        PickItem {
            label: "First-layer agents".into(),
            hint: format!(
                "{}  reusable identities; range 1–32",
                show(|l| l.root_limit)
            ),
            id: "root".into(),
        },
        PickItem {
            label: "Children per nested parent".into(),
            hint: format!(
                "{}  reusable identities per nested parent",
                show(|l| l.max_concurrent)
            ),
            id: "concurrency".into(),
        },
    ];
    Picker::new("subagent", items, "")
}

fn swarm_number(app: &App, setting: &str) -> Option<Overlay> {
    let current = app.swarm_limits();
    let (title, value, action) = match setting {
        "depth" => (
            "subagent · max depth (0–4294967295)",
            current.map_or(2, |l| l.max_depth),
            PickAction::SetSwarmDepth,
        ),
        "root" => (
            "subagent · first-layer agents (1–32)",
            current.map_or(3, |l| l.root_limit),
            PickAction::SetSwarmRoot,
        ),
        "concurrency" => (
            "subagent · children per parent (1–4294967295)",
            current.map_or(3, |l| l.max_concurrent),
            PickAction::SetSwarmConcurrency,
        ),
        _ => return None,
    };
    Some(Overlay::Number {
        title: title.into(),
        value: value.to_string(),
        action,
        replace: true,
        error: None,
    })
}

/// 数字输入和粘贴直接编辑当前行，不进入通用列表的筛选逻辑。
fn edit_selected_swarm_setting(app: &App, chrome: &mut Chrome) {
    if let Overlay::Pick {
        picker,
        action: PickAction::SetSwarm,
    } = &chrome.overlay
        && let Some(overlay) = picker.selected().and_then(|id| swarm_number(app, id))
    {
        chrome.overlay = overlay;
    }
}

/// 回到设置清单时保留当前行，后端回报刷新数值也不改变选择。
fn reopen_swarm_menu(app: &App, chrome: &mut Chrome) {
    let selected = match &chrome.overlay {
        Overlay::Number { action, .. } => match action {
            PickAction::SetSwarmDepth => Some("depth"),
            PickAction::SetSwarmRoot => Some("root"),
            PickAction::SetSwarmConcurrency => Some("concurrency"),
            _ => None,
        },
        Overlay::Pick {
            picker,
            action: PickAction::SetSwarm,
        } => picker.selected(),
        _ => None,
    };
    let mut picker = swarm_picker(app);
    if let Some(index) = picker
        .items
        .iter()
        .position(|item| Some(item.id.as_str()) == selected)
    {
        picker.sel = index;
    }
    chrome.overlay = Overlay::Pick {
        picker,
        action: PickAction::SetSwarm,
    };
}

/// 保存配额偏好并通知后端；清单数值按后端回报更新。
///
/// 显示的数来自后端（`SwarmLimits` 事件）而不是这里传出去的入参：后端会钳制
/// （层数封顶、并发至少 1），弹窗里必须显示钳制之后真正在用的数。
fn set_swarm(
    _app: &mut App,
    chrome: &mut Chrome,
    client: &mut ModuHandle,
    root_limit: Option<u32>,
    max_concurrent: Option<u32>,
    max_total: Option<u32>,
    max_depth: Option<u32>,
) {
    if let Some(n) = root_limit {
        chrome.swarm_root_limit = Some(n.clamp(1, 32));
    }
    if let Some(n) = max_concurrent {
        chrome.swarm_concurrency = Some(n);
    }
    if let Some(t) = max_total {
        chrome.swarm_total = Some(t);
    }
    if let Some(d) = max_depth {
        chrome.swarm_depth = Some(d);
    }
    if let Some(why) = save_settings(chrome) {
        chrome.toast(format!("subagent quota not saved: {why}"));
    } else {
        chrome.toast("subagent quota updated");
    }
    if let Some(session) = _app.active_tab().map(|t| t.session) {
        send(
            _app,
            client,
            Op::SetSwarm {
                session,
                root_limit,
                max_concurrent,
                max_total,
                max_depth,
            },
        );
    }
}

/// The saved model profiles as a picker.
/// 模型选择器。
///
/// `id` 是**档的名字**，不是模型 id：`deepseek` 与 `deepseek-openai` 两个档的模型 id 都是
/// `deepseek-flash`，按 model 认行会把后一个选成前一个。而"换成哪个档"本来就该按名字说
/// ——端点、密钥、协议都在档里，model id 只是其中一项。
fn model_picker(chrome: &Chrome) -> Picker {
    let has_codex_remote_models = chrome
        .models
        .iter()
        .any(|model| model.auth_mode == "codex_subscription" && model.name.starts_with("codex:"));
    let mut items: Vec<PickItem> = chrome
        .models
        .iter()
        .filter(|model| {
            !(has_codex_remote_models
                && model.auth_mode == "codex_subscription"
                && !model.saved
                && model.name.eq_ignore_ascii_case("codex-subscription"))
        })
        .map(|m| PickItem {
            label: format!(
                "{}{}",
                if m.active { "* " } else { "" },
                m.name
                    .strip_prefix("codex:")
                    .map(|model| format!("Codex · {model}"))
                    .unwrap_or_else(|| m.name.clone())
            ),
            hint: if m.ready {
                if m.name.starts_with("codex:") {
                    format!("{}  · account model", m.model)
                } else {
                    format!("{}  {}", m.model, m.base_url)
                }
            } else if m.auth_mode == "codex_subscription" {
                format!("{}  — run codex login", m.model)
            } else if m.saved {
                format!("{}  — no key yet", m.model)
            } else {
                format!("{}  — preset, saves on use", m.model)
            },
            id: m.name.clone(),
        })
        .collect();
    for g in &chrome.groups {
        let chain: Vec<String> = g
            .routes
            .iter()
            .map(|r| match &r.model {
                Some(m) => format!("{}@{m}", r.profile),
                None => r.profile.clone(),
            })
            .collect();
        items.push(PickItem {
            label: format!("{}[pool] {}", if g.active { "* " } else { "" }, g.name),
            hint: format!(
                "{}/{} ready · {} · {}",
                g.ready_count,
                g.total_count,
                g.strategy,
                chain.join(" → ")
            ),
            id: g.name.clone(),
        });
    }
    Picker::new("model", items, "")
}

fn pool_picker(chrome: &Chrome) -> Picker {
    let mut items: Vec<PickItem> = chrome
        .groups
        .iter()
        .map(|g| {
            let active_route = g
                .runtime_routes
                .iter()
                .find(|r| r.active)
                .map(|r| format!("active: {} ({})", r.label, r.model));
            let cooled = g
                .runtime_routes
                .iter()
                .filter(|r| r.cooldown_remaining_secs > 0)
                .count();
            let chain: Vec<String> = g
                .routes
                .iter()
                .map(|r| match &r.model {
                    Some(m) => format!("{}@{m}", r.profile),
                    None => r.profile.clone(),
                })
                .collect();
            let mut hint = format!(
                "{}/{} ready · {} · {}s",
                g.ready_count, g.total_count, g.strategy, g.cooldown_secs
            );
            if let Some(a) = active_route {
                hint.push_str(&format!(" · {a}"));
            }
            if cooled > 0 {
                hint.push_str(&format!(" · {cooled} cooling"));
            }
            hint.push_str(&format!(" · {}", chain.join(" → ")));
            PickItem {
                label: format!("{}{}", if g.active { "* " } else { "" }, g.name),
                hint,
                id: g.name.clone(),
            }
        })
        .collect();
    items.push(PickItem {
        label: "+ New subscription pool…".into(),
        hint: "Combine multiple API subscriptions & models with auto-failover".into(),
        id: "__new__".into(),
    });
    Picker::new("subscription pools", items, "")
}

/// The command menu as a picker, seeded with what is already typed.
fn slash_picker(input: &str, mcp_prompts: &[(String, String)]) -> Picker {
    let items = ui::SLASH
        .iter()
        .map(|(cmd, desc)| PickItem {
            label: (*cmd).to_string(),
            hint: (*desc).to_string(),
            id: (*cmd).to_string(),
        })
        // Prompts of connected MCP servers.
        .chain(mcp_prompts.iter().map(|(cmd, desc)| PickItem {
            label: cmd.clone(),
            hint: if desc.is_empty() {
                "(MCP)".to_string()
            } else {
                format!("{desc} (MCP)")
            },
            id: cmd.clone(),
        }))
        .collect();
    Picker::new("commands", items, ui::slash_query(input))
}

/// Rebuild an open `/mcp` list in place when the backend reports a change,
/// keeping the highlighted row.
fn refresh_mcp_overlay(app: &App, chrome: &mut Chrome) {
    let Overlay::Pick { picker, action } = &chrome.overlay else {
        return;
    };
    let fresh = match action {
        PickAction::McpList => Some(mcp_list_picker(app)),
        PickAction::McpAction => picker
            .items
            .first()
            .and_then(|i| i.id.strip_prefix("info:"))
            .and_then(|name| mcp_action_picker(app, name)),
        _ => None,
    };
    if let Some(mut fresh) = fresh {
        let action = *action;
        fresh.sel = picker.sel.min(fresh.items.len().saturating_sub(1));
        chrome.overlay = Overlay::Pick {
            picker: fresh,
            action,
        };
    }
}

/// Status glyph for an MCP server in `/mcp`.
fn mcp_icon(status: modu_protocol::McpStatus) -> &'static str {
    use modu_protocol::McpStatus::*;
    match status {
        Connected => "✔",
        Failed => "✘",
        NeedsAuth => "△",
        Connecting => "◌",
        Disabled => "○",
    }
}

fn mcp_status_word(status: modu_protocol::McpStatus) -> &'static str {
    use modu_protocol::McpStatus::*;
    match status {
        Connected => "connected",
        Failed => "failed",
        NeedsAuth => "needs login",
        Connecting => "connecting…",
        Disabled => "disabled",
    }
}

/// The `/mcp` list.
fn mcp_list_picker(app: &App) -> Picker {
    let mut items: Vec<PickItem> = app
        .mcp
        .iter()
        .map(|s| {
            let mut hint = vec![mcp_status_word(s.status).to_string()];
            if s.status == modu_protocol::McpStatus::Connected {
                hint.push(format!(
                    "{} tool{}",
                    s.tools.len(),
                    if s.tools.len() == 1 { "" } else { "s" }
                ));
                if !s.prompts.is_empty() {
                    hint.push(format!(
                        "{} prompt{}",
                        s.prompts.len(),
                        if s.prompts.len() == 1 { "" } else { "s" }
                    ));
                }
            }
            hint.push(s.scope.clone());
            if !s.transport.is_empty() {
                hint.push(s.transport.clone());
            }
            PickItem {
                label: format!("{} {}", mcp_icon(s.status), s.name),
                hint: hint.join(" · "),
                id: s.name.clone(),
            }
        })
        .collect();
    if items.is_empty() {
        items.push(PickItem {
            label: "No MCP servers configured".into(),
            hint: "add them to ~/.modu/mcp.json or the project's .mcp.json".into(),
            id: String::new(),
        });
    }
    Picker::new("MCP servers · Enter: actions · Esc: close", items, "")
}

/// One server's actions.
fn mcp_action_picker(app: &App, name: &str) -> Option<Picker> {
    let s = app.mcp.iter().find(|s| s.name == name)?;
    let mut items = Vec::new();
    let mut info = format!("{} {}", mcp_icon(s.status), mcp_status_word(s.status));
    if let Some(server) = &s.server {
        info.push_str(&format!(" · {server}"));
    }
    items.push(PickItem {
        label: info,
        hint: s.error.clone().unwrap_or_else(|| s.target.clone()),
        id: format!("info:{name}"),
    });
    if s.scope != "config" {
        items.push(if s.enabled {
            PickItem {
                label: "Disable".into(),
                hint: "disconnect and hide its tools (remembered)".into(),
                id: format!("toggle:{name}"),
            }
        } else {
            PickItem {
                label: "Enable".into(),
                hint: "connect and offer its tools (remembered)".into(),
                id: format!("toggle:{name}"),
            }
        });
    }
    if s.enabled {
        items.push(PickItem {
            label: "Reconnect".into(),
            hint: "restart the connection".into(),
            id: format!("reconnect:{name}"),
        });
    }
    if s.authenticated.is_some() {
        items.push(PickItem {
            label: "Authenticate".into(),
            hint: "log in with the browser (OAuth)".into(),
            id: format!("auth:{name}"),
        });
        if s.authenticated == Some(true) {
            items.push(PickItem {
                label: "Clear authentication".into(),
                hint: "forget the saved login".into(),
                id: format!("logout:{name}"),
            });
        }
    }
    if !s.tools.is_empty() {
        items.push(PickItem {
            label: format!("View tools ({})", s.tools.len()),
            hint: String::new(),
            id: format!("tools:{name}"),
        });
    }
    if !s.prompts.is_empty() {
        items.push(PickItem {
            label: format!("View prompts ({})", s.prompts.len()),
            hint: String::new(),
            id: format!("prompts:{name}"),
        });
    }
    items.push(PickItem {
        label: "Back".into(),
        hint: String::new(),
        id: "back".into(),
    });
    let mut p = Picker::new(format!("MCP · {name}"), items, "");
    p.sel = 1.min(p.items.len() - 1);
    Some(p)
}

fn mcp_items_picker(app: &App, name: &str, prompts: bool) -> Option<Picker> {
    let s = app.mcp.iter().find(|s| s.name == name)?;
    let list = if prompts { &s.prompts } else { &s.tools };
    let items = list
        .iter()
        .map(|t| PickItem {
            label: if prompts {
                format!(
                    "/mcp__{name}__{} {}",
                    t.name,
                    t.arguments
                        .iter()
                        .map(|a| match a.strip_suffix('?') {
                            Some(opt) => format!("[{opt}]"),
                            None => format!("<{a}>"),
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                )
                .trim_end()
                .to_string()
            } else {
                t.name.clone()
            },
            hint: t.description.lines().next().unwrap_or("").to_string(),
            id: name.to_string(),
        })
        .collect();
    Some(Picker::new(
        format!(
            "MCP · {name} · {} · Enter: back",
            if prompts { "prompts" } else { "tools" }
        ),
        items,
        "",
    ))
}

/// The prompts of connected servers, for the slash menu.
fn mcp_prompt_commands(app: &App) -> Vec<(String, String)> {
    app.mcp
        .iter()
        .filter(|s| s.status == modu_protocol::McpStatus::Connected)
        .flat_map(|s| {
            s.prompts.iter().map(move |p| {
                (
                    format!("/mcp__{}__{}", s.name, p.name),
                    p.description.lines().next().unwrap_or("").to_string(),
                )
            })
        })
        .collect()
}

/// Whether `text` is a command from the menu **with arguments after it**.
///
/// `submit` is what knows how to read those arguments (`/effort max`), so the
/// text has to reach it intact rather than being replaced by the bare command
/// the menu is completing.
fn is_command_with_args(text: &str) -> bool {
    let t = text.trim();
    match t.split_once(' ') {
        // MCP prompts take arguments too (`/mcp__gh__review 123`).
        Some((head, rest)) => {
            !rest.trim().is_empty()
                && (head.starts_with("/mcp__") || ui::SLASH.iter().any(|(c, _)| *c == head))
        }
        None => false,
    }
}

/// The command palette as a picker.
fn palette_picker() -> Picker {
    let items = ui::PALETTE
        .iter()
        .map(|(name, key, id)| PickItem {
            label: (*name).to_string(),
            hint: (*key).to_string(),
            id: (*id).to_string(),
        })
        .collect();
    Picker::new("command palette", items, "")
}

/// Switch the transcript view, return to the newest output, and remember it.
///
/// Switching returns to the newest output: an anchor names a row in *the view
/// it was measured in*, and the views have different rows — carrying it across
/// would land the reader somewhere arbitrary.
fn set_transcript_mode(app: &mut App, chrome: &mut Chrome, mode: TranscriptMode) {
    chrome.transcript = mode;
    if let Some(tab) = app.active_tab_mut() {
        tab.pane_mut().scroll_to_bottom();
    }
    let saved = save_settings(chrome);
    chrome.toast(match saved {
        Some(why) => format!("transcript {} (not saved: {why})", mode.label()),
        _ => format!("transcript {}", mode.label()),
    });
}

/// Persist the TUI preferences.
///
/// Both fields, always: a partial write (`..Default::default()`) would silently
/// reset whichever preference the caller was not changing.
fn save_settings(chrome: &Chrome) -> Option<String> {
    let Some(path) = chrome.settings_path.as_deref() else {
        return Some("settings path unavailable".into());
    };
    let s = UiSettings {
        transcript: crate::settings::TranscriptConfig {
            mode: chrome.transcript,
            view: chrome.view,
        },
        effort: chrome.effort.as_str().to_string(),
        auto_compact: crate::settings::UiSettings::auto_compact_field(chrome.auto_compact),
        swarm_root_limit: chrome.swarm_root_limit,
        swarm_concurrency: chrome.swarm_concurrency,
        swarm_total: chrome.swarm_total,
        swarm_depth: chrome.swarm_depth,
        theme: chrome.theme.clone(),
    };
    s.save(path).err().map(|e| e.to_string())
}

// 在创建会话和首次绘制前恢复配置，保存时复用同一路径。
fn load_settings(chrome: &mut Chrome, path: Option<PathBuf>) {
    chrome.settings_path = path;
    if let Some(path) = chrome.settings_path.as_deref() {
        let settings = UiSettings::load(path);
        chrome.transcript = settings.transcript.mode;
        chrome.view = settings.transcript.view;
        chrome.effort = settings.effort_level();
        chrome.auto_compact = settings.auto_compact_limit();
        chrome.swarm_root_limit = settings.swarm_root_limit.map(|n| n.clamp(1, 32));
        chrome.swarm_concurrency = settings.swarm_concurrency;
        chrome.swarm_total = settings.swarm_total;
        chrome.swarm_depth = settings.swarm_depth;
        if let Some(canon) = crate::theme::Theme::canonical_name(&settings.theme) {
            chrome.theme = canon.to_string();
        }
    }
}

fn theme_picker(chrome: &Chrome) -> Picker {
    let items: Vec<PickItem> = crate::theme::Theme::ALL
        .iter()
        .map(|(id, desc, _)| {
            let active = if *id == chrome.theme { " (active)" } else { "" };
            PickItem {
                label: format!("{id}{active}"),
                hint: (*desc).to_string(),
                id: (*id).to_string(),
            }
        })
        .collect();
    let sel = crate::theme::Theme::ALL
        .iter()
        .position(|(id, _, _)| *id == chrome.theme)
        .unwrap_or(0);
    let mut p = Picker::new("theme · ↑↓ live preview", items, "");
    p.sel = sel;
    p
}

fn set_theme(chrome: &mut Chrome, name: &str) {
    let Some(canon) = crate::theme::Theme::canonical_name(name) else {
        let names = crate::theme::Theme::ALL
            .iter()
            .map(|(id, _, _)| *id)
            .collect::<Vec<_>>()
            .join(", ");
        chrome.toast(format!("unknown theme `{name}` (available: {names})"));
        return;
    };
    chrome.theme = canon.to_string();
    if let Some(why) = save_settings(chrome) {
        chrome.toast(format!("theme {canon} (not saved: {why})"));
    } else {
        chrome.toast(format!("theme {canon}"));
    }
}

/// Change the effort level and tell the server.
///
/// Both halves in one function because a level that is only *displayed* is
/// exactly the defect being replaced: `chrome.effort` is what the picker shows
/// and what a new session inherits, `Op::SetEffort` is what makes the running
/// session obey.
fn set_effort(app: &mut App, chrome: &mut Chrome, client: &mut ModuHandle, e: Effort) {
    chrome.effort = e;
    // A stored preference that fails to save must not swallow the change.
    if let Some(why) = save_settings(chrome) {
        chrome.toast(format!("effort {} (not saved: {why})", e.as_str()));
    } else {
        chrome.toast(format!("effort {}", e.as_str()));
    }
    if let Some(session) = app.active_tab().map(|t| t.session) {
        send(
            app,
            client,
            Op::SetEffort {
                session,
                level: e.as_str().to_string(),
            },
        );
    }
}

fn maybe_open_slash(chrome: &mut Chrome, input: &str) {
    if input.starts_with('/') {
        if chrome.overlay == Overlay::None {
            chrome.overlay = Overlay::Pick {
                picker: slash_picker(input, &chrome.mcp_prompts),
                action: PickAction::RunSlash,
            };
        }
        return;
    }
    // The `/` was deleted, so the menu has nothing to complete.
    if matches!(
        chrome.overlay,
        Overlay::Pick {
            action: PickAction::RunSlash,
            ..
        }
    ) {
        chrome.overlay = Overlay::None;
    }
}

/// Ctrl+C，按"现在最该停的是什么"分三档：草稿 → 正在跑的那一轮 → 退出整个 TUI。
///
/// 单独一个函数是因为它有两个入口：没弹窗时的普通按键，以及**弹窗开着时**的通用刹车
/// （见 `handle_key_inner` 里那段）。
fn interrupt_or_clear(
    app: &mut App,
    chrome: &mut Chrome,
    client: &mut ModuHandle,
    quit_armed: &mut Option<Instant>,
) -> Flow {
    if let Some(tab) = app.active_tab() {
        if !tab.pane().input().is_empty() {
            active_pane(app, |p| p.clear_input());
            return Flow::Continue;
        }
        if matches!(
            tab.state(),
            TabState::Streaming | TabState::AwaitingApproval
        ) {
            let session = tab.session;
            if let Some(tab) = app.tab_for_mut(session) {
                tab.queue_paused = true;
            }
            send(app, client, Op::Interrupt { session });
            if let Some(pane) = app.pane_for(session) {
                pane.push_line("");
                pane.push_line("  → interrupt requested");
                pane.push_line("");
            }
            return Flow::Continue;
        }
    }
    arm_quit(quit_armed, chrome)
}

fn arm_quit(armed: &mut Option<Instant>, chrome: &mut Chrome) -> Flow {
    if let Some(t) = *armed
        && t.elapsed() < Duration::from_millis(1000)
    {
        return Flow::Quit;
    }
    *armed = Some(Instant::now());
    chrome.toast("press again to quit");
    Flow::Continue
}

fn arm_new(
    armed: &mut Option<Instant>,
    app: &mut App,
    chrome: &mut Chrome,
    client: &mut ModuHandle,
) -> Flow {
    if let Some(t) = *armed
        && t.elapsed() < Duration::from_millis(1000)
    {
        if let Some(tab) = app.active_tab_mut() {
            tab.queue_paused = true;
            tab.resetting = true;
            let session = tab.session;
            send(
                app,
                client,
                Op::ResetSession {
                    session,
                    model: chrome.next_model.clone(),
                },
            );
        }
        *armed = None;
        return Flow::Continue;
    }
    *armed = Some(Instant::now());
    chrome.toast("press Ctrl+N again to reset this session");
    Flow::Continue
}

fn open_selected_subagent(app: &App, chrome: &mut Chrome) {
    // 条带的最后一行——用户眼睛正盯着的那一个。记录顺序的"最后一个"= 最晚出生的，
    // 它在树里可能已经被排到中间去了。
    let rows = app.subagent_tree();
    if let Some(node) = rows.last() {
        chrome.viewing = Some(node.agent.id);
        chrome.focus = Focus::Scrollback;
    }
}

/// Drive whichever list is open.
///
/// One branch for all of them. Each list used to have its own copy of this —
/// and they had drifted: none clamped `sel`, so `Down` past the end left no row
/// highlighted and Enter did something different in each (the palette silently
/// did nothing; the slash menu **fell back to the raw composer text**, which is
/// how an unrecognised `/cmd` reached the model as chat).
fn handle_overlay(
    code: KeyCode,
    ctrl: bool,
    app: &mut App,
    chrome: &mut Chrome,
    client: &mut ModuHandle,
) -> Flow {
    if matches!(code, KeyCode::Char(c) if !ctrl && c.is_ascii_digit()) {
        edit_selected_swarm_setting(app, chrome);
    }
    if let Overlay::Number {
        title,
        mut value,
        action,
        mut replace,
        mut error,
    } = chrome.overlay.clone()
    {
        match code {
            KeyCode::Esc => {
                reopen_swarm_menu(app, chrome);
                return Flow::Continue;
            }
            KeyCode::Enter => {
                let valid = value.parse::<u32>().ok().filter(|n| {
                    if action == PickAction::SetSwarmDepth {
                        true
                    } else if action == PickAction::SetSwarmRoot {
                        (1..=32).contains(n)
                    } else {
                        *n > 0
                    }
                });
                if let Some(n) = valid {
                    return commit_pick(action, &n.to_string(), app, chrome, client);
                }
                error = Some(
                    if action == PickAction::SetSwarmDepth {
                        "Enter a whole number from 0 to 4294967295"
                    } else if action == PickAction::SetSwarmRoot {
                        "Enter a whole number from 1 to 32"
                    } else {
                        "Enter a whole number from 1 to 4294967295"
                    }
                    .into(),
                );
            }
            KeyCode::Char('u') if ctrl => {
                value.clear();
                replace = false;
                error = None;
            }
            KeyCode::Backspace | KeyCode::Delete => {
                value.pop();
                replace = false;
                error = None;
            }
            KeyCode::Char(c) if !ctrl => {
                if c.is_ascii_digit() {
                    if replace {
                        value.clear();
                        replace = false;
                    }
                    if value.len() < 10 {
                        value.push(c);
                    }
                    error = None;
                } else {
                    error = Some("Only whole numbers are accepted".into());
                }
            }
            _ => {}
        }
        chrome.overlay = Overlay::Number {
            title,
            value,
            action,
            replace,
            error,
        };
        return Flow::Continue;
    }
    // 表单**先分流**：下面那条 `let Overlay::Pick { .. } = … else { 关掉 }` 会把任何
    // 不是列表的弹窗当成"按任意键关闭"，表单的按键会连同 Esc 一起被它吃掉（`saving`
    // 态也清不掉）。
    if let Overlay::Setup(form) = &chrome.overlay {
        let mut form: SetupForm = (**form).clone();
        match form.handle(code, ctrl) {
            SetupAction::Editing => {}
            SetupAction::Cancel => {
                chrome.overlay = Overlay::None;
                return Flow::Continue;
            }
            SetupAction::Save(profile) => {
                let session = form.session;
                // 表单留在屏幕上（`saving` 态）等后端回话：存盘失败时错误要显示在**用户
                // 刚填的那张表里**，而不是把人赶出去、再让他重填一遍。
                chrome.overlay = Overlay::Setup(Box::new(form));
                send(app, client, Op::SaveModel { session, profile });
                return Flow::Continue;
            }
            SetupAction::Login => {
                let session = form.session;
                chrome.overlay = Overlay::Setup(Box::new(form));
                return Flow::CodexLogin { session };
            }
        }
        chrome.overlay = Overlay::Setup(Box::new(form));
        return Flow::Continue;
    }
    if let Overlay::PoolSetup(form) = &chrome.overlay {
        let mut form: PoolSetupForm = (**form).clone();
        match form.handle(code, ctrl) {
            PoolSetupAction::Editing => {}
            PoolSetupAction::Cancel => {
                chrome.overlay = Overlay::None;
                return Flow::Continue;
            }
            PoolSetupAction::Save(group) => {
                let session = form.session;
                chrome.overlay = Overlay::PoolSetup(Box::new(form));
                send(
                    app,
                    client,
                    Op::SaveModelGroup {
                        session,
                        group,
                        activate: true,
                    },
                );
                return Flow::Continue;
            }
        }
        chrome.overlay = Overlay::PoolSetup(Box::new(form));
        return Flow::Continue;
    }
    if matches!(code, KeyCode::Esc) {
        // Closes the list, leaves the draft. If that draft is an unrecognised
        // `/cmd`, `submit` refuses it rather than sending it to the model.
        chrome.overlay = Overlay::None;
        return Flow::Continue;
    }
    let Overlay::Pick { mut picker, action } = chrome.overlay.clone() else {
        // Help: any key dismisses it.
        chrome.overlay = Overlay::None;
        return Flow::Continue;
    };
    if action == PickAction::SetSwarm
        && matches!(
            code,
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
        )
    {
        return Flow::Continue;
    }
    if action == PickAction::SetModel && ctrl && matches!(code, KeyCode::Char('e' | 'd')) {
        if let Some(row) = picker
            .selected()
            .and_then(|id| chrome.models.iter().find(|m| m.name == id))
            .cloned()
            && let Some(tab) = app.active_tab()
        {
            let session = tab.session;
            if !row.saved {
                chrome.toast(
                    "Only saved profiles can be edited or deleted — use /model setup for presets",
                );
            } else if code == KeyCode::Char('e') {
                chrome.overlay = Overlay::Setup(Box::new(SetupForm::edit(session, row)));
            } else if row.active {
                chrome.toast(
                    "Active model is protected — switch to another model before deleting it",
                );
            } else {
                chrome.overlay = Overlay::Pick {
                    picker: Picker::new(
                        format!("Delete saved model `{}`?", row.name),
                        vec![
                            PickItem {
                                id: String::new(),
                                label: "Cancel".into(),
                                hint: "Keep this profile".into(),
                            },
                            PickItem {
                                id: row.name,
                                label: "Delete permanently".into(),
                                hint: "Remove the saved profile and its key".into(),
                            },
                        ],
                        "",
                    ),
                    action: PickAction::DeleteModel(session),
                };
            }
        }
        return Flow::Continue;
    }
    // 确认框不能靠搜索过滤掉默认取消项。
    if matches!(
        action,
        PickAction::DeleteModel(_) | PickAction::DeletePool(_)
    ) && matches!(code, KeyCode::Char(_) | KeyCode::Backspace)
    {
        return Flow::Continue;
    }
    if action == PickAction::ManagePool
        && ctrl
        && matches!(code, KeyCode::Char('n' | 'e' | 'd' | 'r'))
    {
        if let Some(tab) = app.active_tab() {
            let session = tab.session;
            match code {
                KeyCode::Char('n') => {
                    let mut form = PoolSetupForm::new(session);
                    form.set_context(chrome.models.clone(), chrome.groups.clone());
                    chrome.overlay = Overlay::PoolSetup(Box::new(form));
                    send(app, client, Op::ListModels { session });
                }
                KeyCode::Char('r') => {
                    send(
                        app,
                        client,
                        Op::RotateModelGroup {
                            session,
                            reset_cooldowns: false,
                        },
                    );
                    chrome.toast("Rotating active subscription pool…");
                }
                KeyCode::Char('e') => {
                    if let Some(group) = picker
                        .selected()
                        .and_then(|id| chrome.groups.iter().find(|g| g.name == id))
                        .cloned()
                    {
                        let mut form = PoolSetupForm::edit(session, group);
                        form.set_context(chrome.models.clone(), chrome.groups.clone());
                        chrome.overlay = Overlay::PoolSetup(Box::new(form));
                    }
                }
                KeyCode::Char('d') => {
                    if let Some(group) = picker
                        .selected()
                        .and_then(|id| chrome.groups.iter().find(|g| g.name == id))
                        .cloned()
                    {
                        if group.active {
                            chrome.toast(
                                "Active pool is protected — switch `/model` before deleting",
                            );
                        } else {
                            chrome.overlay = Overlay::Pick {
                                picker: Picker::new(
                                    format!("Delete subscription pool `{}`?", group.name),
                                    vec![
                                        PickItem {
                                            id: String::new(),
                                            label: "Cancel".into(),
                                            hint: "Keep this pool".into(),
                                        },
                                        PickItem {
                                            id: group.name,
                                            label: "Delete permanently".into(),
                                            hint: "Remove the saved failover pool (API profiles are kept)".into(),
                                        },
                                    ],
                                    "",
                                ),
                                action: PickAction::DeletePool(session),
                            };
                        }
                    }
                }
                _ => {}
            }
        }
        return Flow::Continue;
    }
    // The slash menu completes the composer, so its query *is* the composer
    // text — every edit goes there and is read back, rather than kept in two
    // places that can disagree.
    let slash = action == PickAction::RunSlash;
    let read_composer = |app: &App| -> String {
        app.active_tab()
            .map(|t| t.pane().input().to_string())
            .unwrap_or_default()
    };

    match code {
        KeyCode::Tab if slash => {
            // Tab always completes the first search result, never executes it.
            let first = slash_picker(&read_composer(app), &chrome.mcp_prompts)
                .selected()
                .map(str::to_string);
            if let Some(id) = first {
                let typed = read_composer(app);
                let args = typed
                    .trim_start()
                    .find(char::is_whitespace)
                    .map(|i| &typed.trim_start()[i..])
                    .unwrap_or(" ");
                if let Some(tab) = app.active_tab_mut() {
                    tab.pane_mut().clear_input();
                    tab.pane_mut().insert_str(&format!("{id}{args}"));
                }
                chrome.overlay = Overlay::None;
                chrome.focus = Focus::Prompt;
                return Flow::Continue;
            }
        }
        KeyCode::Left if slash => active_pane(app, |p| p.move_cursor_left()),
        KeyCode::Right if slash => active_pane(app, |p| p.move_cursor_right()),
        KeyCode::Home if slash => active_pane(app, |p| p.move_cursor_home()),
        KeyCode::End if slash => active_pane(app, |p| p.move_cursor_end()),
        KeyCode::Delete if action == PickAction::EditQueued => {
            if let Some(i) = picker.selected().and_then(|id| id.parse::<usize>().ok()) {
                if let Some(tab) = app.active_tab_mut() {
                    tab.queued.remove(i);
                }
                picker = queue_picker(app);
            }
        }
        KeyCode::Char('r') if ctrl && action == PickAction::EditQueued => {
            if let Some(tab) = app.active_tab_mut() {
                tab.queue_paused = false;
                let session = tab.session;
                if tab.state() == TabState::Error {
                    app.set_state(session, TabState::Idle);
                }
            }
            chrome.overlay = Overlay::None;
            return Flow::Continue;
        }
        KeyCode::Up | KeyCode::BackTab => picker.move_by(-1),
        KeyCode::Tab => picker.move_by(1),
        KeyCode::Down => picker.move_by(1),
        KeyCode::Backspace if slash => {
            let keep = match app.active_tab_mut() {
                Some(tab) => {
                    tab.pane_mut().backspace();
                    tab.pane().input().starts_with('/')
                }
                None => false,
            };
            if !keep {
                chrome.overlay = Overlay::None;
                return Flow::Continue;
            }
            picker.query = ui::slash_query(&read_composer(app));
            picker.reclamp();
        }
        KeyCode::Backspace => {
            picker.query.pop();
            picker.reclamp();
        }
        KeyCode::Char(c) if !ctrl && slash => {
            if let Some(tab) = app.active_tab_mut() {
                tab.pane_mut().insert_char(c);
            }
            picker.query = ui::slash_query(&read_composer(app));
            picker.reclamp();
        }
        KeyCode::Char(c) if !ctrl => {
            picker.query.push(c);
            picker.reclamp();
        }
        KeyCode::Enter => {
            // Rebuilt from the composer so the highlighted row is the one the
            // user is looking at: the stored query is not refreshed by a paste.
            if slash {
                picker.query = ui::slash_query(&read_composer(app));
                picker.reclamp();
            }
            // No match means **nothing happens**. Falling back to the raw text
            // is what let a typo become a chat message.
            let Some(id) = picker.selected().map(str::to_string) else {
                chrome.overlay = Overlay::None;
                return Flow::Continue;
            };
            chrome.overlay = Overlay::None;
            return commit_pick(action, &id, app, chrome, client);
        }
        _ => {}
    }
    chrome.overlay = Overlay::Pick { picker, action };
    Flow::Continue
}

/// 弹窗里按下回车：把选中那一行**落实**。
///
/// 单独一个函数，是为了测试能走和用户完全一样的这条路（`handle_overlay` 要一个
/// 终端事件，而"选了一行会发生什么"才是要断言的东西）。
fn commit_pick(
    action: PickAction,
    id: &str,
    app: &mut App,
    chrome: &mut Chrome,
    client: &mut ModuHandle,
) -> Flow {
    match action {
        PickAction::RunPalette => run_palette(id, app, chrome, client),
        PickAction::RunSlash => {
            // Arguments survive: `/effort off` is submitted as typed,
            // not replaced by the `/effort` the menu was completing.
            let typed = app
                .active_tab()
                .map(|t| t.pane().input().to_string())
                .unwrap_or_default();
            let send = if is_command_with_args(&typed) {
                typed.trim().to_string()
            } else {
                id.to_string()
            };
            if let Some(tab) = app.active_tab_mut() {
                tab.pane_mut().clear_input();
                tab.pane_mut().insert_str(&send);
            }
            submit(app, chrome, client)
        }
        PickAction::ResumeSession => {
            if let Some(session) = chrome.history_session
                && app.active_tab().is_some_and(|t| t.session == session)
            {
                if let Some(tab) = app.tab_for_mut(session) {
                    tab.resetting = true;
                    tab.queue_paused = true;
                }
                send(
                    app,
                    client,
                    Op::ResumeSession {
                        session,
                        id: id.to_string(),
                    },
                );
            }
            Flow::Continue
        }
        // 选中一行**就是**那次确认：文件路径不在输入框里手打，是从"这个会话改过、
        // 还能还原"的清单里挑的，挑中的那一个就是要还的那个。再弹一次"确定吗"
        // 只是把同一句话问两遍。
        PickAction::McpList => {
            if let Some(picker) = (!id.is_empty())
                .then(|| mcp_action_picker(app, id))
                .flatten()
            {
                chrome.overlay = Overlay::Pick {
                    picker,
                    action: PickAction::McpAction,
                };
            }
            Flow::Continue
        }
        PickAction::McpItems => {
            if let Some(picker) = mcp_action_picker(app, id) {
                chrome.overlay = Overlay::Pick {
                    picker,
                    action: PickAction::McpAction,
                };
            }
            Flow::Continue
        }
        PickAction::McpAction => {
            let Some(session) = app.active_tab().map(|t| t.session) else {
                return Flow::Continue;
            };
            let (verb, name) = id.split_once(':').unwrap_or((id, ""));
            let name = name.to_string();
            let reopen = |app: &App, chrome: &mut Chrome, name: &str| {
                if let Some(picker) = mcp_action_picker(app, name) {
                    chrome.overlay = Overlay::Pick {
                        picker,
                        action: PickAction::McpAction,
                    };
                }
            };
            match verb {
                "back" => {
                    chrome.overlay = Overlay::Pick {
                        picker: mcp_list_picker(app),
                        action: PickAction::McpList,
                    };
                }
                "toggle" => {
                    let enabled = !app.mcp.iter().any(|s| s.name == name && s.enabled);
                    send(
                        app,
                        client,
                        Op::SetMcpEnabled {
                            session,
                            name: name.clone(),
                            enabled,
                        },
                    );
                    chrome.toast(format!(
                        "MCP {name} {}",
                        if enabled { "enabled" } else { "disabled" }
                    ));
                    reopen(app, chrome, &name);
                }
                "reconnect" => {
                    send(
                        app,
                        client,
                        Op::McpReconnect {
                            session,
                            name: name.clone(),
                        },
                    );
                    chrome.toast(format!("reconnecting {name}"));
                    reopen(app, chrome, &name);
                }
                "auth" => {
                    send(
                        app,
                        client,
                        Op::McpAuthenticate {
                            session,
                            name: name.clone(),
                        },
                    );
                    chrome.toast(format!("{name}: finish the login in your browser"));
                    reopen(app, chrome, &name);
                }
                "logout" => {
                    send(
                        app,
                        client,
                        Op::McpLogout {
                            session,
                            name: name.clone(),
                        },
                    );
                    chrome.toast(format!("{name}: login cleared"));
                    reopen(app, chrome, &name);
                }
                "tools" | "prompts" => {
                    if let Some(picker) = mcp_items_picker(app, &name, verb == "prompts") {
                        chrome.overlay = Overlay::Pick {
                            picker,
                            action: PickAction::McpItems,
                        };
                    }
                }
                // The status row: nothing to do, stay on the menu.
                _ => reopen(app, chrome, &name),
            }
            Flow::Continue
        }
        PickAction::UndoFile => {
            if let Some(session) = app.active_tab().map(|t| t.session) {
                send(
                    app,
                    client,
                    Op::RestoreFile {
                        session,
                        path: id.to_string(),
                    },
                );
            }
            Flow::Continue
        }
        PickAction::EditQueued => {
            if let Some(tab) = app.active_tab_mut() {
                if !tab.pane().input().is_empty() {
                    chrome.toast("draft is not empty — send or clear it before recalling");
                } else if let Some(item) =
                    id.parse::<usize>().ok().and_then(|i| tab.queued.remove(i))
                {
                    // 显示用正文回草稿，附件表也跟着回：正文里只有短标签，
                    // 表丢了就换不回真路径。
                    tab.pane_mut().insert_str(&item.shown);
                    tab.pane_mut().restore_attachments(item.attachments);
                    chrome.focus = Focus::Prompt;
                }
            }
            Flow::Continue
        }
        // 选一行 = 让**后端**换成那个档（端点 + 密钥 + 模型一起换）。
        //
        // 以前这里只把 model id 记下来，等下次开会话再发——于是跨端点的档（如
        // `anthropic`）看起来选了，实际还发在旧端点上。而现在端点与密钥都归后端，
        // 只有它换得动。
        PickAction::DeleteModel(session) => {
            chrome.overlay = Overlay::Pick {
                picker: model_picker(chrome),
                action: PickAction::SetModel,
            };
            if !id.is_empty() {
                send(
                    app,
                    client,
                    Op::DeleteModel {
                        session,
                        name: id.to_string(),
                    },
                );
                chrome.toast(format!("Deleting saved model `{id}`…"));
            }
            Flow::Continue
        }
        PickAction::SetModel => {
            if let Some(session) = app.active_tab().map(|tab| tab.session) {
                send_model_switch(app, chrome, client, session, id);
            }
            Flow::Continue
        }
        PickAction::ManagePool => {
            if let Some(session) = app.active_tab().map(|tab| tab.session) {
                if id == "__new__" {
                    let mut form = PoolSetupForm::new(session);
                    form.set_context(chrome.models.clone(), chrome.groups.clone());
                    chrome.overlay = Overlay::PoolSetup(Box::new(form));
                    send(app, client, Op::ListModels { session });
                } else if !id.is_empty() {
                    send(
                        app,
                        client,
                        Op::UseModelGroup {
                            session,
                            name: id.to_string(),
                        },
                    );
                    chrome.toast(format!("Activating pool `{id}`…"));
                }
            }
            Flow::Continue
        }
        PickAction::DeletePool(session) => {
            chrome.overlay = Overlay::Pick {
                picker: pool_picker(chrome),
                action: PickAction::ManagePool,
            };
            if !id.is_empty() {
                send(
                    app,
                    client,
                    Op::DeleteModelGroup {
                        session,
                        name: id.to_string(),
                    },
                );
                chrome.toast(format!("Deleting pool `{id}`…"));
            }
            Flow::Continue
        }
        PickAction::SetEffort => {
            if let Some(e) = Effort::parse(id) {
                set_effort(app, chrome, client, e);
            }
            Flow::Continue
        }
        PickAction::SetTheme => {
            set_theme(chrome, id);
            Flow::Continue
        }
        // Enter 也可打开数字编辑器；直接输入或粘贴数字由输入分流处理。
        PickAction::SetSwarm => {
            if let Some(overlay) = swarm_number(app, id) {
                chrome.overlay = overlay;
            }
            Flow::Continue
        }
        // 改完一个值**回到设置清单**，而不是收掉整张弹窗：两个数往往要一起调，
        // 每改一个就退出去重开一次 `/subagent`，是把一次配置拆成三次。
        PickAction::SetSwarmRoot => {
            if let Ok(n) = id.parse::<u32>() {
                if (1..=32).contains(&n) {
                    set_swarm(app, chrome, client, Some(n), None, None, None);
                }
            }
            reopen_swarm_menu(app, chrome);
            Flow::Continue
        }
        PickAction::SetSwarmConcurrency => {
            if let Ok(n) = id.parse::<u32>() {
                set_swarm(app, chrome, client, None, Some(n), None, None);
            }
            reopen_swarm_menu(app, chrome);
            Flow::Continue
        }
        PickAction::SetSwarmTotal => {
            if let Ok(t) = id.parse::<u32>() {
                set_swarm(app, chrome, client, None, None, Some(t), None);
            }
            reopen_swarm_menu(app, chrome);
            Flow::Continue
        }
        PickAction::SetSwarmDepth => {
            if let Ok(d) = id.parse::<u32>() {
                set_swarm(app, chrome, client, None, None, None, Some(d));
            }
            reopen_swarm_menu(app, chrome);
            Flow::Continue
        }
    }
}

fn run_palette(id: &str, app: &mut App, chrome: &mut Chrome, client: &mut ModuHandle) -> Flow {
    match id {
        "palette" => {
            chrome.overlay = Overlay::Pick {
                picker: palette_picker(),
                action: PickAction::RunPalette,
            }
        }
        "model" => {
            chrome.overlay = Overlay::Pick {
                picker: model_picker(chrome),
                action: PickAction::SetModel,
            }
        }
        "tasks" => {
            chrome.tasks_open = !chrome.tasks_open;
            chrome.focus = if chrome.tasks_open {
                Focus::Tasks
            } else {
                Focus::Prompt
            };
        }
        "new" => {
            if let Some(tab) = app.active_tab_mut() {
                tab.queue_paused = true;
                tab.resetting = true;
                let session = tab.session;
                send(
                    app,
                    client,
                    Op::ResetSession {
                        session,
                        model: chrome.next_model.clone(),
                    },
                );
            }
        }
        "help" => chrome.overlay = Overlay::Help,
        "yolo" => toggle_yolo(app, client),
        "toggle-transcript" => {
            let next = chrome.transcript.toggled();
            set_transcript_mode(app, chrome, next);
        }
        "prompt" => chrome.focus = Focus::Prompt,
        // Shift+Enter retains the single-message interjection. The queue
        // batch has a separate palette action matching Ctrl+Enter.
        "interject" => {
            chrome.focus = Focus::Prompt;
            return interject(app, chrome, client);
        }
        "send-queued" => return force_send_queued(app, chrome, client),
        "quit" => return Flow::Quit,
        _ => {}
    }
    Flow::Continue
}

// 发送后立即反馈，但模型名称只能在后端确认后更新，不能把入队误报成切换成功。
fn send_model_switch(
    app: &mut App,
    chrome: &mut Chrome,
    client: &mut ModuHandle,
    session: u64,
    name: &str,
) {
    if send(
        app,
        client,
        Op::UseModel {
            session,
            name: name.to_string(),
        },
    ) {
        chrome.toast(format!("Switching to `{name}`…"));
    } else {
        chrome.toast("Model switch not sent — connection unavailable");
    }
}

fn parse_tui_pool_set(args: &str) -> Result<modu_protocol::ModelGroupView, String> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let Some((name, rest)) = tokens.split_first() else {
        return Err(
            "usage: /pool set <name> <profile[@model]>... [--apis a,b] [--models m1,m2] [--strategy sticky|priority] [--cooldown 1800]"
                .into(),
        );
    };
    let name = name.trim();
    if name.is_empty() || name.starts_with('-') {
        return Err("pool name must come first (e.g. `/pool set go-pool sub1 sub2`)".into());
    }
    let split_csv = |raw: &str| -> Vec<String> {
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };
    let mut apis: Vec<String> = Vec::new();
    let mut models: Vec<String> = Vec::new();
    let mut strategy = "sticky".to_string();
    let mut cooldown_secs: u64 = 1800;
    let mut i = 0;
    while i < rest.len() {
        let tok = rest[i];
        if let Some(val) = tok.strip_prefix("--apis=") {
            apis.extend(split_csv(val));
        } else if tok == "--apis" {
            let Some(val) = rest.get(i + 1) else {
                return Err("--apis expects a comma-separated list of profile names".into());
            };
            apis.extend(split_csv(val));
            i += 1;
        } else if let Some(val) = tok.strip_prefix("--models=") {
            models.extend(split_csv(val));
        } else if tok == "--models" {
            let Some(val) = rest.get(i + 1) else {
                return Err("--models expects a comma-separated list of model ids".into());
            };
            models.extend(split_csv(val));
            i += 1;
        } else if let Some(val) = tok.strip_prefix("--strategy=") {
            let s = val.trim().to_ascii_lowercase();
            if !matches!(s.as_str(), "sticky" | "priority") {
                return Err(format!(
                    "unknown strategy `{val}` (expected `sticky` or `priority`)"
                ));
            }
            strategy = s;
        } else if tok == "--strategy" {
            let Some(val) = rest.get(i + 1) else {
                return Err("--strategy expects `sticky` or `priority`".into());
            };
            let s = val.trim().to_ascii_lowercase();
            if !matches!(s.as_str(), "sticky" | "priority") {
                return Err(format!(
                    "unknown strategy `{val}` (expected `sticky` or `priority`)"
                ));
            }
            strategy = s;
            i += 1;
        } else if let Some(val) = tok.strip_prefix("--cooldown=") {
            cooldown_secs = val
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|v| *v > 0)
                .ok_or_else(|| format!("invalid cooldown `{val}`"))?;
        } else if tok == "--cooldown" {
            let Some(val) = rest.get(i + 1) else {
                return Err("--cooldown expects seconds".into());
            };
            cooldown_secs = val
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|v| *v > 0)
                .ok_or_else(|| format!("invalid cooldown `{val}`"))?;
            i += 1;
        } else if tok.starts_with("--") {
            return Err(format!("unknown option `{tok}`"));
        } else {
            apis.extend(split_csv(tok));
        }
        i += 1;
    }

    let mut routes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if models.is_empty() {
        for raw in apis {
            let (profile, model) = match raw.split_once('@') {
                Some((p, m)) => (
                    p.trim().to_string(),
                    (!m.trim().is_empty()).then(|| m.trim().to_string()),
                ),
                None => (raw, None),
            };
            if profile.is_empty() {
                continue;
            }
            let key = (
                profile.to_ascii_lowercase(),
                model.as_deref().unwrap_or("").to_ascii_lowercase(),
            );
            if seen.insert(key) {
                routes.push(modu_protocol::GroupRouteView { profile, model });
            }
        }
    } else {
        for model in &models {
            for raw in &apis {
                let profile = raw.split_once('@').map(|(p, _)| p).unwrap_or(raw).trim();
                if profile.is_empty() {
                    continue;
                }
                let key = (profile.to_ascii_lowercase(), model.to_ascii_lowercase());
                if seen.insert(key) {
                    routes.push(modu_protocol::GroupRouteView {
                        profile: profile.to_string(),
                        model: Some(model.clone()),
                    });
                }
            }
        }
    }
    if routes.is_empty() {
        return Err("pool needs at least one route (e.g. `/pool set go-pool sub1 sub2`)".into());
    }
    Ok(modu_protocol::ModelGroupView {
        name: name.to_string(),
        total_count: routes.len(),
        ready_count: routes.len(),
        routes,
        cooldown_secs,
        strategy,
        active: false,
        switches: 0,
        runtime_routes: Vec::new(),
    })
}

/// Send a request and reflect failure onto the connection state immediately.
///
/// [`ModuHandle::send`] returns `bool`, and five of the original six call
/// sites dropped it: after the connection died, Ctrl-T / Ctrl-W / approval /
/// interrupt all failed silently while the status bar still said "connected",
/// so the user thought the action took effect.
fn send(app: &mut App, client: &mut ModuHandle, op: Op) -> bool {
    let sent = client.send(op);
    if !sent {
        app.set_connected(false);
    }
    sent
}

/// Goal commands and an already-running backend goal share the normal turn lifecycle.
fn mark_goal_running(app: &mut App, session: modu_protocol::SessionId) {
    if matches!(
        app.state_of(session),
        Some(TabState::Streaming | TabState::AwaitingApproval)
    ) {
        return;
    }
    if let Some(pane) = app.pane_for(session) {
        pane.mark_turn_start();
    }
    app.set_state(session, TabState::Streaming);
}

/// When switching to a frozen tab, refetch history from the server.
///
/// Freezing (`App::enforce_buffer_budget`) clears the line buffer and sets
/// `buffered = false`, but **nothing set it back**. `Op::GetWindow` was
/// already implemented (fully usable on the server side, and the TUI handles
/// `Event::Window`) — nobody ever sent it. The result was a permanently blank
/// frozen tab: the user could still send messages and the session was really
/// running, but output landed in a pane that was not rendered — on screen it
/// looked like "pressing Enter did nothing".
fn refill_if_frozen(app: &mut App, client: &mut ModuHandle) {
    let Some(tab) = app.active_tab() else {
        return;
    };
    if tab.is_buffered() {
        return;
    }
    let session = tab.session;
    let index = app.active_index();
    // Unfreeze before sending: the reply is async, and switching back in the
    // meantime would refetch twice.
    app.mark_buffered(index);
    send(
        app,
        client,
        Op::GetWindow {
            session,
            from: 0,
            len: usize::MAX,
        },
    );
}

/// Move the tasks-pane highlight, clamped to the children that exist.
///
/// The highlight used to run off the end of the list and stay there, which is
/// why the pane opened the wrong child; clamping on every step is cheaper than
/// remembering to re-clamp at every use.
fn step_subagent(app: &App, chrome: &mut Chrome, up: bool) {
    let last = app.subagent_tree().len().saturating_sub(1);
    let cur = chrome.subagent_sel.unwrap_or(0);
    chrome.subagent_sel = Some(if up {
        cur.saturating_sub(1)
    } else {
        (cur + 1).min(last)
    });
}

fn active_pane(app: &mut App, f: impl FnOnce(&mut crate::pane::Pane)) {
    if let Some(tab) = app.active_tab_mut() {
        f(tab.pane_mut());
    }
}

/// Move the caret one wrapped row inside the draft.
///
/// `false` means the draft has no row that way, which is the caller's signal to
/// treat the key as "scroll the transcript" — what Up/Down meant before the
/// composer could hold more than one row.
fn composer_move(app: &mut App, up: bool) -> bool {
    // Wrapped against the same width `ui` sizes the block with: the terminal
    // minus the block's two borders and the `❯ ` prefix. Measured here rather
    // than stored because a stale width would move the caret to a row the text
    // was not wrapped onto.
    let Ok((cols, _)) = crossterm::terminal::size() else {
        return false;
    };
    let width = cols.saturating_sub(4).max(1) as usize;
    let Some(tab) = app.active_tab_mut() else {
        return false;
    };
    let pane = tab.pane_mut();
    match crate::composer::move_vertical(pane.input(), pane.cursor(), width, up) {
        Some(next) => {
            pane.set_cursor(next);
            true
        }
        None => false,
    }
}

fn toggle_yolo(app: &mut App, client: &mut ModuHandle) {
    if let Some(tab) = app.active_tab() {
        let op = Op::SetYolo {
            session: tab.session,
            enabled: !tab.yolo,
        };
        send(app, client, op);
    }
}

fn history_age(updated_at_ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let seconds = now.saturating_sub(updated_at_ms / 1000);
    if seconds < 60 {
        "now".into()
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86400 {
        format!("{}h ago", seconds / 3600)
    } else {
        format!("{}d ago", seconds / 86400)
    }
}

fn queue_picker(app: &App) -> Picker {
    let items = app
        .active_tab()
        .map(|tab| {
            tab.queued
                .iter()
                .enumerate()
                .map(|(i, item)| PickItem {
                    id: i.to_string(),
                    label: format!("{}. {}", i + 1, item.shown),
                    hint: String::new(),
                })
                .collect()
        })
        .unwrap_or_default();
    Picker::new("queued messages", items, "")
}

/// Expand each attachment before combining: separate items may reuse the same
/// `[Image #1]` label for different paths.
fn queued_batch_text(items: &[crate::app::Queued]) -> String {
    if items.len() == 1 {
        return crate::attach::expand(&items[0].shown, &items[0].attachments)
            .trim()
            .to_string();
    }
    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            format!(
                "[Queued message {}/{}]\n{}",
                index + 1,
                items.len(),
                crate::attach::expand(&item.shown, &item.attachments).trim()
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Send the active tab's entire queue in one backend request. Keep the queue
/// intact until the transport accepts it, and leave the unsent draft alone.
fn force_send_queued(app: &mut App, chrome: &mut Chrome, client: &mut ModuHandle) -> Flow {
    if chrome.viewing.is_some()
        || !matches!(
            &chrome.overlay,
            Overlay::None
                | Overlay::Pick {
                    action: PickAction::EditQueued,
                    ..
                }
        )
    {
        chrome.toast("close the current dialog before sending queued messages");
        return Flow::Continue;
    }
    if !app.is_connected() {
        chrome.toast("not connected — queued messages were kept");
        return Flow::Continue;
    }
    let Some(tab) = app.active_tab() else {
        return Flow::Continue;
    };
    if tab.resetting {
        chrome.toast("starting new conversation · queued messages were kept");
        return Flow::Continue;
    }
    if tab.queued.is_empty() {
        chrome.toast("queue is empty · use Shift+Enter to interject the draft");
        return Flow::Continue;
    }
    let session = tab.session;
    let busy = matches!(
        tab.state(),
        TabState::Streaming | TabState::AwaitingApproval
    );
    let items: Vec<_> = tab.queued.iter().cloned().collect();
    let text = queued_batch_text(&items);
    if text.is_empty() {
        chrome.toast("queued messages are empty · nothing sent");
        return Flow::Continue;
    }
    let op = if busy {
        Op::Interject { session, text }
    } else {
        Op::SendMessage { session, text }
    };
    if !client.send(op) {
        app.set_connected(false);
        app.set_state(session, TabState::Error);
        chrome.toast("queue send failed · every queued message was kept");
        return Flow::Continue;
    }
    if !busy {
        app.begin_user_message(session);
    }
    let tab = app.tab_for_mut(session).expect("active tab still exists");
    tab.queued.clear();
    tab.queue_paused = false;
    tab.interjected = busy;
    tab.pane_mut().begin_turn();
    for (index, item) in items.iter().enumerate() {
        let label = if items.len() == 1 {
            format!("› {}", item.shown)
        } else {
            format!("› [{}/{}] {}", index + 1, items.len(), item.shown)
        };
        tab.pane_mut().push_line(label);
        // 附件说明行排在正文之后（`└ [Image #1]` 脚注）。
        tab.pane_mut().push_attachment_lines(&item.attachments);
        tab.pane_mut().push_line("");
    }
    tab.pane_mut().mark_user_message_sent();
    tab.pane_mut().mark_turn_start();
    tab.pane_mut().scroll_to_bottom();
    app.set_state(session, TabState::Streaming);
    chrome.overlay = Overlay::None;
    chrome.toast(format!("sending {} queued messages together", items.len()));
    Flow::Continue
}

fn dispatch_queued(app: &mut App, chrome: &Chrome, client: &mut ModuHandle) {
    if !app.is_connected() {
        return;
    }
    let held = if matches!(
        chrome.overlay,
        Overlay::Pick {
            action: PickAction::EditQueued,
            ..
        }
    ) {
        app.active_tab().map(|t| t.session)
    } else {
        None
    };
    let sessions: Vec<_> = app
        .tabs()
        .iter()
        .filter(|t| {
            t.state() == TabState::Idle
                && !t.queue_paused
                && !t.queued.is_empty()
                && Some(t.session) != held
        })
        .map(|t| t.session)
        .collect();
    for session in sessions {
        let tab = app.tab_for_mut(session).unwrap();
        let item = tab.queued.front().unwrap().clone();
        // 真路径在这一刻才换回来——队列里存的始终是显示用正文 + 附件表。
        let text = crate::attach::expand(&item.shown, &item.attachments);
        if !client.send(Op::SendMessage {
            session,
            text: text.clone(),
        }) {
            app.set_connected(false);
            app.set_state(session, TabState::Error);
            break;
        }
        tab.queued.pop_front();
        app.begin_user_message(session);
        let tab = app.tab_for_mut(session).unwrap();
        tab.pane_mut().begin_turn();
        tab.pane_mut().push_line(format!("› {}", item.shown));
        tab.pane_mut().push_attachment_lines(&item.attachments);
        tab.pane_mut().push_line("");
        tab.pane_mut().mark_user_message_sent();
        tab.pane_mut().mark_turn_start();
        app.set_state(session, TabState::Streaming);
    }
}

/// 强制插队：把这条消息**立刻**送进去，正在跑的那一轮被换掉。
///
/// 取哪一条：草稿优先（那是用户此刻手上这句），草稿空着就取队首那条——队列里排着的
/// 本来就是"等着发"的，插队就是让它别等了。
///
/// 只有**正在跑**的时候才叫插队。空闲时没有队可插，这里就是一次普通发送（连斜杠
/// 命令都还按命令走）：否则同一个键会在空屏幕上做出一个"打断"的动作。
fn interject(app: &mut App, chrome: &mut Chrome, client: &mut ModuHandle) -> Flow {
    if !app.is_connected() {
        chrome.toast("not connected — reconnecting; your draft is kept".to_string());
        return Flow::Continue;
    }
    let Some(tab) = app.active_tab() else {
        return Flow::Continue;
    };
    if tab.resetting {
        chrome.toast("starting new conversation · draft kept");
        return Flow::Continue;
    }
    if !matches!(
        tab.state(),
        TabState::Streaming | TabState::AwaitingApproval
    ) {
        return submit(app, chrome, client);
    }
    let session = tab.session;
    // 斜杠命令是**本地**的：为执行一条命令去打断一次生成没有意义。交给 `submit`
    // 走它自己那套（认识的就执行、不认识的明说），别把 `/exit` 当聊天发出去。
    if tab.pane().input().trim_start().starts_with('/') {
        return submit(app, chrome, client);
    }
    let (shown, attachments, from_queue) = {
        let tab = app.active_tab_mut().expect("checked above");
        let (draft, attachments) = tab.pane_mut().take_draft();
        let draft = draft.trim().to_string();
        if !draft.is_empty() {
            (draft, attachments, false)
        } else if let Some(item) = tab.queued.front() {
            (item.shown.clone(), item.attachments.clone(), true)
        } else {
            chrome.toast("nothing to interject · the draft and the queue are both empty");
            return Flow::Continue;
        }
    };
    // 真路径在这一刻才换回来，与 `dispatch_queued` 同一条规矩：队列/草稿里存的
    // 始终是显示用正文 + 附件表。
    let text = crate::attach::expand(&shown, &attachments)
        .trim()
        .to_string();
    if text.is_empty() {
        chrome.toast("nothing to interject · that message is empty");
        return Flow::Continue;
    }
    // 一次操作，不是一个 `Interrupt` 接一个 `SendMessage`：两步之间会话是"停了、
    // 还没开跑"的，界面会在那一瞬闪回 Idle，用户看到的是消息发出去但什么都没发生。
    if !client.send(Op::Interject { session, text }) {
        // 发不出去就放回原处：草稿回输入框，队列里那条**留在队列里**（`pop` 在
        // 成功之后才做），一条都不会丢。
        if !from_queue && let Some(pane) = app.pane_for(session) {
            pane.insert_str(&shown);
            pane.restore_attachments(attachments);
        }
        app.set_state(session, TabState::Error);
        app.set_connected(false);
        return Flow::Continue;
    }
    let Some(tab) = app.tab_for_mut(session) else {
        return Flow::Continue;
    };
    if from_queue {
        tab.queued.pop_front();
    }
    // 后端接下来会先发一个 `Interrupted`（那一轮被换掉了），前端靠这一格认出
    // "是自己按的插队键"，而不是用户按 Esc 停的——两件事对队列的处理相反。
    tab.interjected = true;
    // 本地这一行照常落下：用户要立刻看到自己那句话进去了，而不是等后端回话。
    tab.pane_mut().begin_turn();
    tab.pane_mut().push_line(format!("› {shown}"));
    tab.pane_mut().push_attachment_lines(&attachments);
    tab.pane_mut().push_line("");
    tab.pane_mut().mark_user_message_sent();
    tab.pane_mut().mark_turn_start();
    tab.pane_mut().scroll_to_bottom();
    app.set_state(session, TabState::Streaming);
    Flow::Continue
}

/// Submit the current tab's input. `Flow::Quit` means the user asked to leave the TUI.
fn submit(app: &mut App, chrome: &mut Chrome, client: &mut ModuHandle) -> Flow {
    // 断线时**不能**把草稿吃进去：`send` 会返回 false，消息就这么消失了，而用户
    // 看到的是自己那句话不见了、屏幕上什么都没发生。留在输入框里，明说为什么。
    if !app.is_connected() {
        chrome.toast("not connected — reconnecting; your draft is kept".to_string());
        return Flow::Continue;
    }
    let Some(tab) = app.active_tab_mut() else {
        return Flow::Continue;
    };
    if tab.resetting {
        chrome.toast("starting new conversation · draft kept");
        return Flow::Continue;
    }
    // 取草稿：`shown` 是用户看到的（附件是短标签），`text` 是发给代理的
    // （附件换回真路径——模型拿到 `[Image #1]` 是不知道那是哪个文件的）。
    let (shown, attachments) = tab.pane_mut().take_draft();
    let shown = shown.trim().to_string();
    let text = crate::attach::expand(&shown, &attachments)
        .trim()
        .to_string();
    if text.is_empty() {
        return Flow::Continue;
    }
    // 命令只按**用户写的那句话**匹配，不按展开后的正文：拖进来的文件展开后
    // 正文以 `/Users/…` 开头，拿它去匹配命令会把「拖个文件、再问一句」当成
    // 斜杠命令，消息被本地吞掉——这是这个功能最容易踩、也最难看出来的一脚。
    let cmd: &str = if attachments.is_empty() {
        text.as_str()
    } else {
        ""
    };
    let session = tab.session;

    // 欢迎页标识属于**会话开头**：普通消息、`/goal`、`/research` 和本地命令
    // 各有各的分支，但第一条交互落地前都应先把标识排进消息区，否则走了哪个
    // 分支，LOGO 就在哪个分支消失。`push_banner` 只在消息区为空时生效，
    // 后续消息不会重复补。
    tab.pane_mut()
        .push_banner(&chrome.cwd, &chrome.model_label, chrome.effort.as_str());

    if cmd == "/session" || cmd == "/resume" {
        send(app, client, Op::ListSessions { session });
        return Flow::Continue;
    }
    if let Some(id) = cmd
        .strip_prefix("/session ")
        .or_else(|| cmd.strip_prefix("/resume "))
    {
        tab.resetting = true;
        tab.queue_paused = true;
        send(
            app,
            client,
            Op::ResumeSession {
                session,
                id: id.trim().into(),
            },
        );
        return Flow::Continue;
    }
    if cmd == "/clear" {
        tab.pane_mut().clear_output();
        chrome.toast("display cleared · conversation context kept");
        return Flow::Continue;
    }
    // Ctrl+N arms then confirms on a second press, because it is one keystroke
    // among many and a misfire costs a session. Typing `/new` is already
    // deliberate, so this fires on the first.
    if cmd == "/new" {
        tab.queue_paused = true;
        tab.resetting = true;
        send(
            app,
            client,
            Op::ResetSession {
                session,
                model: chrome.next_model.clone(),
            },
        );
        return Flow::Continue;
    }

    // Reboot is handled by the launcher, not the backend: the launcher restores
    // the terminal, replaces this process with the newest binary at the same
    // path, and asks the new process to resume this tab's exact log.
    if cmd == "/reboot" {
        let Some(id) = tab.persistent_id.clone() else {
            chrome.toast("reboot unavailable · session identity has not arrived");
            return Flow::Continue;
        };
        if !tab.queued.is_empty() {
            chrome.toast("reboot cancelled · send or clear queued messages first");
            return Flow::Continue;
        }
        if matches!(
            tab.state(),
            TabState::Streaming | TabState::AwaitingApproval
        ) {
            chrome.reboot_pending = Some(id);
            chrome.toast("reboot queued · waiting for the current turn to finish");
            return Flow::Continue;
        }
        return Flow::Reboot { id };
    }

    // `/exit` also comes through here: the user wants to leave the whole TUI.
    //
    // Must return `Flow::Quit` so the event loop can wind down itself —
    // **must not** `std::process::exit`: `process::exit` skips destructors,
    // so `TerminalGuard`'s `ratatui::restore()` never runs, the process dies
    // in raw mode with the alternate screen, and the user's terminal is
    // wrecked. Measured: entered the alternate screen 1 time, left 0 times —
    // exit code still 0, looks fine.
    if cmd == "/exit" || cmd == "/quit" {
        return Flow::Quit;
    }
    if cmd == "/help" {
        chrome.overlay = Overlay::Help;
        return Flow::Continue;
    }
    if cmd == "/pool"
        || cmd.starts_with("/pool ")
        || cmd == "/model pool"
        || cmd.starts_with("/model pool ")
    {
        let sub = cmd
            .strip_prefix("/model pool")
            .or_else(|| cmd.strip_prefix("/pool"))
            .unwrap_or("")
            .trim();
        if sub.is_empty() {
            chrome.overlay = Overlay::Pick {
                picker: pool_picker(chrome),
                action: PickAction::ManagePool,
            };
            send(app, client, Op::ListModelGroups { session });
            return Flow::Continue;
        }
        if sub == "setup" || sub.starts_with("setup ") {
            let preset = sub.strip_prefix("setup").unwrap_or("").trim();
            let mut form = if let Some(existing) = chrome
                .groups
                .iter()
                .find(|g| !preset.is_empty() && g.name.eq_ignore_ascii_case(preset))
                .cloned()
            {
                PoolSetupForm::edit(session, existing)
            } else {
                let mut f = PoolSetupForm::new(session);
                if !preset.is_empty() {
                    f.sel = pool_setup::NAME;
                    f.paste(preset);
                }
                f
            };
            form.set_context(chrome.models.clone(), chrome.groups.clone());
            chrome.overlay = Overlay::PoolSetup(Box::new(form));
            send(app, client, Op::ListModels { session });
            send(app, client, Op::ListModelGroups { session });
            return Flow::Continue;
        }
        if sub == "status" {
            send(app, client, Op::ListModelGroups { session });
            if let Some(pane) = app.pane_for(session) {
                if chrome.groups.is_empty() {
                    pane.push_line("[no subscription pools loaded yet — run `/pool setup` or `/pool set <name> <api1> <api2>`]");
                } else {
                    for g in &chrome.groups {
                        let mark = if g.active { "*" } else { " " };
                        pane.push_line(format!(
                            "{mark} pool `{}`  [{}/{} ready · {} · {}s · switches={}]",
                            g.name,
                            g.ready_count,
                            g.total_count,
                            g.strategy,
                            g.cooldown_secs,
                            g.switches
                        ));
                        for (i, r) in g.runtime_routes.iter().enumerate() {
                            let rmark = if r.active { "▸" } else { " " };
                            let health = if !r.ready {
                                "not ready".to_string()
                            } else if r.cooldown_remaining_secs > 0 {
                                format!(
                                    "cooldown {}s ({})",
                                    r.cooldown_remaining_secs,
                                    r.last_reason.as_deref().unwrap_or("limited")
                                )
                            } else if r.active {
                                "active".to_string()
                            } else {
                                "standby".to_string()
                            };
                            pane.push_line(format!(
                                "   {rmark} {}. {} ({})  [{health}]",
                                i + 1,
                                r.label,
                                r.model
                            ));
                        }
                    }
                }
                pane.push_line("");
                pane.scroll_to_bottom();
            }
            return Flow::Continue;
        }
        if let Some(rest) = sub.strip_prefix("set ") {
            match parse_tui_pool_set(rest) {
                Ok(group) => {
                    let name = group.name.clone();
                    send(
                        app,
                        client,
                        Op::SaveModelGroup {
                            session,
                            group,
                            activate: true,
                        },
                    );
                    chrome.toast(format!("Saving & activating pool `{name}`…"));
                }
                Err(msg) => {
                    if let Some(pane) = app.pane_for(session) {
                        pane.push_line(format!("[pool error: {msg}]"));
                        pane.push_line("");
                        pane.scroll_to_bottom();
                    }
                    chrome.toast(msg);
                }
            }
            return Flow::Continue;
        }
        if let Some(name) = sub.strip_prefix("use ") {
            let name = name.trim();
            if !name.is_empty() {
                send(
                    app,
                    client,
                    Op::UseModelGroup {
                        session,
                        name: name.to_string(),
                    },
                );
                chrome.toast(format!("Activating pool `{name}`…"));
            }
            return Flow::Continue;
        }
        if sub == "next" || sub == "rotate" {
            send(
                app,
                client,
                Op::RotateModelGroup {
                    session,
                    reset_cooldowns: false,
                },
            );
            chrome.toast("Rotating active subscription pool…");
            return Flow::Continue;
        }
        if sub == "reset" {
            send(
                app,
                client,
                Op::RotateModelGroup {
                    session,
                    reset_cooldowns: true,
                },
            );
            chrome.toast("Clearing subscription pool cooldowns…");
            return Flow::Continue;
        }
        if let Some(name) = sub
            .strip_prefix("delete ")
            .or_else(|| sub.strip_prefix("rm "))
        {
            let name = name.trim();
            if !name.is_empty() {
                send(
                    app,
                    client,
                    Op::DeleteModelGroup {
                        session,
                        name: name.to_string(),
                    },
                );
                chrome.toast(format!("Deleting pool `{name}`…"));
            }
            return Flow::Continue;
        }
        // Convenience: `/pool <name>` activates an existing pool directly.
        send(
            app,
            client,
            Op::UseModelGroup {
                session,
                name: sub.to_string(),
            },
        );
        chrome.toast(format!("Activating pool `{sub}`…"));
        return Flow::Continue;
    }
    // `/model setup` 必须排在 `/model ` 前缀分支**之前**：`/model setup` 同样以
    // `/model ` 开头，否则会被当成"切到一个叫 setup 的档"。
    if cmd == "/model setup" || cmd.starts_with("/model setup ") {
        let preset = cmd
            .strip_prefix("/model setup ")
            .map(str::trim)
            .unwrap_or_default();
        let mut form = SetupForm::new(session);
        // 已经在手上的那一份清单先填进去（会话开始时就要过一次），免得表单空一瞬。
        form.set_rows(chrome.models.clone());
        if !preset.is_empty() {
            // `/model setup <名字>`：改一个已有的档，不用先把名字打进去。
            form.sel = setup::NAME;
            form.paste(preset);
        }
        chrome.overlay = Overlay::Setup(Box::new(form));
        // 顺便要一份最新的：清单可能变了（另一个前端刚存过一个档，或者有人手改了文件）。
        send(app, client, Op::ListModels { session });
        return Flow::Continue;
    }
    if cmd == "/model" {
        chrome.overlay = Overlay::Pick {
            picker: model_picker(chrome),
            action: PickAction::SetModel,
        };
        send(app, client, Op::ListModels { session });
        return Flow::Continue;
    }
    // `/model <名字>` 交给后端解析：名字怎么对上行（大小写、是不是预设）是持有那份文件
    // 的那一头的事。前端认不出来时**不能**说"未知命令"——它可能只是本地清单还没到。
    if let Some(name) = cmd.strip_prefix("/model ") {
        let name = name.trim();
        if !name.is_empty() {
            send_model_switch(app, chrome, client, session, name);
        }
        return Flow::Continue;
    }
    if cmd == "/copy" {
        copy_last_assistant_reply(app, chrome);
        return Flow::Continue;
    }
    if cmd == "/live" {
        send(app, client, Op::ListLiveSessions { session });
        return Flow::Continue;
    }
    if let Some(raw_id) = cmd.strip_prefix("/attach ") {
        if let Ok(target) = raw_id.trim().parse::<u64>() {
            app.open_tab(target, format!("session #{target}"));
            send(app, client, Op::Subscribe { session: target });
            send(
                app,
                client,
                Op::GetWindow {
                    session: target,
                    from: 0,
                    len: 5000,
                },
            );
            chrome.toast(format!("attached to session #{target}"));
        } else {
            chrome.toast("usage: /attach <session-id>");
        }
        return Flow::Continue;
    }
    if cmd == "/theme" {
        chrome.overlay = Overlay::Pick {
            picker: theme_picker(chrome),
            action: PickAction::SetTheme,
        };
        return Flow::Continue;
    }
    if let Some(name) = cmd.strip_prefix("/theme ") {
        set_theme(chrome, name.trim());
        return Flow::Continue;
    }
    if cmd == "/vim-mode" {
        chrome.vim = !chrome.vim;
        chrome.toast(if chrome.vim {
            "vim mode on"
        } else {
            "vim mode off"
        });
        return Flow::Continue;
    }
    if cmd == "/collapse" || cmd == "/verbose" || cmd == "/transcript" {
        // Explicit, not a toggle: a command should land on a known view, and
        // "which way does it flip right now" is not something the user can see.
        // Ctrl+O is the toggle.
        let mode = match cmd {
            "/collapse" => TranscriptMode::Minimal,
            "/verbose" => TranscriptMode::Expanded,
            _ => TranscriptMode::Compact,
        };
        set_transcript_mode(app, chrome, mode);
        return Flow::Continue;
    }
    if cmd == "/queue" {
        chrome.overlay = Overlay::Pick {
            picker: queue_picker(app),
            action: PickAction::EditQueued,
        };
        return Flow::Continue;
    }
    if cmd == "/todo clear" || cmd == "/todo reset" || cmd == "/clear-todo" {
        let count = app.todos(session).map_or(0, Vec::len);
        app.set_plan(session, Vec::new());
        send(
            app,
            client,
            Op::ClearPlan {
                session,
                completed_only: false,
            },
        );
        chrome.toast(if count > 0 {
            format!("cleared {count} todo item(s)")
        } else {
            "todo list cleared".into()
        });
        return Flow::Continue;
    }
    if cmd == "/todo prune" || cmd == "/todo clean" {
        let (removed, remaining) = match app.todos(session) {
            Some(items) => {
                let total = items.len();
                let kept: Vec<(String, crate::todo::TodoStatus)> = items
                    .iter()
                    .filter(|i| i.status != crate::todo::TodoStatus::Completed)
                    .map(|i| (i.step.clone(), i.status))
                    .collect();
                let rem = kept.len();
                app.set_plan(session, kept);
                (total.saturating_sub(rem), rem)
            }
            None => (0, 0),
        };
        send(
            app,
            client,
            Op::ClearPlan {
                session,
                completed_only: true,
            },
        );
        chrome.toast(if removed > 0 {
            format!("pruned {removed} completed todo(s) · {remaining} left")
        } else {
            "no completed todo items to prune".into()
        });
        return Flow::Continue;
    }
    if cmd == "/todo" {
        if let Some(items) = app.todos(session).filter(|v| !v.is_empty()) {
            let done = items
                .iter()
                .filter(|i| i.status == crate::todo::TodoStatus::Completed)
                .count();
            chrome.todos_collapsed = !chrome.todos_collapsed;
            chrome.toast(format!(
                "todo {done}/{} ({}) · /todo clear · /todo prune",
                items.len(),
                if chrome.todos_collapsed {
                    "collapsed"
                } else {
                    "expanded"
                }
            ));
        } else {
            chrome.toast("no active todo list (/todo clear · /todo prune)");
        }
        return Flow::Continue;
    }
    if cmd == "/yolo" || cmd == "/yolo on" || cmd == "/yolo off" || cmd == "/always-approve" {
        let enabled = match cmd {
            "/yolo on" => true,
            "/yolo off" => false,
            _ => !tab.yolo,
        };
        send(app, client, Op::SetYolo { session, enabled });
        return Flow::Continue;
    }
    if cmd == "/dashboard" {
        chrome.tasks_open = true;
        chrome.focus = Focus::Tasks;
        return Flow::Continue;
    }
    if cmd == "/goal" || cmd == "/research" || cmd == "/goal restart" {
        tab.pane_mut().push_line(format!(
            "[/goal — usage: {cmd} <{}> | /goal resume | /goal restart <objective> | /goal discard]",
            if cmd == "/research" {
                "question"
            } else {
                "objective"
            }
        ));
        tab.pane_mut().push_line("");
        tab.pane_mut().scroll_to_bottom();
        return Flow::Continue;
    }
    // 接着上一次的 goal 跑。目标和已经跑完的轮次都存在会话里，只有后端读得到，
    // 所以这里不解析参数、也不自己拼目标——如实说一句"接着跑"，跑的是什么由后端
    // 报回来（`GoalState` 落进状态行的徽标）。必须排在前缀分支**之前**：
    // `/goal resume` 同样以 `/goal ` 开头，否则会被当成一个叫 resume 的目标。
    // Drop the unfinished goal's checkpoint. The backend answers with a notice.
    if cmd == "/goal discard" {
        send(app, client, Op::DiscardGoal { session });
        return Flow::Continue;
    }
    if cmd == "/goal resume" {
        app.begin_user_message(session);
        let tab = app.tab_for_mut(session).unwrap();
        tab.pane_mut().begin_turn();
        tab.pane_mut().push_line(format!("› {shown}"));
        tab.pane_mut().push_line("");
        if send(app, client, Op::ResumeGoal { session }) {
            if let Some(pane) = app.pane_for(session) {
                pane.mark_user_message_sent();
            }
            mark_goal_running(app, session);
        }
        return Flow::Continue;
    }
    if cmd.starts_with("/goal ") || cmd.starts_with("/research ") {
        let research = cmd.starts_with("/research ");
        // `/goal restart <objective>`: the same objective would otherwise resume
        // its checkpoint; discard it first. Ops are handled in order, so the
        // discard lands before the run.
        let restart = cmd.starts_with("/goal restart ");
        let objective = if restart {
            cmd["/goal restart ".len()..].trim().to_string()
        } else {
            cmd.split_once(' ')
                .map(|(_, rest)| rest.trim())
                .unwrap_or_default()
                .to_string()
        };
        if objective.is_empty() {
            return Flow::Continue;
        }
        if restart {
            send(app, client, Op::DiscardGoal { session });
        }
        // 像普通消息一样**开一个回合**：目标本身也是这一屏的一部分，不落到转录里
        // 用户就只能看见模型的输出，回头想核对"我让它做的事"时无从看起。
        app.begin_user_message(session);
        let tab = app.tab_for_mut(session).unwrap();
        tab.pane_mut().begin_turn();
        tab.pane_mut().push_line(format!("› {shown}"));
        tab.pane_mut().push_line("");
        // 研究题面由**后端**拼：playbook 可以被同名 skill 覆盖，那是后端才知道的事
        if send(
            app,
            client,
            Op::RunGoal {
                session,
                objective,
                research,
            },
        ) {
            if let Some(pane) = app.pane_for(session) {
                pane.mark_user_message_sent();
            }
            mark_goal_running(app, session);
        }
        return Flow::Continue;
    }
    // 快照与技能都在后端，这里只是**问一次**：快照跟着会话日志走，技能是开会话时
    // 扫盘冻结的，前端两样都够不着。
    //
    // 只有"列清单"这一种形式，没有 REPL 那样的 `/undo <path>`：TUI 里**存在的文件路径
    // 会被自动收成附件竖条**，于是 `cmd` 按规则为空（见上面那段"命令只按用户写的
    // 那句话匹配"），带路径的那种写法根本到不了这里；而同一个命令"文件在时当聊天、
    // 不在时当还原"是最难解释的行为。挑一个更准：从"这个会话改过、还能还原"的清单里选。
    if cmd == "/undo" {
        send(app, client, Op::ListUndo { session });
        return Flow::Continue;
    }
    if cmd == "/skills" {
        send(app, client, Op::ListSkills { session });
        return Flow::Continue;
    }
    if cmd == "/agents" {
        send(app, client, Op::ListAgents { session });
        return Flow::Continue;
    }
    if cmd == "/mcp" || cmd.starts_with("/mcp ") {
        // `/mcp` opens the list (refreshed when the backend answers);
        // `/mcp enable|disable|reconnect|auth|logout <name>` acts directly.
        let mut words = cmd.split_whitespace().skip(1);
        let (verb, name) = (words.next(), words.next().map(str::to_string));
        let op = match (verb, name) {
            (None, _) => None,
            (Some("enable" | "on"), Some(name)) => Some(Op::SetMcpEnabled {
                session,
                name,
                enabled: true,
            }),
            (Some("disable" | "off"), Some(name)) => Some(Op::SetMcpEnabled {
                session,
                name,
                enabled: false,
            }),
            (Some("reconnect"), Some(name)) => Some(Op::McpReconnect { session, name }),
            (Some("auth" | "login"), Some(name)) => Some(Op::McpAuthenticate { session, name }),
            (Some("logout"), Some(name)) => Some(Op::McpLogout { session, name }),
            _ => {
                tab.pane_mut().push_line(
                    "[/mcp — usage: /mcp · /mcp enable|disable|reconnect|auth|logout <server>]",
                );
                tab.pane_mut().scroll_to_bottom();
                return Flow::Continue;
            }
        };
        match op {
            Some(op) => {
                send(app, client, op);
                chrome.toast("MCP: done — /mcp shows the result");
            }
            None => {
                send(app, client, Op::ListMcp { session });
                chrome.overlay = Overlay::Pick {
                    picker: mcp_list_picker(app),
                    action: PickAction::McpList,
                };
            }
        }
        return Flow::Continue;
    }
    if cmd == "/subagent" {
        chrome.overlay = Overlay::Pick {
            picker: swarm_picker(app),
            action: PickAction::SetSwarm,
        };
        return Flow::Continue;
    }
    if cmd == "/effort" || cmd == "/reasoning" {
        chrome.overlay = Overlay::Pick {
            picker: effort_picker(chrome),
            action: PickAction::SetEffort,
        };
        return Flow::Continue;
    }
    if let Some(rest) = cmd
        .strip_prefix("/effort ")
        .or_else(|| cmd.strip_prefix("/reasoning "))
    {
        match Effort::parse(rest) {
            Some(e) => set_effort(app, chrome, client, e),
            // Printed as a Notice (leading `[/`) so the collapsed view keeps
            // it: a reply to a command the user typed is not process noise.
            None => {
                let valid: Vec<&str> = Effort::ALL.iter().map(|e| e.as_str()).collect();
                let pane = tab.pane_mut();
                pane.begin_turn();
                pane.push_line(format!("› {shown}"));
                pane.push_line("");
                pane.mark_user_message_sent();
                pane.push_line(format!(
                    "[/effort — `{rest}` is not a level. valid: {}",
                    valid.join(" · ")
                ));
                pane.push_line("");
                pane.finish_local_turn();
                pane.scroll_to_bottom();
            }
        }
        return Flow::Continue;
    }

    // Every other name in the command menu. Answering locally — the notice is
    // not a request to the model — so it is placed **above** the streaming
    // guard and works mid-turn too.
    //
    // Without this, an unhandled menu command fell through to `Op::SendMessage`
    // and the agent replied about the command rather than running it.
    if let Some(why) = ui::not_in_tui(cmd) {
        // Shaped like any other turn — prompt, answer — so the collapsed view
        // shows it as the exchange it is. `finish_local_turn` rather than
        // `finish_turn`: no model ran, so there are no figures, and counting
        // it would inflate the session's turn and token totals.
        let pane = tab.pane_mut();
        pane.begin_turn();
        pane.push_line(format!("› {shown}"));
        pane.push_line("");
        pane.mark_user_message_sent();
        pane.push_line(format!("[{text} — {why}]"));
        pane.push_line("");
        pane.finish_local_turn();
        pane.scroll_to_bottom();
        return Flow::Continue;
    }

    if cmd == "/cache" {
        let status = tab.pane().status();
        let rate = if status.input_total > 0 {
            status.cache_read_total as f64 / status.input_total as f64 * 100.0
        } else {
            0.0
        };
        let report = format!(
            "[/cache — last drive: hit {} / input {} ({:.2}%), miss {}; since opening: hit {} / input {} ({:.2}%). Context: {} tokens. Provider-reported usage only.]",
            status.cache_read,
            status.prompt_tokens,
            status.cache_hit_pct,
            status.prompt_tokens.saturating_sub(status.cache_read),
            status.cache_read_total,
            status.input_total,
            rate,
            status.context_tokens
        );
        tab.pane_mut().push_line(report);
        tab.pane_mut().scroll_to_bottom();
        return Flow::Continue;
    }

    if cmd == "/session-info" || cmd == "/status" || cmd == "/info" {
        let report = tab.pane().status().report(&chrome.model_label);
        for line in report.lines() {
            tab.pane_mut().push_line(line.to_string());
        }
        // 压缩这件事写在这里：`/compact` 是自动的，用户唯一能调的就是**什么时候**压，
        // 那这个阈值必须和上下文用量印在同一张表上。
        tab.pane_mut().push_line(format!(
            "auto compact   {}",
            ui::auto_compact_label(chrome.auto_compact)
        ));
        tab.pane_mut().push_line("");
        tab.pane_mut().scroll_to_bottom();
        return Flow::Continue;
    }

    // `/autocompact 500K`：上下文到这个数就自动压缩。不带参数就是报当前值——
    // 命令不可能"改成一个没说出口的数"，所以那种情况下只读不写。
    if cmd == "/autocompact" || cmd == "/auto-compact" {
        let current = ui::auto_compact_label(chrome.auto_compact);
        let pane = tab.pane_mut();
        pane.push_line(format!(
            "[/autocompact — {current}. Set it with `/autocompact 500K`, `/autocompact auto` (a quarter of the window) or `/autocompact off`.]"
        ));
        pane.push_line("");
        pane.scroll_to_bottom();
        return Flow::Continue;
    }
    if let Some(rest) = cmd
        .strip_prefix("/autocompact ")
        .or_else(|| cmd.strip_prefix("/auto-compact "))
    {
        let limit = match rest.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "0" => Some(modu_protocol::AutoCompactLimit::Off),
            "auto" => Some(modu_protocol::AutoCompactLimit::Auto),
            value => crate::pane::parse_tokens(value).map(modu_protocol::AutoCompactLimit::Tokens),
        };
        match limit {
            Some(limit) => {
                // 先记成本地偏好并落盘：后端马上会回一条带同一档的事件，回来时再以
                // 它为准（对面可能把 `auto` 夹到 128k–256k 之间）。
                chrome.auto_compact = Some(limit);
                if let Some(why) = save_settings(chrome) {
                    chrome.toast(format!("auto compact (not saved: {why})"));
                }
                send(app, client, Op::SetAutoCompact { session, limit });
            }
            // 和 `/effort` 一样按本地回合回答：这不是给模型的话，写进转录是为了让
            // "命令打错了"留在屏幕上，而不是在输入框上方闪三秒就没了。
            None => {
                let pane = tab.pane_mut();
                pane.begin_turn();
                pane.push_line(format!("› {shown}"));
                pane.push_line("");
                pane.mark_user_message_sent();
                pane.push_line(format!(
                    "[/autocompact — `{}` is not a token count. Give a number with an optional k/m suffix: `500K`, `1.5M`, or `off` / `auto`.]",
                    rest.trim()
                ));
                pane.push_line("");
                pane.finish_local_turn();
                pane.scroll_to_bottom();
            }
        }
        return Flow::Continue;
    }

    // `/mcp__server__prompt args` is an MCP prompt: the backend expands it.
    if cmd.starts_with('/') && !cmd.starts_with("/mcp__") {
        tab.pane_mut().push_line(format!(
            "[/command — unknown or unsupported arguments: {cmd}. Use /help or Tab to complete.]"
        ));
        tab.pane_mut().scroll_to_bottom();
        chrome.toast("command was not sent to the model");
        return Flow::Continue;
    }

    if matches!(
        tab.state(),
        TabState::Streaming | TabState::AwaitingApproval
    ) {
        tab.queued.push_back(crate::app::Queued {
            shown: shown.clone(),
            attachments,
        });
        chrome.toast(format!(
            "queued {} · Ctrl+L to edit or cancel",
            tab.queued.len()
        ));
        return Flow::Continue;
    }

    // The turn **opens before** the prompt line is appended, so the prompt
    // belongs to the turn it starts. Doing it after would file every prompt
    // under the previous reply, and the collapsed view would show it there.
    app.begin_user_message(session);
    let tab = app.tab_for_mut(session).unwrap();
    tab.pane_mut().begin_turn();
    // 正文在前、附件说明行在后：`└ [Image #1]` 读作消息的脚注。
    tab.pane_mut().push_line(format!("› {shown}"));
    tab.pane_mut().push_attachment_lines(&attachments);
    tab.pane_mut().push_line("");
    // Stamp the prompt only after the transport accepts it. This is still the
    // same event-loop turn, so the clock appears with the prompt immediately,
    // while a failed send cannot leave a false "sent" time behind.
    let sent = client.send(Op::SendMessage {
        session,
        text: text.clone(),
    });
    if sent {
        tab.pane_mut().mark_user_message_sent();
    }
    tab.pane_mut().scroll_to_bottom();
    tab.pane_mut().mark_turn_start();
    app.set_state(session, TabState::Streaming);

    if !sent {
        if let Some(pane) = app.pane_for(session) {
            pane.insert_str(&text);
        }
        app.set_state(session, TabState::Error);
        app.set_connected(false);
    }
    Flow::Continue
}

#[cfg(test)]
mod tests {
    use super::*;
    use modu_protocol::UsageView;

    #[test]
    fn panel_clicks_toggle_details_without_moving_activity_or_prompt() {
        use ratatui::{Terminal, backend::TestBackend};
        fn render(app: &mut App, chrome: &mut Chrome, width: u16, height: u16) -> Vec<String> {
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            term.draw(|f| ui::draw(f, app, chrome)).unwrap();
            (0..height)
                .map(|y| {
                    (0..width)
                        .map(|x| term.backend().buffer()[(x, y)].symbol())
                        .collect()
                })
                .collect()
        }
        for (width, height) in [(90, 32), (48, 20)] {
            let mut app = app_with(&[1]);
            app.set_plan(1, vec![("todo-detail".into(), TodoStatus::InProgress)]);
            app.ingest_delta(1, "[subagent #1 started | worker-detail]\n");
            app.set_state(1, TabState::Streaming);
            let mut chrome = Chrome::new("/tmp".into(), "test".into());
            let (mut client, _rx) = quiet_client();
            let mut quit = None;
            let mut new = None;
            let initial = render(&mut app, &mut chrome, width, height);
            // The composer's top rule: a full `─` row with the `›` prompt under it.
            let is_rule = |r: &str| !r.trim().is_empty() && r.trim().chars().all(|c| c == '─');
            let prompt = (0..initial.len() - 1)
                .rev()
                .find(|&i| is_rule(&initial[i]) && initial[i + 1].trim_start().starts_with('›'))
                .unwrap();
            // 状态行和框线之间隔着一行留白，
            // 折叠面板不许改变这段距离。
            let activity_row = prompt - 1 - ui::CHROME_GAP as usize;
            assert!(
                initial[activity_row].contains("Thinking"),
                "activity must sit one gap above the prompt: {initial:?}"
            );
            for (title, detail) in [
                ("TODO · 0/1", "todo-detail"),
                ("SUBAGENTS · 0/1", "worker-detail"),
            ] {
                for collapse in [true, false] {
                    let rows = render(&mut app, &mut chrome, width, height);
                    let y = rows
                        .iter()
                        .position(|r| r.contains(if collapse { detail } else { title }))
                        .unwrap();
                    handle_key(
                        Event::Mouse(crossterm::event::MouseEvent {
                            kind: MouseEventKind::Down(MouseButton::Left),
                            column: 4,
                            row: y as u16,
                            modifiers: KeyModifiers::NONE,
                        }),
                        &mut app,
                        &mut chrome,
                        &mut client,
                        &mut quit,
                        &mut new,
                    );
                    let rows = render(&mut app, &mut chrome, width, height);
                    assert!(
                        rows.iter().any(|r| r.contains(title)),
                        "summary retained: {rows:?}"
                    );
                    assert_eq!(
                        rows.iter().any(|r| r.contains(detail)),
                        !collapse,
                        "toggle details: {rows:?}"
                    );
                    assert!(is_rule(&rows[prompt]), "prompt must not move");
                    assert!(
                        rows[activity_row].contains("Thinking"),
                        "activity must stay above prompt"
                    );
                }
            }
        }
    }

    #[test]
    fn panel_clicks_ignore_other_buttons_outside_rows_and_overlays() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        chrome.todo_area = ratatui::layout::Rect::new(0, 10, 40, 1);
        chrome.agent_area = ratatui::layout::Rect::new(0, 12, 40, 1);
        let (mut client, _rx) = quiet_client();
        for (kind, row, overlay) in [
            (MouseEventKind::Down(MouseButton::Right), 10, Overlay::None),
            (MouseEventKind::Down(MouseButton::Left), 11, Overlay::None),
            (MouseEventKind::Down(MouseButton::Left), 10, Overlay::Help),
            (MouseEventKind::Down(MouseButton::Left), 12, Overlay::Help),
        ] {
            chrome.overlay = overlay;
            handle_key(
                Event::Mouse(crossterm::event::MouseEvent {
                    kind,
                    column: 4,
                    row,
                    modifiers: KeyModifiers::NONE,
                }),
                &mut app,
                &mut chrome,
                &mut client,
                &mut None,
                &mut None,
            );
            assert!(!chrome.todos_collapsed);
            assert!(!chrome.agents_collapsed);
        }
    }

    #[test]
    fn clicking_todo_top_right_close_mark_clears_plan_and_sends_clear_op() {
        let mut app = app_with(&[1]);
        app.set_plan(
            1,
            vec![
                ("old done".into(), crate::todo::TodoStatus::Completed),
                ("still open".into(), crate::todo::TodoStatus::Pending),
            ],
        );
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        chrome.todo_area = ratatui::layout::Rect::new(0, 10, 80, 4);
        let (mut client, mut rx) = quiet_client();
        handle_key(
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 77, // top-right `×` inside 80-col TODO header
                row: 10,
                modifiers: KeyModifiers::NONE,
            }),
            &mut app,
            &mut chrome,
            &mut client,
            &mut None,
            &mut None,
        );
        assert!(app.todos(1).is_none(), "click on × must clear local todos");
        assert!(
            !chrome.todos_collapsed,
            "close click must not toggle collapse"
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(Op::ClearPlan {
                session: 1,
                completed_only: false,
            })
        );
    }

    #[test]
    fn transcript_link_click_opens_only_left_button_without_overlay() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let hit = ui::LinkHit {
            start: 4,
            end: 10,
            row: 8,
            target: "https://example.com/help".into(),
        };
        chrome.link_hits.push(hit.clone());
        let (mut client, _rx) = quiet_client();
        let click =
            |kind, column, row, app: &mut App, chrome: &mut Chrome, client: &mut ModuHandle| {
                handle_key(
                    Event::Mouse(crossterm::event::MouseEvent {
                        kind,
                        column,
                        row,
                        modifiers: KeyModifiers::NONE,
                    }),
                    app,
                    chrome,
                    client,
                    &mut None,
                    &mut None,
                )
            };
        assert_eq!(
            click(
                MouseEventKind::Down(MouseButton::Left),
                4,
                8,
                &mut app,
                &mut chrome,
                &mut client
            ),
            Flow::OpenLink {
                target: "https://example.com/help".into()
            },
        );
        assert_eq!(
            click(
                MouseEventKind::Down(MouseButton::Right),
                4,
                8,
                &mut app,
                &mut chrome,
                &mut client
            ),
            Flow::Continue,
        );
        assert!(chrome.link_hits.is_empty());
        chrome.link_hits.push(hit.clone());
        chrome.overlay = Overlay::Help;
        assert_eq!(
            click(
                MouseEventKind::Down(MouseButton::Left),
                4,
                8,
                &mut app,
                &mut chrome,
                &mut client
            ),
            Flow::Continue,
        );
        chrome.overlay = Overlay::None;
        chrome.link_hits.push(hit);
        app.set_pending_approval(1, Some((10, "approve".into())));
        assert_eq!(
            click(
                MouseEventKind::Down(MouseButton::Left),
                4,
                8,
                &mut app,
                &mut chrome,
                &mut client
            ),
            Flow::Continue,
        );
    }

    fn app_with(sessions: &[u64]) -> App {
        let mut app = App::new();
        for &s in sessions {
            app.open_tab(s, format!("session {s}"));
        }
        app
    }

    /// A client whose ops are collected instead of sent.
    fn quiet_client() -> (ModuHandle, tokio::sync::mpsc::UnboundedReceiver<Op>) {
        let (ops, rx) = tokio::sync::mpsc::unbounded_channel();
        let (_ev, ev_rx) = tokio::sync::mpsc::unbounded_channel();
        (ModuHandle::from_channels(ops, ev_rx), rx)
    }

    fn press(
        code: KeyCode,
        modifiers: KeyModifiers,
        app: &mut App,
        chrome: &mut Chrome,
        client: &mut ModuHandle,
    ) -> Flow {
        handle_key(
            Event::Key(crossterm::event::KeyEvent::new(code, modifiers)),
            app,
            chrome,
            client,
            &mut None,
            &mut None,
        )
    }

    #[test]
    fn modal_shortcuts_do_not_open_hidden_forms_behind_approval() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        apply_modu_event(
            ModuEvent::ApprovalNeeded {
                session: 1,
                request_id: 10,
                tool: "Write".into(),
                preview: "file".into(),
                reason: "approval".into(),
                agent: None,
            },
            &mut app,
        );
        for c in ['b', 'm', 'p', 'l', 'x', '.'] {
            press(
                KeyCode::Char(c),
                KeyModifiers::CONTROL,
                &mut app,
                &mut chrome,
                &mut client,
            );
            assert_eq!(chrome.overlay, Overlay::None);
            assert!(rx.try_recv().is_err());
        }
        assert!(app.active_pending_approval().is_some());
    }

    #[test]
    fn model_and_number_controls_render_without_truncation() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
        chrome.models = vec![model_row("saved", "model", true)];
        chrome.overlay = Overlay::Pick {
            picker: model_picker(&chrome),
            action: PickAction::SetModel,
        };
        terminal
            .draw(|f| ui::draw(f, &mut app, &mut chrome))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("Ctrl+E edit · Ctrl+D delete · Esc close"));
        chrome.overlay = swarm_number(&app, "depth").unwrap();
        terminal
            .draw(|f| ui::draw(f, &mut app, &mut chrome))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("max depth (0–4294967295)"));
        assert!(text.contains("Enter save · Ctrl+U clear · Esc back"));
    }

    #[test]
    fn control_shortcut_matrix_reaches_the_named_actions() {
        for letter in ['p', 'b', 'm', 'g', 'o', 'x', '.', 't', 'w', 'l'] {
            let mut app = app_with(&[1]);
            let mut chrome = Chrome::new("/tmp".into(), "test".into());
            let (mut client, mut rx) = quiet_client();
            press(
                KeyCode::Char(letter.to_ascii_uppercase()),
                KeyModifiers::CONTROL,
                &mut app,
                &mut chrome,
                &mut client,
            );
            match letter {
                'p' => assert!(matches!(
                    chrome.overlay,
                    Overlay::Pick {
                        action: PickAction::RunPalette,
                        ..
                    }
                )),
                'b' | 'm' => assert!(matches!(
                    chrome.overlay,
                    Overlay::Pick {
                        action: PickAction::SetModel,
                        ..
                    }
                )),
                'g' => {
                    assert!(chrome.tasks_open);
                    assert_eq!(chrome.focus, Focus::Tasks);
                    press(
                        KeyCode::Char('g'),
                        KeyModifiers::CONTROL,
                        &mut app,
                        &mut chrome,
                        &mut client,
                    );
                    assert_eq!(chrome.focus, Focus::Prompt);
                }
                // Ctrl+O is the detail toggle; always-approve is `/yolo`.
                'o' => {
                    assert_eq!(chrome.transcript, TranscriptMode::Expanded);
                    assert!(rx.try_recv().is_err(), "ctrl+o sends nothing to the server");
                }
                'x' | '.' => assert_eq!(chrome.overlay, Overlay::Help),
                't' => assert!(matches!(rx.try_recv(), Ok(Op::CreateSession { .. }))),
                'w' => assert!(matches!(rx.try_recv(), Ok(Op::CloseSession { session: 1 }))),
                'l' => assert!(matches!(
                    chrome.overlay,
                    Overlay::Pick {
                        action: PickAction::EditQueued,
                        ..
                    }
                )),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn global_quit_works_in_modals_and_reset_requires_second_press() {
        for overlay in [
            Overlay::Help,
            Overlay::Setup(Box::new(SetupForm::new(1))),
            swarm_number(&app_with(&[1]), "depth").unwrap(),
        ] {
            let mut app = app_with(&[1]);
            let mut chrome = Chrome::new("/tmp".into(), "test".into());
            let (mut client, _) = quiet_client();
            chrome.overlay = overlay;
            let mut quit = None;
            let ev = Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('q'),
                KeyModifiers::CONTROL,
            ));
            assert_eq!(
                handle_key(
                    ev.clone(),
                    &mut app,
                    &mut chrome,
                    &mut client,
                    &mut quit,
                    &mut None
                ),
                Flow::Continue
            );
            assert_eq!(
                handle_key(ev, &mut app, &mut chrome, &mut client, &mut quit, &mut None),
                Flow::Quit
            );
        }
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        let mut new = None;
        let ev = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('n'),
            KeyModifiers::CONTROL,
        ));
        handle_key(
            ev.clone(),
            &mut app,
            &mut chrome,
            &mut client,
            &mut None,
            &mut new,
        );
        assert!(rx.try_recv().is_err());
        handle_key(ev, &mut app, &mut chrome, &mut client, &mut None, &mut new);
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::ResetSession { session: 1, .. })
        ));
    }

    #[test]
    fn shifted_keys_keep_case_and_reverse_tab_in_forms_and_pickers() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, _) = quiet_client();
        chrome.overlay = Overlay::Setup(Box::new(SetupForm::new(1)));
        press(
            KeyCode::Char('a'),
            KeyModifiers::SHIFT,
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(matches!(&chrome.overlay, Overlay::Setup(form) if form.value(setup::NAME) == "A"));
        press(
            KeyCode::Tab,
            KeyModifiers::SHIFT,
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(
            matches!(&chrome.overlay, Overlay::Setup(form) if form.sel == setup::FIELD_COUNT - 1)
        );
        chrome.overlay = Overlay::Pick {
            picker: palette_picker(),
            action: PickAction::RunPalette,
        };
        press(
            KeyCode::Down,
            KeyModifiers::NONE,
            &mut app,
            &mut chrome,
            &mut client,
        );
        press(
            KeyCode::Tab,
            KeyModifiers::SHIFT,
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(matches!(&chrome.overlay, Overlay::Pick { picker,.. } if picker.sel == 0));
        run_palette("tasks", &mut app, &mut chrome, &mut client);
        assert_eq!(chrome.focus, Focus::Tasks);
        run_palette("tasks", &mut app, &mut chrome, &mut client);
        assert_eq!(chrome.focus, Focus::Prompt);
    }

    #[test]
    fn numeric_paste_is_scoped_and_legacy_quotas_do_not_migrate_as_child_limits() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, _) = quiet_client();
        chrome.overlay = swarm_number(&app, "concurrency").unwrap();
        handle_key(
            Event::Paste("17".into()),
            &mut app,
            &mut chrome,
            &mut client,
            &mut None,
            &mut None,
        );
        assert!(matches!(&chrome.overlay, Overlay::Number {value,..} if value == "17"));
        assert!(app.active_tab().unwrap().pane().input().is_empty());
        let old: UiSettings =
            serde_json::from_str(r#"{"swarm_concurrency":8,"swarm_total":25,"swarm_depth":2}"#)
                .unwrap();
        assert_eq!(old.swarm_concurrency, None);
        assert_eq!(old.swarm_total, None);
        assert_eq!(old.swarm_depth, Some(2));
    }

    #[test]
    fn tab_completes_first_match_without_submitting() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.pane_for(1).unwrap().insert_str("/eff");
        maybe_open_slash(&mut chrome, "/eff");
        handle_overlay(KeyCode::Tab, false, &mut app, &mut chrome, &mut client);
        assert_eq!(app.active_tab().unwrap().pane().input(), "/effort ");
        assert_eq!(chrome.overlay, Overlay::None);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn enter_runs_the_highlighted_slash_row() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.pane_for(1).unwrap().insert_str("/");
        let mut picker = slash_picker("/", &[]);
        picker.sel = picker.items.iter().position(|i| i.id == "/model").unwrap();
        chrome.overlay = Overlay::Pick {
            picker,
            action: PickAction::RunSlash,
        };
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        assert!(matches!(
            chrome.overlay,
            Overlay::Pick {
                action: PickAction::SetModel,
                ..
            }
        ));
        // 选择器一开就问一次清单（清单归后端）：除它之外不该有别的 op。
        assert!(matches!(rx.try_recv(), Ok(Op::ListModels { session: 1 })));
        assert!(rx.try_recv().is_err());
    }

    /// 一行模型清单，形状与后端给的一致。
    fn model_row(name: &str, model: &str, ready: bool) -> modu_protocol::ModelRowView {
        modu_protocol::ModelRowView {
            name: name.into(),
            base_url: format!("https://{name}.example/v1"),
            model: model.into(),
            protocol: "anthropic".into(),
            context_window: 200_000,
            auth_mode: "api_key".into(),
            ready,
            saved: true,
            active: false,
        }
    }

    #[test]
    fn model_switch_late_catalog_does_not_replace_another_sessions_picker() {
        let mut app = app_with(&[1, 2]);
        assert_eq!(app.active_tab().unwrap().session, 2);
        let mut chrome = Chrome::new("/tmp".into(), "model-b".into());
        let (mut client, _) = quiet_client();
        chrome.models = vec![model_row("profile-b", "model-b", true)];
        chrome.overlay = Overlay::Pick {
            picker: model_picker(&chrome),
            action: PickAction::SetModel,
        };
        handle_modu_event(
            ModuEvent::ModelsListed {
                session: 1,
                rows: vec![model_row("profile-a", "model-a", true)],
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert_eq!(chrome.models[0].name, "profile-b");
        assert!(
            matches!(&chrome.overlay, Overlay::Pick { picker, .. } if picker.selected() == Some("profile-b"))
        );
        handle_modu_event(
            ModuEvent::ModelsListed {
                session: 2,
                rows: vec![model_row("profile-b-new", "model-b-new", true)],
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert_eq!(chrome.models[0].name, "profile-b-new");
    }

    #[test]
    fn diagnostic_warning_is_history_not_input_and_keeps_the_running_turn() {
        let mut app = app_with(&[1]);
        app.set_state(1, TabState::Streaming);
        app.pane_for(1).unwrap().insert_str("用户尚未发送的草稿");
        append_diagnostic(
            &mut app,
            "[retry 1/5] error sending request for url (fixture)",
        );
        assert_eq!(app.pane_for(1).unwrap().input(), "用户尚未发送的草稿");
        assert_eq!(app.state_of(1), Some(TabState::Streaming));
        let rows = app.pane_for(1).unwrap().rows();
        let row = rows
            .iter()
            .find(|row| row.text.contains("[retry 1/5]"))
            .expect("the retry is in history");
        // 自愈的重试是记录，不是故障：`✗` 前缀会把它渲染成错误块。
        assert_eq!(
            row.kind,
            crate::transcript::LineKind::System,
            "{}",
            row.text
        );
        assert!(!row.text.starts_with('✗'), "{}", row.text);
    }

    #[test]
    fn consecutive_retries_collapse_into_one_row() {
        let mut app = app_with(&[1]);
        append_diagnostic(&mut app, "[retry 1/5, waiting 5s] HTTP error: fixture");
        append_diagnostic(&mut app, "[retry 2/5, waiting 9s] HTTP error: fixture");
        let rows = app.pane_for(1).unwrap().rows();
        let retries: Vec<&str> = rows
            .iter()
            .map(|row| row.text.as_str())
            .filter(|text| text.starts_with("[retry"))
            .collect();
        assert_eq!(retries.len(), 1, "一次重试风暴只该占一行: {retries:?}");
        assert!(retries[0].contains("retry 2/5"), "{}", retries[0]);
    }

    #[test]
    fn model_switch_picker_reports_pending_before_confirmation() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "old-model".into());
        let (mut client, mut rx) = quiet_client();
        commit_pick(
            PickAction::SetModel,
            "work",
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(matches!(rx.try_recv(), Ok(Op::UseModel { session: 1, name }) if name == "work"));
        assert_eq!(chrome.model_label, "old-model");
        assert!(
            chrome
                .toast
                .as_ref()
                .is_some_and(|(text, _)| text.contains("Switching") && text.contains("work"))
        );
        handle_modu_event(
            ModuEvent::ModelInUse {
                session: 1,
                row: model_row("work", "new-model", true),
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert_eq!(chrome.model_label, "work  new-model");
        assert!(
            chrome
                .toast
                .as_ref()
                .is_some_and(|(text, _)| text == "now using work")
        );
    }

    #[test]
    fn model_switch_command_reports_pending_and_send_failure() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "old-model".into());
        let (mut client, mut rx) = quiet_client();
        app.pane_for(1).unwrap().insert_str("/model work");
        submit(&mut app, &mut chrome, &mut client);
        assert!(matches!(rx.try_recv(), Ok(Op::UseModel { session: 1, name }) if name == "work"));
        assert!(
            chrome
                .toast
                .as_ref()
                .is_some_and(|(text, _)| text.contains("Switching"))
        );
        drop(rx);
        commit_pick(
            PickAction::SetModel,
            "other",
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(
            chrome
                .toast
                .as_ref()
                .is_some_and(|(text, _)| text.contains("not sent"))
        );
        assert_eq!(chrome.model_label, "old-model");
    }

    #[test]
    fn model_picker_shows_discovered_codex_models_as_the_choices() {
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let mut bootstrap = model_row("codex-subscription", "gpt-5.3-codex", true);
        bootstrap.base_url = "https://chatgpt.com/backend-api/codex".into();
        bootstrap.protocol = "responses".into();
        bootstrap.auth_mode = "codex_subscription".into();
        bootstrap.saved = false;
        let mut remote = model_row("codex:gpt-5.6-sol", "gpt-5.6-sol", true);
        remote.base_url = "https://chatgpt.com/backend-api/codex".into();
        remote.protocol = "responses".into();
        remote.auth_mode = "codex_subscription".into();
        remote.saved = false;
        chrome.models = vec![bootstrap, remote];

        let picker = model_picker(&chrome);
        assert_eq!(
            picker.items.len(),
            1,
            "the fixed bootstrap row is hidden after discovery"
        );
        assert_eq!(picker.items[0].id, "codex:gpt-5.6-sol");
        assert!(picker.items[0].label.contains("Codex · gpt-5.6-sol"));
        assert!(picker.items[0].hint.contains("account model"));
    }

    /// 打开表单，并把后端那一份清单送到（`/model setup` 的真实顺序：先开、后到）。
    fn open_setup(
        rows: Vec<modu_protocol::ModelRowView>,
    ) -> (
        App,
        Chrome,
        ModuHandle,
        tokio::sync::mpsc::UnboundedReceiver<Op>,
    ) {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        submit_line("/model setup", &mut app, &mut chrome, &mut client);
        assert!(matches!(rx.try_recv(), Ok(Op::ListModels { session: 1 })));
        handle_modu_event(
            ModuEvent::ModelsListed { session: 1, rows },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(matches!(chrome.overlay, Overlay::Setup(_)));
        (app, chrome, client, rx)
    }

    #[test]
    fn model_setup_opens_a_form_and_asks_the_backend_for_the_list() {
        // 这条命令从前只回一句"去 REPL 跑 /model setup"——同一句话，换个入口，什么都
        // 没发生。现在它开一张真表，并且让**持有凭据的那一头**把清单送过来。
        let (app, chrome, _client, mut rx) =
            open_setup(vec![model_row("deepseek", "deepseek-flash", true)]);
        let Overlay::Setup(form) = &chrome.overlay else {
            panic!("the form must be open")
        };
        assert_eq!(form.value(setup::NAME), "deepseek", "名字按在用的档起头");
        assert_eq!(form.value(setup::MODEL), "deepseek-flash");
        assert_eq!(form.value(setup::BASE_URL), "https://deepseek.example/v1");
        assert_eq!(form.session, 1, "表单记住的是开它时那个会话");
        let _ = app;
        assert!(rx.try_recv().is_err(), "开表单本身不该有别的 op");
    }

    #[test]
    fn selecting_the_codex_login_button_returns_a_direct_login_action() {
        let mut codex = model_row("codex-subscription", "gpt-5.3-codex", false);
        codex.base_url = "https://chatgpt.com/backend-api/codex".into();
        codex.protocol = "responses".into();
        codex.auth_mode = "codex_subscription".into();
        let (mut app, mut chrome, mut client, mut rx) =
            open_setup(vec![model_row("deepseek", "deepseek-flash", true), codex]);

        handle_overlay(KeyCode::Tab, false, &mut app, &mut chrome, &mut client);
        handle_overlay(KeyCode::Right, false, &mut app, &mut chrome, &mut client);
        handle_overlay(KeyCode::Tab, false, &mut app, &mut chrome, &mut client);
        let flow = handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);

        assert_eq!(flow, Flow::CodexLogin { session: 1 });
        assert!(matches!(chrome.overlay, Overlay::Setup(form) if form.login_running));
        assert!(
            rx.try_recv().is_err(),
            "the login button runs locally before refreshing models"
        );
    }

    #[test]
    fn walking_the_form_and_pressing_enter_sends_one_save() {
        let (mut app, mut chrome, mut client, mut rx) =
            open_setup(vec![model_row("deepseek", "deepseek-flash", true)]);
        // 走到最后一格（api key），粘贴，回车——走的是用户真正会走的按键路径。
        for _ in 0..setup::API_KEY {
            handle_overlay(KeyCode::Tab, false, &mut app, &mut chrome, &mut client);
        }
        handle_key(
            Event::Paste("placeholder-typed".into()),
            &mut app,
            &mut chrome,
            &mut client,
            &mut None,
            &mut None,
        );
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        match rx.try_recv() {
            Ok(Op::SaveModel { session, profile }) => {
                assert_eq!(session, 1);
                assert_eq!(profile.name, "deepseek");
                assert_eq!(profile.api_key, "placeholder-typed");
                assert_eq!(profile.model, "deepseek-flash");
                assert_eq!(profile.protocol, "anthropic");
            }
            other => panic!("expected SaveModel, got {other:?}"),
        }
        assert!(rx.try_recv().is_err(), "回车只发一条");
        assert!(matches!(chrome.overlay, Overlay::Setup(form) if form.saving));
    }

    #[test]
    fn a_pasted_key_lands_in_the_form_not_the_composer_behind_it() {
        // 密钥基本只有粘贴这一个入口。落到背后的输入框里就是：屏幕上什么都没发生，
        // 而那串密钥躺在用户看不见的地方。
        let (mut app, mut chrome, mut client, _rx) = open_setup(vec![model_row("work", "m", true)]);
        for _ in 0..setup::API_KEY {
            handle_overlay(KeyCode::Tab, false, &mut app, &mut chrome, &mut client);
        }
        handle_key(
            Event::Paste("placeholder-pasted".into()),
            &mut app,
            &mut chrome,
            &mut client,
            &mut None,
            &mut None,
        );
        let Overlay::Setup(form) = &chrome.overlay else {
            panic!("the form must still be open")
        };
        assert_eq!(form.value(setup::API_KEY), "placeholder-pasted");
        assert_eq!(
            app.active_tab().unwrap().pane().input(),
            "",
            "背后的输入框要干净"
        );
    }

    #[test]
    fn the_backends_answer_closes_the_form_and_moves_the_status_line() {
        let (mut app, mut chrome, mut client, mut rx) =
            open_setup(vec![model_row("work", "m", true)]);
        for _ in 0..setup::API_KEY {
            handle_overlay(KeyCode::Tab, false, &mut app, &mut chrome, &mut client);
        }
        handle_key(
            Event::Paste("placeholder-x".into()),
            &mut app,
            &mut chrome,
            &mut client,
            &mut None,
            &mut None,
        );
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        let _ = rx.try_recv();

        let row = modu_protocol::ModelRowView {
            active: true,
            ..model_row("work", "deepseek-flash", true)
        };
        handle_modu_event(
            ModuEvent::ModelInUse {
                session: 1,
                row: row.clone(),
            },
            &mut app,
            &mut chrome,
            &mut client,
        );

        assert_eq!(chrome.overlay, Overlay::None, "存下了就把表收掉");
        assert_eq!(chrome.model_label, "work  deepseek-flash");
        // `next_model` 必须跟着走：`/new` 会把它当 `Op::ResetSession { model }` 发回去，
        // 而那个 op 是拿**当前**端点套这个 model 的。
        assert_eq!(chrome.next_model, "deepseek-flash");
        let printed: String = app
            .pane_for(1)
            .unwrap()
            .rows()
            .iter()
            .map(|r| r.text.clone())
            .collect();
        assert!(
            printed.contains("using deepseek-flash"),
            "转录里要留一行：{printed}"
        );
        assert!(
            !printed.contains("placeholder-x"),
            "密钥不进转录：{printed}"
        );
        assert!(
            matches!(rx.try_recv(), Ok(Op::SetEffort { session: 1, .. })),
            "端点变了，刻度要重问"
        );
    }

    #[test]
    fn a_failed_save_keeps_the_form_open_with_the_message() {
        let (mut app, mut chrome, mut client, mut rx) =
            open_setup(vec![model_row("work", "m", true)]);
        for _ in 0..setup::API_KEY {
            handle_overlay(KeyCode::Tab, false, &mut app, &mut chrome, &mut client);
        }
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        let _ = rx.try_recv();
        handle_modu_event(
            ModuEvent::Error {
                session: 1,
                message: "could not write ~/.modu/models.json: permission denied".into(),
                fatal: false,
            },
            &mut app,
            &mut chrome,
            &mut client,
        );

        let Overlay::Setup(form) = &chrome.overlay else {
            panic!("失败之后表要留着，别让人重填")
        };
        assert!(!form.saving, "要能再按一次回车");
        assert!(
            form.error.as_deref().unwrap().contains("permission denied"),
            "{:?}",
            form.error
        );
    }

    #[test]
    fn ctrl_c_stops_the_running_turn_even_with_the_form_open() {
        // 后端拒绝"跑着的时候换模型"时给的话是"先停下这一轮"——而停下来的手势
        // （Ctrl+C）**不能**被那张挡在前面的表吃掉：一个可以关掉的东西握着刹车键，
        // 用户就只能先丢下填了一半的表。
        let (mut app, mut chrome, mut client, mut rx) =
            open_setup(vec![model_row("work", "m", true)]);
        app.set_state(1, TabState::Streaming);
        let (mut quit, mut new) = (None, None);
        handle_key(
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            )),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );
        assert!(
            matches!(rx.try_recv(), Ok(Op::Interrupt { session: 1 })),
            "刹车要真的踩下去"
        );
        assert!(
            matches!(chrome.overlay, Overlay::Setup(_)),
            "刹车不该顺手把表关掉"
        );
    }

    #[test]
    fn escape_closes_the_form_and_sends_nothing() {
        let (mut app, mut chrome, mut client, mut rx) =
            open_setup(vec![model_row("work", "m", true)]);
        handle_overlay(KeyCode::Esc, false, &mut app, &mut chrome, &mut client);
        assert_eq!(chrome.overlay, Overlay::None);
        assert!(rx.try_recv().is_err(), "取消就是取消");
        assert_eq!(
            app.active_tab().unwrap().pane().input(),
            "",
            "草稿不被表单吃掉"
        );
    }

    #[test]
    fn model_management_shortcuts_edit_and_confirm_without_stealing_search() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        let mut row = model_row("saved", "m", true);
        row.saved = true;
        row.active = false;
        chrome.models = vec![row];
        let open = |chrome: &mut Chrome| {
            chrome.overlay = Overlay::Pick {
                picker: model_picker(chrome),
                action: PickAction::SetModel,
            };
        };
        open(&mut chrome);
        handle_overlay(
            KeyCode::Char('e'),
            false,
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(matches!(&chrome.overlay, Overlay::Pick { picker, .. } if picker.query == "e"));
        open(&mut chrome);
        handle_overlay(KeyCode::Char('e'), true, &mut app, &mut chrome, &mut client);
        assert!(
            matches!(&chrome.overlay, Overlay::Setup(form) if form.value(setup::NAME) == "saved")
        );
        assert!(rx.try_recv().is_err());
        open(&mut chrome);
        handle_overlay(KeyCode::Char('d'), true, &mut app, &mut chrome, &mut client);
        assert!(
            matches!(&chrome.overlay, Overlay::Pick { picker, .. } if picker.title.contains("saved") && picker.selected() == Some(""))
        );
        assert!(rx.try_recv().is_err());
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        assert!(rx.try_recv().is_err(), "default confirmation must cancel");
        open(&mut chrome);
        handle_overlay(KeyCode::Char('d'), true, &mut app, &mut chrome, &mut client);
        handle_overlay(KeyCode::Down, false, &mut app, &mut chrome, &mut client);
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        assert!(matches!(rx.try_recv(), Ok(Op::DeleteModel {session: 1, name}) if name == "saved"));
        for (saved, active) in [(false, false), (true, true)] {
            chrome.models[0].saved = saved;
            chrome.models[0].active = active;
            open(&mut chrome);
            handle_overlay(KeyCode::Char('d'), true, &mut app, &mut chrome, &mut client);
            assert!(matches!(
                chrome.overlay,
                Overlay::Pick {
                    action: PickAction::SetModel,
                    ..
                }
            ));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn picking_a_model_row_asks_the_backend_to_switch_to_that_profile() {
        // 名字（不是模型 id）才是身份：`deepseek` 与 `deepseek-openai` 的模型 id 是同一个。
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        submit_line("/model", &mut app, &mut chrome, &mut client);
        let _ = rx.try_recv();
        handle_modu_event(
            ModuEvent::ModelsListed {
                session: 1,
                rows: vec![
                    model_row("deepseek", "deepseek-flash", true),
                    model_row("deepseek-openai", "deepseek-flash", true),
                ],
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        choose("deepseek-openai", &mut app, &mut chrome, &mut client);
        assert!(
            matches!(rx.try_recv(), Ok(Op::UseModel { session: 1, name }) if name == "deepseek-openai")
        );
    }

    #[test]
    fn model_name_on_the_command_line_is_resolved_by_the_backend() {
        // 名字怎么对上行（大小写、是不是预设）是持有那份文件的那一头的事；前端认不出来
        // 时**不能**说"未知命令"——它可能只是本地清单还没到。
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        submit_line("/model anthropic", &mut app, &mut chrome, &mut client);
        assert!(
            matches!(rx.try_recv(), Ok(Op::UseModel { session: 1, name }) if name == "anthropic")
        );
    }

    #[test]
    fn busy_input_is_queued_then_sent_after_completion_without_losing_draft() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.set_state(1, TabState::Streaming);
        app.pane_for(1).unwrap().insert_str("first queued");
        submit(&mut app, &mut chrome, &mut client);
        assert_eq!(
            app.active_tab()
                .unwrap()
                .queued
                .front()
                .map(|q| q.shown.as_str()),
            Some("first queued")
        );
        assert!(rx.try_recv().is_err());
        app.pane_for(1).unwrap().insert_str("unfinished draft");
        handle_modu_event(
            ModuEvent::TurnComplete {
                session: 1,
                usage: UsageView::default(),
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        // 回合结束先对一次计划（条带要跟上这一轮里改过的清单），再放行排队的话
        assert!(matches!(rx.try_recv(), Ok(Op::GetPlan { session: 1 })));
        assert!(
            matches!(rx.try_recv(), Ok(Op::SendMessage {session:1,text}) if text == "first queued")
        );
        assert_eq!(app.active_tab().unwrap().pane().input(), "unfinished draft");
        assert_eq!(app.active_tab().unwrap().state(), TabState::Streaming);
    }

    #[test]
    fn an_ordinary_submission_stamps_the_prompt_before_returning() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.pane_for(1).unwrap().insert_str("hello");

        submit(&mut app, &mut chrome, &mut client);

        assert!(
            matches!(rx.try_recv(), Ok(Op::SendMessage { session: 1, text }) if text == "hello")
        );
        let sent_at = app
            .pane_for(1)
            .unwrap()
            .rows()
            .iter()
            .find(|row| row.text == "› hello")
            .and_then(|row| row.received_at_ms)
            .expect("the prompt clock should be available in the same event-loop turn");
        assert!(sent_at > 0);
    }

    /// 插队键：流式时把草稿**立刻**发出去，而不是排到队尾等回合结束。
    #[test]
    fn the_interject_key_sends_the_draft_now_instead_of_queueing_it() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.set_state(1, TabState::Streaming);
        app.pane_for(1).unwrap().insert_str("先别改那个，改成这个");
        interject(&mut app, &mut chrome, &mut client);
        match rx.try_recv().expect("插队要发出去") {
            Op::Interject { session, text } => {
                assert_eq!(session, 1);
                assert_eq!(text, "先别改那个，改成这个");
            }
            other => panic!("expected Interject, got {other:?}"),
        }
        // 草稿清掉（已经发出去了），队列里本来也没有东西
        assert!(app.active_tab().unwrap().pane().input().is_empty());
        assert!(app.active_tab().unwrap().queued.is_empty());
        // 界面**不回** Idle：新一轮紧接着就在跑，回 Idle 会让队列立刻放行下一条
        assert_eq!(app.active_tab().unwrap().state(), TabState::Streaming);
        assert!(
            app.active_tab().unwrap().interjected,
            "要记住这一轮是自己插的队"
        );
    }

    #[test]
    fn native_interjection_continues_without_stopping_or_releasing_queue() {
        for message in [None, Some("acceptance unknown; not resent".into())] {
            let mut app = app_with(&[1]);
            let mut chrome = Chrome::new("/tmp".into(), "test".into());
            let (mut client, mut rx) = quiet_client();
            app.set_state(1, TabState::Streaming);
            app.pane_for(1).unwrap().insert_str("queued followup");
            submit(&mut app, &mut chrome, &mut client);
            app.pane_for(1).unwrap().insert_str("steer now");
            interject(&mut app, &mut chrome, &mut client);
            assert!(matches!(rx.try_recv(), Ok(Op::Interject { .. })));
            assert!(app.active_tab().unwrap().interjected);
            handle_modu_event(
                ModuEvent::InterjectionContinuing {
                    session: 1,
                    message,
                },
                &mut app,
                &mut chrome,
                &mut client,
            );
            let tab = app.active_tab().unwrap();
            assert_eq!(tab.state(), TabState::Streaming);
            assert!(!tab.interjected);
            assert_eq!(tab.queued.len(), 1);
            assert!(rx.try_recv().is_err());
            app.tab_for_mut(1).unwrap().queued.clear();
            app.set_state(1, TabState::Idle);
            handle_modu_event(
                ModuEvent::InterjectionContinuing {
                    session: 1,
                    message: None,
                },
                &mut app,
                &mut chrome,
                &mut client,
            );
            assert_eq!(app.active_tab().unwrap().state(), TabState::Idle);
        }
    }

    /// 草稿空着就推队首那条：队列里排着的本来就是"等着发"的，插队就是让它别等了。
    #[test]
    fn the_interject_key_pushes_the_head_of_the_queue_when_the_draft_is_empty() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.set_state(1, TabState::Streaming);
        for text in ["第一条", "第二条"] {
            app.pane_for(1).unwrap().insert_str(text);
            submit(&mut app, &mut chrome, &mut client);
        }
        assert!(rx.try_recv().is_err(), "流式时提交只排队，不该发东西");
        interject(&mut app, &mut chrome, &mut client);
        assert!(
            matches!(rx.try_recv(), Ok(Op::Interject { session: 1, text }) if text == "第一条")
        );
        // 只推走队首：第二条还在队列里等着下一轮
        assert_eq!(
            app.active_tab()
                .unwrap()
                .queued
                .front()
                .map(|q| q.shown.as_str()),
            Some("第二条")
        );
    }

    /// 没有东西可插队时**不打断**：空草稿 + 空队列，一个 op 都不该发出去。
    /// 否则按错一次键就会平白砍掉正在跑的那一轮。
    #[test]
    fn nothing_to_interject_leaves_the_running_turn_alone() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.set_state(1, TabState::Streaming);
        interject(&mut app, &mut chrome, &mut client);
        assert!(rx.try_recv().is_err(), "空插队不该打断正在跑的回合");
        assert_eq!(app.active_tab().unwrap().state(), TabState::Streaming);
        assert!(!app.active_tab().unwrap().interjected);
    }

    /// 空闲时没有队可插：这个键就是一次普通发送。
    #[test]
    fn the_interject_key_is_an_ordinary_send_when_nothing_is_running() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.pane_for(1).unwrap().insert_str("你好");
        interject(&mut app, &mut chrome, &mut client);
        assert!(
            matches!(rx.try_recv(), Ok(Op::SendMessage { session: 1, text }) if text == "你好")
        );
        assert!(!app.active_tab().unwrap().interjected);
    }

    /// 自己按的插队回来时，队列**不停**、本轮的块也不收口——插队是"先办这条"，
    /// 不是"别干了"，剩下那几条本来就该在这一轮之后接着发。
    #[test]
    fn an_interject_keeps_the_queue_flowing_when_the_interrupt_comes_back() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.set_state(1, TabState::Streaming);
        app.pane_for(1).unwrap().insert_str("插一句");
        interject(&mut app, &mut chrome, &mut client);
        assert!(matches!(rx.try_recv(), Ok(Op::Interject { .. })));
        handle_modu_event(
            ModuEvent::Interrupted { session: 1 },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(
            !app.active_tab().unwrap().queue_paused,
            "插队不是停下，队列不该被暂停"
        );
        // 而用户自己按过 Esc 停下来的那次暂停，插一句也不该顺手解开
        let mut paused = app_with(&[1]);
        let mut chrome2 = Chrome::new("/tmp".into(), "test".into());
        let (mut client2, _rx2) = quiet_client();
        paused.set_state(1, TabState::Streaming);
        handle_modu_event(
            ModuEvent::Interrupted { session: 1 },
            &mut paused,
            &mut chrome2,
            &mut client2,
        );
        assert!(paused.active_tab().unwrap().queue_paused);
        paused.pane_for(1).unwrap().insert_str("插一句");
        interject(&mut paused, &mut chrome2, &mut client2);
        handle_modu_event(
            ModuEvent::Interrupted { session: 1 },
            &mut paused,
            &mut chrome2,
            &mut client2,
        );
        assert!(
            paused.active_tab().unwrap().queue_paused,
            "已经暂停的队列不该因为一次插队被解开"
        );
        assert_eq!(
            app.active_tab().unwrap().state(),
            TabState::Streaming,
            "插队之后新一轮就在跑，界面不能闪回 Idle"
        );
        assert!(
            !app.active_tab().unwrap().interjected,
            "标记在这一刻就该被取走"
        );
        // 提示行与模型的回复之间要有**空行**：整块是当 markdown 画的，单换行在那里
        // 是软换行，紧挨着写会让这句提示和回复的第一句连成一行（实测如此）。
        let rows: Vec<String> = app
            .active_tab()
            .unwrap()
            .pane()
            .rows()
            .iter()
            .map(|r| r.text.clone())
            .collect();
        let notice = rows
            .iter()
            .position(|t| t.contains("interjected"))
            .unwrap_or_else(|| panic!("{rows:?}"));
        assert_eq!(
            rows.get(notice + 1).map(String::as_str),
            Some(""),
            "{rows:?}"
        );
    }

    /// 用户按 Esc 停的那一次还是要暂停队列：刚排的几条会立刻把活接上，停等于没停。
    #[test]
    fn an_ordinary_interrupt_still_pauses_the_queue() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, _rx) = quiet_client();
        app.set_state(1, TabState::Streaming);
        handle_modu_event(
            ModuEvent::Interrupted { session: 1 },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(app.active_tab().unwrap().queue_paused);
        assert_eq!(app.active_tab().unwrap().state(), TabState::Idle);
    }

    /// 插队没落地（后端说这个会话没了）：那一轮根本不会开始，本地的"正在跑"
    /// 必须收回来，否则转圈会一直转下去。
    #[test]
    fn an_interject_that_never_landed_stops_the_spinner() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.set_state(1, TabState::Streaming);
        app.pane_for(1).unwrap().insert_str("插一句");
        interject(&mut app, &mut chrome, &mut client);
        assert!(matches!(rx.try_recv(), Ok(Op::Interject { .. })));
        handle_modu_event(
            ModuEvent::Error {
                session: 1,
                message: "this session does not exist".into(),
                fatal: false,
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        // 摘掉"正在跑"之后按普通错误处理：会话没了就是个错误状态，转圈必须停。
        assert_eq!(app.active_tab().unwrap().state(), TabState::Error);
        assert!(!app.any_streaming(), "转圈要停");
        assert!(!app.active_tab().unwrap().interjected);
    }

    /// 键位那一段：`Shift+Enter` 与 `Alt+Enter` 都要走进插队。
    ///
    /// 同一个物理键在两个终端上编成两种序列，两个都得认——推了 kitty 协议的终端
    /// 发 `CSI 13;2u`（crossterm 给 Shift+Enter），没推的发 `ESC CR`（给 Alt+Enter）。
    #[test]
    fn both_encodings_of_the_modified_enter_key_interject() {
        for modifiers in [KeyModifiers::SHIFT, KeyModifiers::ALT] {
            let mut app = app_with(&[1]);
            let mut chrome = Chrome::new("/tmp".into(), "test".into());
            let (mut client, mut rx) = quiet_client();
            app.set_state(1, TabState::Streaming);
            app.pane_for(1).unwrap().insert_str("插一句");
            let (mut quit, mut new) = (None, None);
            handle_key(
                Event::Key(crossterm::event::KeyEvent::new(KeyCode::Enter, modifiers)),
                &mut app,
                &mut chrome,
                &mut client,
                &mut quit,
                &mut new,
            );
            assert!(
                matches!(rx.try_recv(), Ok(Op::Interject { .. })),
                "{modifiers:?}+Enter should interject"
            );
        }
    }

    #[test]
    fn ctrl_enter_sends_all_queued_items_as_one_request_and_keeps_the_draft() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.set_state(1, TabState::Streaming);
        let tab = app.active_tab_mut().unwrap();
        tab.queue_paused = true;
        for shown in ["first", "second", "third"] {
            tab.queued.push_back(crate::app::Queued {
                shown: shown.into(),
                attachments: Vec::new(),
            });
        }
        tab.pane_mut().insert_str("unsent draft");
        let (mut quit, mut new) = (None, None);
        handle_key(
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::CONTROL,
            )),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );
        let Op::Interject { session: 1, text } = rx.try_recv().expect("one batch interjection")
        else {
            panic!("expected one batch interjection");
        };
        assert!(text.contains("[Queued message 1/3]\nfirst"), "{text}");
        assert!(text.contains("[Queued message 2/3]\nsecond"), "{text}");
        assert!(text.contains("[Queued message 3/3]\nthird"), "{text}");
        assert!(rx.try_recv().is_err(), "only one backend request");
        assert_eq!(app.active_tab().unwrap().pane().input(), "unsent draft");
        assert!(app.active_tab().unwrap().queued.is_empty());
        assert!(!app.active_tab().unwrap().queue_paused);
        handle_modu_event(
            ModuEvent::Interrupted { session: 1 },
            &mut app,
            &mut chrome,
            &mut client,
        );
        handle_modu_event(
            ModuEvent::TurnComplete {
                session: 1,
                usage: UsageView::default(),
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(matches!(rx.try_recv(), Ok(Op::GetPlan { session: 1 })));
        assert!(rx.try_recv().is_err(), "no later per-item sends");
    }

    #[test]
    fn ctrl_enter_sends_a_paused_idle_queue_as_one_request_without_the_draft() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        let tab = app.active_tab_mut().unwrap();
        tab.queue_paused = true;
        for shown in ["queued one", "queued two"] {
            tab.queued.push_back(crate::app::Queued {
                shown: shown.into(),
                attachments: Vec::new(),
            });
        }
        tab.pane_mut().insert_str("draft");
        let (mut quit, mut new) = (None, None);
        handle_key(
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::CONTROL,
            )),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );
        let Op::SendMessage { session: 1, text } = rx.try_recv().expect("one queued batch") else {
            panic!("expected one queued batch");
        };
        assert!(text.contains("[Queued message 1/2]\nqueued one"), "{text}");
        assert!(text.contains("[Queued message 2/2]\nqueued two"), "{text}");
        assert!(rx.try_recv().is_err());
        assert_eq!(app.active_tab().unwrap().pane().input(), "draft");
        assert!(app.active_tab().unwrap().queued.is_empty());
    }

    #[test]
    fn ctrl_enter_expands_each_queued_attachment_before_combining_messages() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        let tab = app.active_tab_mut().unwrap();
        for path in ["/tmp/first.png", "/tmp/second.png"] {
            tab.queued.push_back(crate::app::Queued {
                shown: "inspect [Image #1]".into(),
                attachments: vec![crate::attach::Attachment {
                    path: path.into(),
                    label: "image1".into(),
                    image: true,
                }],
            });
        }
        let (mut quit, mut new) = (None, None);
        handle_key(
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::CONTROL,
            )),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );
        let Op::SendMessage { text, .. } = rx.try_recv().expect("batch with attachments") else {
            panic!("expected batch message");
        };
        assert!(text.contains("/tmp/first.png"), "{text}");
        assert!(text.contains("/tmp/second.png"), "{text}");
        assert!(!text.contains("[Image #1]"), "{text}");
    }

    #[test]
    fn ctrl_enter_keeps_the_entire_queue_when_transport_rejects_the_batch() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, rx) = quiet_client();
        drop(rx);
        let tab = app.active_tab_mut().unwrap();
        tab.queue_paused = true;
        for shown in ["one", "two"] {
            tab.queued.push_back(crate::app::Queued {
                shown: shown.into(),
                attachments: Vec::new(),
            });
        }
        tab.pane_mut().insert_str("draft");
        let (mut quit, mut new) = (None, None);
        handle_key(
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::CONTROL,
            )),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );
        assert_eq!(app.active_tab().unwrap().queued.len(), 2);
        assert!(app.active_tab().unwrap().queue_paused);
        assert_eq!(app.active_tab().unwrap().pane().input(), "draft");
        assert!(!app.is_connected());
    }

    #[test]
    fn ctrl_enter_with_no_queue_keeps_the_running_turn_and_draft() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.set_state(1, TabState::Streaming);
        app.pane_for(1).unwrap().insert_str("draft");
        let (mut quit, mut new) = (None, None);
        handle_key(
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::CONTROL,
            )),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(app.active_tab().unwrap().pane().input(), "draft");
        assert_eq!(app.active_tab().unwrap().state(), TabState::Streaming);
    }

    #[test]
    fn ctrl_enter_flushes_from_queue_editor_and_closes_it() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        let tab = app.active_tab_mut().unwrap();
        tab.queue_paused = true;
        tab.queued.push_back(crate::app::Queued {
            shown: "queued".into(),
            attachments: Vec::new(),
        });
        chrome.overlay = Overlay::Pick {
            picker: queue_picker(&app),
            action: PickAction::EditQueued,
        };
        let (mut quit, mut new) = (None, None);
        handle_key(
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::CONTROL,
            )),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );
        assert!(matches!(rx.try_recv(), Ok(Op::SendMessage { text, .. }) if text == "queued"));
        assert_eq!(chrome.overlay, Overlay::None);
        assert!(app.active_tab().unwrap().queued.is_empty());
    }

    #[test]
    fn ctrl_enter_does_not_discard_an_unrelated_dialog_or_the_queue() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        let tab = app.active_tab_mut().unwrap();
        tab.queue_paused = true;
        tab.queued.push_back(crate::app::Queued {
            shown: "queued".into(),
            attachments: Vec::new(),
        });
        chrome.overlay = Overlay::Help;
        let (mut quit, mut new) = (None, None);
        handle_key(
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::CONTROL,
            )),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(chrome.overlay, Overlay::Help);
        assert_eq!(app.active_tab().unwrap().queued.len(), 1);
    }

    /// 键盘协议那一档只带修饰位：`Shift+A` 到手是"小写 + SHIFT"，要补成大写。
    /// 不补就是"在输入框里打不出大写"。
    #[test]
    fn a_shifted_letter_from_the_keyboard_protocol_keeps_its_case() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, _rx) = quiet_client();
        let (mut quit, mut new) = (None, None);
        handle_key(
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('a'),
                KeyModifiers::SHIFT,
            )),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );
        assert_eq!(app.active_tab().unwrap().pane().input(), "A");
    }

    fn key_event(code: KeyCode) -> Event {
        Event::Key(crossterm::event::KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn sending_a_message_after_the_list_is_done_takes_the_strip_away() {
        // 真实路径：清单全部完成 → 用户发下一句话 → 条带收走，而清单本身
        // 仍留在消息区的历史里（收走的是显示，不是记录）。
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, _rx) = quiet_client();
        // A completed plan is authoritative only after the backend review gate returns
        // PlanState; arbitrary streamed text cannot create the completed strip.
        app.set_plan(
            1,
            vec![
                ("甲".into(), crate::todo::TodoStatus::Completed),
                ("乙".into(), crate::todo::TodoStatus::Completed),
            ],
        );
        assert_eq!(app.todos(1).map(Vec::len), Some(2));

        app.pane_for(1)
            .unwrap()
            .insert_str("都做完了，接着做下一件事");
        submit(&mut app, &mut chrome, &mut client);
        assert_eq!(app.todos(1), None, "全部完成后下一条消息要收走条带");
    }

    #[test]
    fn a_dropped_file_becomes_a_token_and_a_footnote_in_the_message() {
        // 形状：输入框里是方括号 token，消息下面一条 `└` 脚注；
        // 而发给代理的仍然是真路径——这一条错了整个功能就是坏的。
        let tmp = std::env::temp_dir().join(format!("modu-attach-msg-{}.png", std::process::id()));
        std::fs::write(&tmp, b"PNG-MSG").unwrap();
        let path = tmp.display().to_string();

        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.pane_for(1)
            .unwrap()
            .insert_str(&format!("/etc/hosts {path} 看看这两张"));
        // 输入框：路径已经变成方括号 token
        let draft = app.pane_for(1).unwrap().input().to_string();
        assert!(draft.contains("[hosts]"), "{draft}");
        assert!(draft.contains("[Image #1]"), "{draft}");
        assert!(!draft.contains(&path), "输入框里不该再有完整路径: {draft}");

        submit(&mut app, &mut chrome, &mut client);

        // 发给代理的：真路径
        let Op::SendMessage { text, .. } = rx.try_recv().expect("a message goes out") else {
            panic!("expected SendMessage");
        };
        assert!(text.contains("/etc/hosts"), "{text}");
        assert!(text.contains(&path), "模型必须拿到真路径: {text}");
        assert!(!text.contains("[Image #1]"), "短标签不能发给模型: {text}");

        // 消息区：正文 token 在前，`└` 脚注在后；没有三行外框。
        let pane = app.pane_for(1).unwrap();
        let rows: Vec<&str> = pane.rows().iter().map(|r| r.text.as_str()).collect();
        assert!(
            !rows
                .iter()
                .any(|r| r.starts_with('╭') || r.starts_with('│')),
            "外框已经不在消息区: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|r| r.contains("› ") && r.contains("[Image #1]") && r.contains("[hosts]")),
            "{rows:?}"
        );
        let prompt = rows
            .iter()
            .position(|r| r.starts_with("› "))
            .expect("prompt");
        assert_eq!(
            &rows[prompt + 1..prompt + 3],
            &["└ [hosts]", "└ [Image #1]"],
            "脚注跟在正文之后、顺序与出现顺序一致: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.contains(&path)),
            "消息区里不该出现完整路径: {rows:?}"
        );
        // 标识留在第一句上方。
        assert!(
            pane.rows()
                .iter()
                .any(|r| r.kind == crate::transcript::LineKind::Banner),
            "first prompt must keep the welcome banner: {rows:?}"
        );
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn the_paste_shortcut_defers_the_clipboard_read_to_the_loop() {
        // Reading the native clipboard costs ~0.75s per `osascript` spawn on macOS. Doing it
        // inside the key handler froze the composer for seconds on a WeChat screenshot, so the
        // key path must only *ask* for a read: the event loop runs it off-thread.
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, _) = quiet_client();
        app.pane_for(1).unwrap().insert_str("draft");
        let ev = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::CONTROL,
        ));
        let flow = handle_key(ev, &mut app, &mut chrome, &mut client, &mut None, &mut None);
        assert_eq!(flow, Flow::ReadClipboard);
        assert_eq!(chrome.focus, Focus::Prompt);
        assert_eq!(
            app.pane_for(1).unwrap().input(),
            "draft",
            "the key path must not touch the draft"
        );
    }

    #[test]
    fn bracketed_paste_keeps_a_shell_escaped_file_path_together() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        let (mut quit, mut new) = (None, None);
        handle_key(
            Event::Paste(r"/tmp/88-\ Auto\ Company/README.md 读一下".into()),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );

        assert_eq!(
            app.active_tab().unwrap().pane().input(),
            "[README.md] 读一下",
            "the prompt must not show a split `88-\\` chip plus a raw suffix",
        );
        submit(&mut app, &mut chrome, &mut client);
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::SendMessage { text, .. })
                if text == "'/tmp/88- Auto Company/README.md' 读一下"
        ));
    }

    #[test]
    fn a_queued_attachment_is_sent_with_its_path_after_recall_and_after_flush() {
        // 排队路径是同一件事的第二次机会：召回到草稿要能再发，自动派发也要带真路径。
        let tmp = std::env::temp_dir().join(format!("modu-attach-q-{}.rs", std::process::id()));
        std::fs::write(&tmp, b"fn main() {}").unwrap();
        let path = tmp.display().to_string();

        // 1) 忙时入队 → 回合结束后自动发出
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.set_state(1, TabState::Streaming);
        app.pane_for(1).unwrap().insert_str(&format!("{path} 看看"));
        submit(&mut app, &mut chrome, &mut client);
        assert!(rx.try_recv().is_err(), "busy: must queue, not send");
        app.set_state(1, TabState::Idle);
        dispatch_queued(&mut app, &chrome, &mut client);
        let Op::SendMessage { text, .. } = rx.try_recv().expect("queued message goes out") else {
            panic!("expected SendMessage");
        };
        assert!(text.contains(&path), "{text}");

        // 2) 召回到草稿 → 再发一次仍然带真路径
        let mut app = app_with(&[1]);
        let (mut client, mut rx) = quiet_client();
        app.set_state(1, TabState::Streaming);
        app.pane_for(1).unwrap().insert_str(&format!("{path} 召回"));
        submit(&mut app, &mut chrome, &mut client);
        let queued = app
            .active_tab_mut()
            .unwrap()
            .queued
            .pop_front()
            .expect("queued");
        let pane = app.pane_for(1).unwrap();
        pane.insert_str(&queued.shown);
        pane.restore_attachments(queued.attachments);
        assert!(
            app.pane_for(1).unwrap().input().contains("[modu-attach-q-"),
            "召回到草稿的是短标签"
        );
        app.set_state(1, TabState::Idle);
        submit(&mut app, &mut chrome, &mut client);
        let Op::SendMessage { text, .. } = rx.try_recv().expect("recalled message goes out") else {
            panic!("expected SendMessage");
        };
        assert!(text.contains(&path), "召回后必须换回真路径: {text}");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn every_menu_command_and_unknown_command_stays_local() {
        for command in ui::SLASH.iter().map(|(name, _)| *name).chain([
            "/hlpe",
            "/unknown argument",
            "/yolo invalid",
            "/effort invalid",
        ]) {
            let mut app = app_with(&[1]);
            let mut chrome = Chrome::new("/tmp".into(), "test".into());
            let (mut client, mut rx) = quiet_client();
            app.active_tab_mut().unwrap().persistent_id = Some("active-log".into());
            app.pane_for(1).unwrap().insert_str(command);
            let flow = submit(&mut app, &mut chrome, &mut client);
            while let Ok(op) = rx.try_recv() {
                assert!(
                    !matches!(op, Op::SendMessage { .. }),
                    "command leaked: {command}"
                );
                if command == "/new" {
                    assert!(matches!(op, Op::ResetSession { session: 1, .. }));
                }
            }
            if command == "/quit" {
                assert_eq!(flow, Flow::Quit);
            }
            if command == "/reboot" {
                assert_eq!(
                    flow,
                    Flow::Reboot {
                        id: "active-log".into()
                    }
                );
            }
        }
    }

    #[test]
    fn reboot_command_requests_a_process_restart_without_sending_to_the_model() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.active_tab_mut().unwrap().persistent_id = Some("active-log".into());
        app.pane_for(1).unwrap().insert_str("/reboot");

        let flow = submit(&mut app, &mut chrome, &mut client);

        assert_eq!(
            flow,
            Flow::Reboot {
                id: "active-log".into()
            }
        );
        assert!(
            rx.try_recv().is_err(),
            "reboot must not send a chat request"
        );
    }

    #[test]
    fn startup_reboot_resumes_the_exact_log_even_when_a_newer_session_exists() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        let mut resume_id = Some(StartupResume::Session("active-log".to_string()));

        handle_startup_resume(
            ModuEvent::SessionCreated { session: 1 },
            &mut app,
            &mut chrome,
            &mut client,
            &mut resume_id,
        );
        assert!(resume_id.is_none());
        assert!(matches!(rx.try_recv(), Ok(Op::ListModels { session: 1 })));
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::SetEffort { session: 1, .. })
        ));
        assert_eq!(chrome.overlay, Overlay::None);
        assert!(app.active_tab().unwrap().resetting);
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::ResumeSession { session: 1, id }) if id == "active-log"
        ));
    }

    #[test]
    fn startup_pick_opens_the_saved_conversation_list() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        let mut startup = Some(StartupResume::Pick);
        handle_startup_resume(
            ModuEvent::SessionCreated { session: 1 },
            &mut app,
            &mut chrome,
            &mut client,
            &mut startup,
        );
        assert!(startup.is_none());
        let sent: Vec<Op> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            sent.iter()
                .any(|op| matches!(op, Op::ListSessions { session: 1 })),
            "{sent:?}"
        );
    }
    #[test]
    fn reboot_during_a_turn_waits_for_completion_to_preserve_the_transcript() {
        let mut app = app_with(&[1]);
        app.set_state(1, TabState::Streaming);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.active_tab_mut().unwrap().persistent_id = Some("active-log".into());
        app.pane_for(1).unwrap().insert_str("/reboot");

        let flow = submit(&mut app, &mut chrome, &mut client);

        assert_eq!(flow, Flow::Continue);
        assert_eq!(chrome.reboot_pending.as_deref(), Some("active-log"));
        assert!(rx.try_recv().is_err());
        assert!(app.pane_for(1).unwrap().input().is_empty());
    }

    #[test]
    fn reboot_uses_the_writable_continuation_after_resume_and_refuses_unknown_identity() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.pane_for(1).unwrap().insert_str("/reboot");
        assert_eq!(submit(&mut app, &mut chrome, &mut client), Flow::Continue);
        assert!(rx.try_recv().is_err());

        apply_modu_event(
            ModuEvent::SessionIdentity {
                session: 1,
                id: "old-log".into(),
            },
            &mut app,
        );
        apply_modu_event(
            ModuEvent::SessionResumed {
                session: 1,
                id: "old-log".into(),
                model: "test".into(),
                cwd: "/tmp".into(),
            },
            &mut app,
        );
        assert!(app.active_tab().unwrap().persistent_id.is_none());
        apply_modu_event(
            ModuEvent::SessionIdentity {
                session: 1,
                id: "new-continuation".into(),
            },
            &mut app,
        );
        app.pane_for(1).unwrap().insert_str("/reboot");
        assert_eq!(
            submit(&mut app, &mut chrome, &mut client),
            Flow::Reboot {
                id: "new-continuation".into()
            }
        );
    }

    #[test]
    fn double_escape_interrupts_once_and_pauses_queue() {
        let mut app = app_with(&[1]);
        app.set_state(1, TabState::Streaming);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        let (mut quit, mut new) = (None, None);
        handle_key(
            key_event(KeyCode::Esc),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );
        assert!(rx.try_recv().is_err());
        handle_key(
            key_event(KeyCode::Esc),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );
        assert!(matches!(rx.try_recv(), Ok(Op::Interrupt { session: 1 })));
        assert!(app.active_tab().unwrap().queue_paused);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn queued_items_can_be_cancelled_or_recalled_without_overwriting_draft() {
        let mut app = app_with(&[1]);
        app.set_state(1, TabState::Streaming);
        let queued = |text: &str| crate::app::Queued {
            shown: text.into(),
            attachments: Vec::new(),
        };
        app.active_tab_mut()
            .unwrap()
            .queued
            .extend([queued("one"), queued("two")]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        chrome.overlay = Overlay::Pick {
            picker: queue_picker(&app),
            action: PickAction::EditQueued,
        };
        handle_overlay(KeyCode::Delete, false, &mut app, &mut chrome, &mut client);
        assert_eq!(app.active_tab().unwrap().queued.len(), 1);
        app.pane_for(1).unwrap().insert_str("draft");
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        assert_eq!(app.active_tab().unwrap().pane().input(), "draft");
        assert_eq!(app.active_tab().unwrap().queued.len(), 1);
        app.pane_for(1).unwrap().clear_input();
        chrome.overlay = Overlay::Pick {
            picker: queue_picker(&app),
            action: PickAction::EditQueued,
        };
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        assert_eq!(app.active_tab().unwrap().pane().input(), "two");
        assert!(app.active_tab().unwrap().queued.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn queue_review_holds_dispatch_and_interrupt_never_drains_queue() {
        let mut app = app_with(&[1]);
        app.set_state(1, TabState::Streaming);
        let queued = |text: &str| crate::app::Queued {
            shown: text.into(),
            attachments: Vec::new(),
        };
        app.active_tab_mut()
            .unwrap()
            .queued
            .push_back(queued("pending"));
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        chrome.overlay = Overlay::Pick {
            picker: queue_picker(&app),
            action: PickAction::EditQueued,
        };
        handle_modu_event(
            ModuEvent::TurnComplete {
                session: 1,
                usage: UsageView::default(),
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        // 回合结束那条 `GetPlan` 是**对账**，不是放行：队列里那条必须原样留着
        assert!(matches!(rx.try_recv(), Ok(Op::GetPlan { .. })));
        assert!(rx.try_recv().is_err());
        assert_eq!(app.active_tab().unwrap().queued.len(), 1);
        handle_modu_event(
            ModuEvent::Interrupted { session: 1 },
            &mut app,
            &mut chrome,
            &mut client,
        );
        chrome.overlay = Overlay::None;
        dispatch_queued(&mut app, &chrome, &mut client);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.active_tab().unwrap().queued.len(), 1);
    }

    #[test]
    fn concurrent_approvals_keep_each_request_and_enter_uses_selection() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        for request_id in [10, 11] {
            handle_modu_event(
                ModuEvent::ApprovalNeeded {
                    session: 1,
                    request_id,
                    tool: "Write".into(),
                    preview: "/tmp/x".into(),
                    reason: "outside".into(),
                    agent: None,
                },
                &mut app,
                &mut chrome,
                &mut client,
            );
        }
        let (mut quit, mut new) = (None, None);
        handle_key(
            key_event(KeyCode::Down),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );
        handle_key(
            key_event(KeyCode::Enter),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::ApprovalResponse {
                request_id: 10,
                decision: ApprovalChoice::Always,
                ..
            })
        ));
        assert_eq!(app.active_pending_approval().unwrap().0, 11);
        assert_eq!(
            app.active_tab().unwrap().state(),
            TabState::AwaitingApproval
        );
    }

    #[test]
    fn subagent_status_is_scoped_and_kept_until_next_actual_message() {
        let mut app = app_with(&[1, 2]);
        app.ingest_delta(
            1,
            "[subagent #1 started]\n[subagent #1 finished | 42 tokens]\n",
        );
        // Finished: the next real message clears it. (A still-running child
        // stays — background agents outlive the turn; see
        // `a_new_message_keeps_running_background_children_on_the_strip`.)
        app.ingest_delta(
            2,
            "[subagent #1 started]\n[subagent #1 finished | 15 tokens]\n",
        );
        assert_eq!(app.subagents().len(), 2);
        assert_eq!(
            app.subagents()
                .iter()
                .find(|s| s.session == 1)
                .unwrap()
                .tokens,
            42
        );
        assert_eq!(
            app.subagents()
                .iter()
                .find(|s| s.session == 2)
                .unwrap()
                .tokens,
            15
        );
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, _rx) = quiet_client();
        app.pane_for(2).unwrap().insert_str("/status");
        submit(&mut app, &mut chrome, &mut client);
        assert_eq!(app.subagents().len(), 2);
        app.pane_for(2).unwrap().insert_str("next task");
        submit(&mut app, &mut chrome, &mut client);
        assert_eq!(app.subagents().len(), 1);
        assert_eq!(app.subagents()[0].session, 1);
    }

    #[test]
    fn session_picker_routes_the_selected_history_and_restores_model_and_directory() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.pane_for(1).unwrap().insert_str("/session");
        submit(&mut app, &mut chrome, &mut client);
        assert!(matches!(rx.try_recv(), Ok(Op::ListSessions { session: 1 })));
        handle_modu_event(
            ModuEvent::SessionsListed {
                session: 1,
                sessions: vec![modu_protocol::SessionSummary {
                    id: "saved-1".into(),
                    title: "History task".into(),
                    cwd: "/project".into(),
                    model: "saved-model".into(),
                    updated_at_ms: 1,
                }],
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        assert!(matches!(rx.try_recv(), Ok(Op::ResumeSession {session:1,id}) if id=="saved-1"));
        app.pane_for(1).unwrap().insert_str("new draft");
        submit(&mut app, &mut chrome, &mut client);
        assert!(rx.try_recv().is_err(), "restoring must hold new input");
        handle_modu_event(
            ModuEvent::SessionResumed {
                session: 1,
                id: "saved-1".into(),
                model: "saved-model".into(),
                cwd: "/project".into(),
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::GetWindow {
                session: 1,
                from: 0,
                ..
            })
        ));
        assert_eq!(chrome.model_label, "saved-model");
        assert_eq!(chrome.cwd, "/project");
        assert_eq!(app.active_tab().unwrap().pane().input(), "new draft");
        assert!(!app.active_tab().unwrap().resetting);
    }

    #[test]
    fn operational_error_preserves_other_pending_questions_and_approvals() {
        let mut app = app_with(&[1]);
        app.set_pending_approval(1, Some((42, "preview".into())));
        app.set_state(1, TabState::AwaitingApproval);
        apply_modu_event(
            ModuEvent::Error {
                session: 1,
                message: "stale response".into(),
                fatal: false,
            },
            &mut app,
        );
        assert_eq!(app.active_pending_approval().unwrap().0, 42);
        assert_eq!(
            app.active_tab().unwrap().state(),
            TabState::AwaitingApproval
        );
    }

    /// 敲一行命令并提交（走真正的路径：submit 解析命令 → 开弹窗）。
    fn submit_line(line: &str, app: &mut App, chrome: &mut Chrome, client: &mut ModuHandle) {
        app.active_tab_mut().unwrap().pane_mut().insert_str(line);
        submit(app, chrome, client);
    }

    /// 在弹窗里按**行名**选中一行并按回车。提交的是这一行的 `id`——回车落实的是
    /// 选中项的身份，不是它印在屏幕上的字（两者在设置清单里并不相同）。
    fn choose(label: &str, app: &mut App, chrome: &mut Chrome, client: &mut ModuHandle) {
        let Overlay::Pick { picker, action } = &mut chrome.overlay else {
            panic!("no picker open");
        };
        let (sel, id, action) = {
            let sel = picker
                .items
                .iter()
                .position(|i| i.label == label)
                .unwrap_or_else(|| panic!("no row {label:?}"));
            (sel, picker.items[sel].id.clone(), *action)
        };
        picker.sel = sel;
        super::commit_pick(action, &id, app, chrome, client);
    }

    #[test]
    fn goal_commands_run_with_live_todos_and_queue_followups() {
        for command in [
            "/goal finish quantities",
            "/research quantities",
            "/goal resume",
        ] {
            let mut app = app_with(&[1]);
            app.set_plan(
                1,
                vec![("calculate".into(), crate::todo::TodoStatus::InProgress)],
            );
            assert_eq!(crate::todo::height(&app, 20), 4);
            let mut chrome = Chrome::new("/tmp".into(), "test".into());
            let (mut client, mut rx) = quiet_client();
            submit_line(command, &mut app, &mut chrome, &mut client);
            let _ = rx.try_recv().expect("goal submitted");
            assert_eq!(app.state_of(1), Some(TabState::Streaming), "{command}");
            assert!(app.active_tab().unwrap().pane().status().streaming);
            assert_eq!(
                crate::todo::height(&app, 20),
                3,
                "no ended-turn warning while running"
            );
            submit_line(
                "continue from existing results",
                &mut app,
                &mut chrome,
                &mut client,
            );
            assert!(
                rx.try_recv().is_err(),
                "followup must wait for the running goal"
            );
            assert_eq!(app.active_tab().unwrap().queued.len(), 1);
            press(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
                &mut app,
                &mut chrome,
                &mut client,
            );
            assert!(matches!(rx.try_recv(), Ok(Op::Interrupt { session: 1 })));
        }
    }

    #[test]
    fn backend_goal_start_restores_running_state_without_restarting_the_clock() {
        let mut app = app_with(&[1]);
        app.set_plan(
            1,
            vec![("calculate".into(), crate::todo::TodoStatus::InProgress)],
        );
        apply_modu_event(
            ModuEvent::GoalState {
                session: 1,
                objective: Some("quantities".into()),
            },
            &mut app,
        );
        assert_eq!(app.state_of(1), Some(TabState::Streaming));
        assert_eq!(crate::todo::height(&app, 20), 3);
        let started = app.active_tab().unwrap().pane().status().turn_started;
        apply_modu_event(
            ModuEvent::GoalState {
                session: 1,
                objective: Some("quantities".into()),
            },
            &mut app,
        );
        assert_eq!(
            app.active_tab().unwrap().pane().status().turn_started,
            started
        );
        app.set_state(1, TabState::AwaitingApproval);
        apply_modu_event(
            ModuEvent::GoalState {
                session: 1,
                objective: Some("quantities".into()),
            },
            &mut app,
        );
        assert_eq!(app.state_of(1), Some(TabState::AwaitingApproval));
    }

    #[test]
    fn a_goal_send_failure_does_not_show_a_running_goal() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, rx) = quiet_client();
        drop(rx);
        submit_line("/goal resume", &mut app, &mut chrome, &mut client);
        assert!(!app.is_connected());
        assert_ne!(app.state_of(1), Some(TabState::Streaming));
        assert!(!app.active_tab().unwrap().pane().status().streaming);
    }

    #[test]
    fn the_goal_command_starts_a_loop_and_echoes_what_was_asked() {
        // 目标本身要落到转录里：否则回头只看得见模型的输出，"我让它做的事"无从核对。
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        submit_line(
            "/goal 把缓存命中率做到 99%",
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(
            matches!(
                rx.try_recv(),
                Ok(Op::RunGoal { session: 1, objective, research: false }) if objective == "把缓存命中率做到 99%"
            ),
            "goal 要作为 RunGoal 发出去，不该当成聊天内容"
        );
        let shown: String = app
            .active_tab()
            .unwrap()
            .pane()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            shown.contains("把缓存命中率做到 99%"),
            "目标要在转录里：{shown}"
        );
        // 走的是 `/goal` 分支，不是普通发送——LOGO 不能因此消失。
        let pane = app.active_tab().unwrap().pane();
        assert_eq!(
            pane.rows().front().map(|r| r.kind),
            Some(crate::transcript::LineKind::Banner),
            "goal 的第一句也要保留欢迎页标识：{shown}"
        );
        assert!(
            pane.rows()
                .iter()
                .any(|r| r.kind == crate::transcript::LineKind::Banner),
            "{shown}"
        );
        assert!(
            pane.rows()
                .iter()
                .position(|r| r.kind == crate::transcript::LineKind::Banner)
                .unwrap()
                < pane
                    .rows()
                    .iter()
                    .position(|r| r.text.contains("把缓存命中率做到 99%"))
                    .unwrap(),
            "标识排在目标之前：{shown}"
        );

        // 研究走同一条 Op，只是让后端去拼题面
        submit_line(
            "/research 缓存命中率 实测",
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(
            matches!(rx.try_recv(), Ok(Op::RunGoal { research: true, objective, .. }) if objective == "缓存命中率 实测"),
            "research 只是 research=true"
        );

        // 只打命令不给目标：本地回一句用法，**不发**给后端（更不该当聊天发出去）
        submit_line("/goal", &mut app, &mut chrome, &mut client);
        assert!(rx.try_recv().is_err(), "缺参数时不发");
        let shown: String = app
            .active_tab()
            .unwrap()
            .pane()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(shown.contains("usage: /goal"), "要说清怎么用：{shown}");
    }

    #[test]
    fn the_goal_badge_follows_the_backend_and_the_round_comes_from_the_loop() {
        let mut app = app_with(&[1]);
        assert!(app.goal().is_none(), "没跑 goal 时没有标记");

        // 开始：后端说了算
        apply_modu_event(
            ModuEvent::GoalState {
                session: 1,
                objective: Some("把缓存命中率做到 99%".into()),
            },
            &mut app,
        );
        assert_eq!(
            app.goal().map(|g| g.objective.as_str()),
            Some("把缓存命中率做到 99%")
        );
        assert_eq!(app.goal().map(|g| g.round), Some(0));

        // 轮次来自循环自己打的那行
        app.ingest_delta(1, "\n[Goal round 1]\n干活中");
        assert_eq!(app.goal().map(|g| g.round), Some(1));
        // 回溯（历史重放）不许把轮次改小
        app.ingest_delta(1, "[Goal round 1]\n[Goal round 2]");
        assert_eq!(app.goal().map(|g| g.round), Some(2));
        app.ingest_delta(1, "[Goal round 1]");
        assert_eq!(app.goal().map(|g| g.round), Some(2), "回溯不该让轮次跳回去");

        // 结束：后端说完了才算完
        apply_modu_event(
            ModuEvent::GoalState {
                session: 1,
                objective: None,
            },
            &mut app,
        );
        assert!(app.goal().is_none(), "结束后标记要收掉");
    }

    #[test]
    fn the_subagent_command_opens_a_dialog_showing_what_the_backend_uses() {
        // 弹窗显示的是**后端回报**的数（SwarmLimits 事件），不是客户端发出去的入参，
        // 也不是前端抄一份默认值——抄一份就是多一个会和后端对不上的地方。
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.set_swarm_limits(
            1,
            crate::app::SwarmLimits {
                root_limit: 3,
                max_concurrent: 16,
                max_total: 100,
                max_depth: 2,
            },
        );
        submit_line("/subagent", &mut app, &mut chrome, &mut client);
        let Overlay::Pick { picker, action } = &chrome.overlay else {
            panic!("`/subagent` must open a picker");
        };
        assert_eq!(*action, PickAction::SetSwarm);
        assert_eq!(picker.title, "subagent");
        let row = |label: &str| {
            picker
                .items
                .iter()
                .find(|i| i.label == label)
                .unwrap_or_else(|| panic!("no row {label:?}"))
                .hint
                .clone()
        };
        assert!(
            row("Children per nested parent").starts_with("16"),
            "{}",
            row("Children per nested parent")
        );
        assert_eq!(picker.items.len(), 3);
        assert!(row("Max depth").starts_with("2"), "{}", row("Max depth"));
        // 只是开了个弹窗，不该向后端发任何东西
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn subagent_menu_digits_edit_the_selected_setting_and_save() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let path =
            std::env::temp_dir().join(format!("modu-menu-digits-{}.json", std::process::id()));
        chrome.settings_path = Some(path.clone());
        let (mut client, mut rx) = quiet_client();
        submit_line("/subagent", &mut app, &mut chrome, &mut client);
        press(
            KeyCode::Down,
            KeyModifiers::NONE,
            &mut app,
            &mut chrome,
            &mut client,
        );
        for digit in "32".chars() {
            press(
                KeyCode::Char(digit),
                KeyModifiers::NONE,
                &mut app,
                &mut chrome,
                &mut client,
            );
        }
        assert!(
            matches!(&chrome.overlay, Overlay::Number { value, action: PickAction::SetSwarmRoot, .. } if value == "32"),
            "typing digits on the selected setting must edit it, not filter the menu: {:?}",
            chrome.overlay
        );
        press(
            KeyCode::Enter,
            KeyModifiers::NONE,
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::SetSwarm {
                root_limit: Some(32),
                max_depth: None,
                max_concurrent: None,
                ..
            })
        ));
        assert_eq!(UiSettings::load(&path).swarm_root_limit, Some(32));
        assert!(
            matches!(&chrome.overlay, Overlay::Pick { picker, action: PickAction::SetSwarm } if picker.selected() == Some("root"))
        );
        handle_modu_event(
            ModuEvent::SwarmLimits {
                session: 1,
                root_limit: 32,
                max_concurrent: 3,
                max_total: 100,
                max_depth: 2,
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(
            matches!(&chrome.overlay, Overlay::Pick { picker, .. } if picker.selected() == Some("root") && picker.items[1].hint.starts_with("32"))
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn subagent_menu_paste_edits_the_selected_setting_without_touching_prompt() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        submit_line("/subagent", &mut app, &mut chrome, &mut client);
        press(
            KeyCode::Down,
            KeyModifiers::NONE,
            &mut app,
            &mut chrome,
            &mut client,
        );
        press(
            KeyCode::Down,
            KeyModifiers::NONE,
            &mut app,
            &mut chrome,
            &mut client,
        );
        handle_key(
            Event::Paste(" 7\n".into()),
            &mut app,
            &mut chrome,
            &mut client,
            &mut None,
            &mut None,
        );
        assert!(
            matches!(&chrome.overlay, Overlay::Number { value, action: PickAction::SetSwarmConcurrency, .. } if value == "7")
        );
        assert!(app.active_tab().unwrap().pane().input().is_empty());
        press(
            KeyCode::Enter,
            KeyModifiers::NONE,
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::SetSwarm {
                max_concurrent: Some(7),
                root_limit: None,
                max_depth: None,
                ..
            })
        ));
    }

    #[test]
    fn first_layer_quota_accepts_32_rejects_33_and_persists_independently() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let path =
            std::env::temp_dir().join(format!("modu-root-quota-{}.json", std::process::id()));
        chrome.settings_path = Some(path.clone());
        let (mut client, mut rx) = quiet_client();
        submit_line("/subagent", &mut app, &mut chrome, &mut client);
        choose("First-layer agents", &mut app, &mut chrome, &mut client);
        for c in "33".chars() {
            handle_overlay(KeyCode::Char(c), false, &mut app, &mut chrome, &mut client);
        }
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        assert!(rx.try_recv().is_err());
        assert!(matches!(
            &chrome.overlay,
            Overlay::Number { error: Some(_), .. }
        ));
        handle_overlay(KeyCode::Char('u'), true, &mut app, &mut chrome, &mut client);
        for c in "32".chars() {
            handle_overlay(KeyCode::Char(c), false, &mut app, &mut chrome, &mut client);
        }
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::SetSwarm {
                root_limit: Some(32),
                max_concurrent: None,
                ..
            })
        ));
        let saved = UiSettings::load(&path);
        assert_eq!(saved.swarm_root_limit, Some(32));
        assert_eq!(saved.swarm_concurrency, None);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn numeric_quotas_validate_save_and_return_to_three_setting_menu() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let path = std::env::temp_dir().join(format!("modu-number-{}.json", std::process::id()));
        chrome.settings_path = Some(path.clone());
        let (mut client, mut rx) = quiet_client();
        submit_line("/subagent", &mut app, &mut chrome, &mut client);
        choose(
            "Children per nested parent",
            &mut app,
            &mut chrome,
            &mut client,
        );
        handle_overlay(
            KeyCode::Char('7'),
            false,
            &mut app,
            &mut chrome,
            &mut client,
        );
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::SetSwarm {
                max_concurrent: Some(7),
                max_total: None,
                max_depth: None,
                ..
            })
        ));
        assert_eq!(UiSettings::load(&path).swarm_concurrency, Some(7));
        assert!(matches!(&chrome.overlay, Overlay::Pick { picker, .. } if picker.items.len() == 3));
        choose("Max depth", &mut app, &mut chrome, &mut client);
        for c in "4294967296".chars() {
            handle_overlay(KeyCode::Char(c), false, &mut app, &mut chrome, &mut client);
        }
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        assert!(rx.try_recv().is_err());
        assert!(matches!(
            &chrome.overlay,
            Overlay::Number { error: Some(_), .. }
        ));
        handle_overlay(KeyCode::Char('u'), true, &mut app, &mut chrome, &mut client);
        handle_overlay(
            KeyCode::Char('0'),
            false,
            &mut app,
            &mut chrome,
            &mut client,
        );
        handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::SetSwarm {
                max_depth: Some(0),
                ..
            })
        ));
        assert_eq!(UiSettings::load(&path).swarm_depth, Some(0));
        choose(
            "Children per nested parent",
            &mut app,
            &mut chrome,
            &mut client,
        );
        for input in ["0", "4294967296", ""] {
            handle_overlay(KeyCode::Char('u'), true, &mut app, &mut chrome, &mut client);
            for c in input.chars() {
                handle_overlay(KeyCode::Char(c), false, &mut app, &mut chrome, &mut client);
            }
            handle_overlay(KeyCode::Enter, false, &mut app, &mut chrome, &mut client);
            assert!(rx.try_recv().is_err(), "invalid {input}");
            assert!(matches!(
                &chrome.overlay,
                Overlay::Number { error: Some(_), .. }
            ));
        }
        handle_overlay(KeyCode::Esc, false, &mut app, &mut chrome, &mut client);
        assert!(matches!(
            chrome.overlay,
            Overlay::Pick {
                action: PickAction::SetSwarm,
                ..
            }
        ));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn a_stored_quota_is_reported_when_a_session_opens() {
        // 偏好得在会话建好之后补报一次，否则重启后界面显示的是新值、后端用的还是旧值。
        let mut app = App::new();
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        chrome.swarm_concurrency = Some(8);
        chrome.swarm_total = Some(50);
        chrome.swarm_depth = Some(1);
        let (mut client, mut rx) = quiet_client();
        handle_modu_event(
            ModuEvent::SessionCreated { session: 2 },
            &mut app,
            &mut chrome,
            &mut client,
        );
        // 头两条：**问一次模型清单**（每条 SessionCreated 都问，见 `handle_modu_event`
        // 里那段注释——放进"订阅回声"那道门里就永远问不到），然后才是订阅。
        assert!(matches!(rx.try_recv(), Ok(Op::ListModels { session: 2 })));
        assert!(matches!(rx.try_recv(), Ok(Op::Subscribe { session: 2 })));
        handle_modu_event(
            ModuEvent::SessionCreated { session: 2 },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(matches!(rx.try_recv(), Ok(Op::ListModels { session: 2 })));
        assert!(matches!(rx.try_recv(), Ok(Op::SetEffort { .. })));
        assert!(
            matches!(
                rx.try_recv(),
                Ok(Op::SetSwarm {
                    session: 2,
                    root_limit: None,
                    max_concurrent: Some(8),
                    max_total: Some(50),
                    max_depth: Some(1)
                })
            ),
            "存过的配额要在开会话时报上去"
        );

        // 没设置过就一个字都不发：让后端用自己的默认值，而不是前端替它决定。
        let mut fresh = Chrome::new("/tmp".into(), "test".into());
        let mut app2 = App::new();
        let (mut client2, mut rx2) = quiet_client();
        handle_modu_event(
            ModuEvent::SessionCreated { session: 3 },
            &mut app2,
            &mut fresh,
            &mut client2,
        );
        handle_modu_event(
            ModuEvent::SessionCreated { session: 3 },
            &mut app2,
            &mut fresh,
            &mut client2,
        );
        // 清单与订阅这两条与配额无关，每条 SessionCreated 都会发。
        assert!(matches!(rx2.try_recv(), Ok(Op::ListModels { .. })));
        assert!(matches!(rx2.try_recv(), Ok(Op::Subscribe { .. })));
        assert!(matches!(rx2.try_recv(), Ok(Op::ListModels { .. })));
        assert!(matches!(rx2.try_recv(), Ok(Op::SetEffort { .. })));
        assert!(rx2.try_recv().is_err(), "没设置过就不发 SetSwarm");
    }

    /// 界面文案统一英文：中文只留在代码注释与文档里（`—` 这类符号不算）。
    fn has_cjk(text: &str) -> bool {
        text.chars()
            .any(|c| matches!(c as u32, 0x2E80..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF))
    }

    #[test]
    fn undo_lists_what_can_be_restored_and_restores_what_is_picked() {
        // 快照在后端（跟着会话日志走），前端只问一次、拿到清单再让用户挑。
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();

        submit_line("/undo", &mut app, &mut chrome, &mut client);
        assert!(
            matches!(rx.try_recv(), Ok(Op::ListUndo { session: 1 })),
            "`/undo` 先问清单，不在本地猜"
        );

        // 空清单不是错误：这个会话还没改过文件，照实说一句，别弹空框
        handle_modu_event(
            ModuEvent::UndoList {
                session: 1,
                files: Vec::new(),
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert_eq!(chrome.overlay, Overlay::None, "没东西可还原就别开选择器");
        let said: String = app
            .active_tab()
            .unwrap()
            .pane()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(said.contains("has not changed any files"), "{said}");

        // 有清单 → 选择器；选中那一行的 id 是**路径**，提交的是它
        handle_modu_event(
            ModuEvent::UndoList {
                session: 1,
                files: vec![
                    modu_protocol::UndoFile {
                        path: "/tmp/a.rs".into(),
                        versions: 3,
                    },
                    modu_protocol::UndoFile {
                        path: "/tmp/b.rs".into(),
                        versions: 1,
                    },
                ],
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        let Overlay::Pick { picker, action } = &chrome.overlay else {
            panic!("清单非空要开选择器")
        };
        assert_eq!(*action, PickAction::UndoFile);
        assert_eq!(picker.items[0].id, "/tmp/a.rs");
        assert_eq!(picker.items[0].hint, "3 steps back");
        assert_eq!(
            picker.items[1].hint, "1 step back",
            "单数不该写成 1 steps back"
        );
        choose("/tmp/b.rs", &mut app, &mut chrome, &mut client);
        assert!(
            matches!(rx.try_recv(), Ok(Op::RestoreFile { session: 1, path }) if path == "/tmp/b.rs"),
            "选中的那个文件才是要还原的那个"
        );

        // 还原结果三种说三种话——"删掉了（原本不存在）"和"写回了旧内容"不是一回事
        handle_modu_event(
            ModuEvent::FileRestored {
                session: 1,
                path: "/tmp/b.rs".into(),
                outcome: modu_protocol::RestoreOutcome::Deleted,
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        let said: String = app
            .active_tab()
            .unwrap()
            .pane()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(said.contains("did not exist before"), "{said}");
        assert_eq!(chrome.overlay, Overlay::None, "还原完把选择器收掉");

        // 还原之后还能再来一次：清单重新问，选择器重新开
        submit_line("/undo", &mut app, &mut chrome, &mut client);
        assert!(matches!(rx.try_recv(), Ok(Op::ListUndo { session: 1 })));
    }

    #[test]
    fn skills_are_listed_from_the_backend_not_guessed() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();

        submit_line("/skills", &mut app, &mut chrome, &mut client);
        assert!(matches!(rx.try_recv(), Ok(Op::ListSkills { session: 1 })));

        handle_modu_event(
            ModuEvent::SkillsListed {
                session: 1,
                skills: vec![
                    modu_protocol::SkillInfo {
                        name: "brainstorming".into(),
                        description: "before any creative work".into(),
                    },
                    modu_protocol::SkillInfo {
                        name: "tdd".into(),
                        description: String::new(),
                    },
                ],
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        let said: String = app
            .active_tab()
            .unwrap()
            .pane()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(said.contains("brainstorming"), "{said}");
        assert!(
            said.contains("before any creative work"),
            "说明要跟着名字: {said}"
        );
        assert!(said.contains("tdd"), "{said}");
        assert!(!said.contains("tdd   "), "没有说明的不要留一串空格: {said}");
    }

    #[test]
    fn a_repl_only_command_says_the_same_thing_with_or_without_arguments() {
        // 同一个开关，不带参数给出解释、带参数说"这命令不存在"，是自相矛盾。
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        for cmd in ["/ultracode on", "/ultracode off", "/compact now"] {
            submit_line(cmd, &mut app, &mut chrome, &mut client);
            let said: String = app
                .active_tab()
                .unwrap()
                .pane()
                .rows()
                .iter()
                .map(|r| r.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                !said.contains("unknown or unsupported arguments"),
                "{cmd} 不该落到未知命令兜底：{said}"
            );
            assert!(
                said.contains(&format!("[{cmd} — ")),
                "{cmd} 要给出自己的说明：{said}"
            );
            assert!(rx.try_recv().is_err(), "{cmd} 不该往外发东西");
        }
    }

    #[test]
    fn the_quota_menu_is_written_in_english() {
        let mut app = App::new();
        app.open_tab(1, "s");
        app.set_swarm_limits(
            1,
            crate::app::SwarmLimits {
                root_limit: 3,
                max_concurrent: 32,
                max_total: 100,
                max_depth: 3,
            },
        );
        let menu = swarm_picker(&app);
        assert_eq!(
            menu.items
                .iter()
                .map(|i| i.label.as_str())
                .collect::<Vec<_>>(),
            vec![
                "Max depth",
                "First-layer agents",
                "Children per nested parent"
            ]
        );
        for item in &menu.items {
            assert!(!has_cjk(&item.label), "标签里还有中文: {}", item.label);
            assert!(!has_cjk(&item.hint), "说明里还有中文: {}", item.hint);
        }
        for setting in ["concurrency", "depth"] {
            let Overlay::Number { title, .. } = swarm_number(&app, setting).unwrap() else {
                panic!("number form")
            };
            assert!(!has_cjk(&title));
        }
    }

    #[test]
    fn quota_ack_refreshes_menu_without_overwriting_number_draft() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, _) = quiet_client();
        reopen_swarm_menu(&app, &mut chrome);
        handle_modu_event(
            ModuEvent::SwarmLimits {
                session: 1,
                root_limit: 3,
                max_concurrent: 7,
                max_total: 100,
                max_depth: 2,
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(
            matches!(&chrome.overlay, Overlay::Pick {picker,..} if picker.items[2].hint.starts_with("7"))
        );
        choose("Max depth", &mut app, &mut chrome, &mut client);
        handle_overlay(
            KeyCode::Char('4'),
            false,
            &mut app,
            &mut chrome,
            &mut client,
        );
        handle_modu_event(
            ModuEvent::SwarmLimits {
                session: 1,
                root_limit: 3,
                max_concurrent: 7,
                max_total: 100,
                max_depth: 2,
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(matches!(&chrome.overlay, Overlay::Number {value,..} if value == "4"));
    }

    #[test]
    fn the_resume_command_picks_up_where_the_last_goal_stopped() {
        // 被打断的 goal 不该从头再来：目标与已经跑完的轮次都在会话里存着。
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        submit_line("/goal resume", &mut app, &mut chrome, &mut client);
        assert!(
            matches!(rx.try_recv(), Ok(Op::ResumeGoal { session: 1 })),
            "/goal resume 要作为 ResumeGoal 发出去，不能当成一个叫 resume 的目标"
        );
        let shown: String = app
            .active_tab()
            .unwrap()
            .pane()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            shown.contains("/goal resume"),
            "发出去的命令要留在转录里：{shown}"
        );
        // 跑的是什么由后端报回来（前端读不到会话里存的目标）
        handle_modu_event(
            ModuEvent::GoalState {
                session: 1,
                objective: Some("把缓存命中率做到 99%".into()),
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert_eq!(
            app.goal().map(|g| g.objective.as_str()),
            Some("把缓存命中率做到 99%")
        );
    }

    #[test]
    fn the_goal_usage_line_mentions_resume() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        submit_line("/goal", &mut app, &mut chrome, &mut client);
        let shown: String = app
            .active_tab()
            .unwrap()
            .pane()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(shown.contains("resume"), "用法里要提 /goal resume：{shown}");
        assert!(rx.try_recv().is_err(), "只回用法，不发东西出去");
    }

    #[test]
    fn autocompact_survives_restart_and_reaches_the_new_session() {
        // 设一次就该记住：重启后新会话建好时，这一档要重新报给后端。
        let dir = std::env::temp_dir().join(format!("modu-autocompact-{}", std::process::id()));
        let path = dir.join("ui.json");
        let (mut app, mut chrome, mut client, mut rx) = {
            let (client, rx) = quiet_client();
            (
                app_with(&[1]),
                Chrome::new("/tmp".into(), "m".into()),
                client,
                rx,
            )
        };
        load_settings(&mut chrome, Some(path.clone()));
        chrome.auto_compact = Some(modu_protocol::AutoCompactLimit::Tokens(500_000));
        assert!(save_settings(&chrome).is_none());
        assert_eq!(
            UiSettings::load(&path).auto_compact_limit(),
            Some(modu_protocol::AutoCompactLimit::Tokens(500_000))
        );

        let mut restarted = Chrome::new("/tmp".into(), "m".into());
        load_settings(&mut restarted, Some(path.clone()));
        assert_eq!(
            restarted.auto_compact,
            Some(modu_protocol::AutoCompactLimit::Tokens(500_000)),
            "重启后偏好还在"
        );

        let mut new_app = App::new();
        // 每条 SessionCreated 都先问模型清单、再订阅，然后是恢复的档位与阈值。
        handle_modu_event(
            ModuEvent::SessionCreated { session: 2 },
            &mut new_app,
            &mut restarted,
            &mut client,
        );
        assert!(matches!(rx.try_recv(), Ok(Op::ListModels { session: 2 })));
        assert!(matches!(rx.try_recv(), Ok(Op::Subscribe { session: 2 })));
        handle_modu_event(
            ModuEvent::SessionCreated { session: 2 },
            &mut new_app,
            &mut restarted,
            &mut client,
        );
        assert!(matches!(rx.try_recv(), Ok(Op::ListModels { session: 2 })));
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::SetEffort { session: 2, .. })
        ));
        assert!(
            matches!(
                rx.try_recv(),
                Ok(Op::SetAutoCompact {
                    session: 2,
                    limit: modu_protocol::AutoCompactLimit::Tokens(500_000),
                })
            ),
            "新会话要继承这一档"
        );
        // 没设置过就一个字都不发，让后端用自己的默认值。
        let mut fresh = Chrome::new("/tmp".into(), "m".into());
        handle_modu_event(
            ModuEvent::SessionCreated { session: 3 },
            &mut new_app,
            &mut fresh,
            &mut client,
        );
        let mut seen = Vec::new();
        while let Ok(op) = rx.try_recv() {
            seen.push(op);
        }
        assert!(
            !seen
                .iter()
                .any(|op| matches!(op, Op::SetAutoCompact { .. })),
            "没设过就别发：{seen:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
        let _ = app.active_tab_mut();
    }

    #[test]
    fn autocompact_sets_the_ceiling_and_shows_what_the_backend_says() {
        // `/autocompact 500K`：后端到 500K 就压。前端不自己拍板——发出去之后
        // 显示的必须是后端回来的那一档。
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();

        submit_line("/autocompact 500K", &mut app, &mut chrome, &mut client);
        assert!(
            matches!(
                rx.try_recv(),
                Ok(Op::SetAutoCompact {
                    session: 1,
                    limit: modu_protocol::AutoCompactLimit::Tokens(500_000),
                })
            ),
            "500K 要按 500000 发出去"
        );
        // 本地先记成**偏好**：新会话（`/new`、重启）靠它把这一档重新报上去。
        assert_eq!(
            chrome.auto_compact,
            Some(modu_protocol::AutoCompactLimit::Tokens(500_000)),
        );

        // 后端回来的是哪一档就以哪一档为准——它可能把 `auto` 夹到别的数上。
        let limit = modu_protocol::AutoCompactLimit::Tokens(500_000);
        handle_modu_event(
            ModuEvent::AutoCompactSet { session: 1, limit },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert_eq!(chrome.auto_compact, Some(limit));
        assert!(
            chrome
                .toast
                .as_ref()
                .is_some_and(|(msg, _)| msg.contains("500")),
            "改完要有提示：{:?}",
            chrome.toast
        );

        // `off` 与 `auto` 是另外两档，别漏。
        submit_line("/autocompact off", &mut app, &mut chrome, &mut client);
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::SetAutoCompact {
                limit: modu_protocol::AutoCompactLimit::Off,
                ..
            })
        ));
        submit_line("/autocompact auto", &mut app, &mut chrome, &mut client);
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::SetAutoCompact {
                limit: modu_protocol::AutoCompactLimit::Auto,
                ..
            })
        ));
    }

    #[test]
    fn autocompact_alone_reports_and_a_bad_number_never_reaches_the_backend() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();

        submit_line("/autocompact", &mut app, &mut chrome, &mut client);
        assert!(rx.try_recv().is_err(), "只报当前值，不发东西出去");
        let said = last_text(&app);
        assert!(said.contains("backend default"), "{said}");

        chrome.auto_compact = Some(modu_protocol::AutoCompactLimit::Tokens(500_000));
        submit_line("/autocompact", &mut app, &mut chrome, &mut client);
        let said = last_text(&app);
        assert!(
            said.contains("500.0k tokens"),
            "报的是后端现在这一档：{said}"
        );

        submit_line("/autocompact 很多", &mut app, &mut chrome, &mut client);
        assert!(rx.try_recv().is_err(), "说不清的数不许发给后端");
        let said = last_text(&app);
        assert!(said.contains("is not a token count"), "{said}");
    }

    #[test]
    fn session_info_says_where_auto_compaction_starts() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        chrome.auto_compact = Some(modu_protocol::AutoCompactLimit::Tokens(500_000));
        submit_line("/session-info", &mut app, &mut chrome, &mut client);
        assert!(rx.try_recv().is_err());
        let said = last_text(&app);
        assert!(said.contains("auto compact"), "{said}");
        assert!(said.contains("500.0k tokens"), "{said}");
    }

    /// 转录里最后几行拼起来，方便断言"刚刚说了什么"。
    fn last_text(app: &App) -> String {
        app.active_tab()
            .unwrap()
            .pane()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_backend_reply_is_what_the_dialog_shows() {
        // 后端会钳制（层数封顶）：显示的数必须跟着后端回来的走。
        let mut app = app_with(&[1]);
        apply_modu_event(
            ModuEvent::SwarmLimits {
                session: 1,
                root_limit: 3,
                max_concurrent: 64,
                max_total: 100,
                max_depth: 6,
            },
            &mut app,
        );
        assert_eq!(
            app.swarm_limits(),
            Some(crate::app::SwarmLimits {
                root_limit: 3,
                max_concurrent: 64,
                max_total: 100,
                max_depth: 6
            })
        );
        // 新会话还没回报时不许编：显示 `—`。
        let mut empty = App::new();
        empty.open_tab(9, "s");
        let picker = swarm_picker(&empty);
        assert!(
            picker.items[0].hint.starts_with('—'),
            "{:?}",
            picker.items[0].hint
        );
    }

    #[test]
    fn effort_survives_restart_and_reaches_the_new_session() {
        let dir = std::env::temp_dir().join(format!("modu-effort-restart-{}", std::process::id()));
        let path = dir.join("ui.json");
        UiSettings {
            transcript: crate::settings::TranscriptConfig {
                mode: TranscriptMode::Expanded,
                view: Default::default(),
            },
            effort: "high".into(),
            swarm_concurrency: None,
            swarm_total: None,
            swarm_depth: None,
            swarm_root_limit: None,
            auto_compact: String::new(),
            theme: String::new(),
        }
        .save(&path)
        .unwrap();
        for effort in Effort::ALL {
            let (mut client, mut rx) = quiet_client();
            let mut app = app_with(&[1]);
            let mut chrome = Chrome::new("/tmp".into(), "test-model".into());
            load_settings(&mut chrome, Some(path.clone()));
            set_effort(&mut app, &mut chrome, &mut client, effort);
            assert_eq!(UiSettings::load(&path).effort_level(), effort);
            assert_eq!(
                UiSettings::load(&path).transcript.mode,
                TranscriptMode::Expanded
            );
            assert!(
                matches!(rx.try_recv(), Ok(Op::SetEffort { level, .. }) if level == effort.as_str())
            );

            let mut restarted = Chrome::new("/tmp".into(), "test-model".into());
            load_settings(&mut restarted, Some(path.clone()));
            assert_eq!(
                restarted.effort,
                effort,
                "restart must restore {}",
                effort.as_str()
            );
            assert_eq!(restarted.transcript, TranscriptMode::Expanded);
            let mut new_app = App::new();
            // 模型清单（每条 SessionCreated 都问一次）、订阅，然后才是恢复的档位。
            handle_modu_event(
                ModuEvent::SessionCreated { session: 2 },
                &mut new_app,
                &mut restarted,
                &mut client,
            );
            assert!(matches!(rx.try_recv(), Ok(Op::ListModels { session: 2 })));
            assert!(matches!(rx.try_recv(), Ok(Op::Subscribe { session: 2 })));
            handle_modu_event(
                ModuEvent::SessionCreated { session: 2 },
                &mut new_app,
                &mut restarted,
                &mut client,
            );
            assert!(matches!(rx.try_recv(), Ok(Op::ListModels { session: 2 })));
            assert!(
                matches!(rx.try_recv(), Ok(Op::SetEffort { session: 2, level }) if level == effort.as_str())
            );

            // 之后保存显示偏好也不能用默认 effort 覆盖已恢复的值。
            restarted.transcript = TranscriptMode::Minimal;
            assert!(save_settings(&restarted).is_none());
            assert_eq!(UiSettings::load(&path).effort_level(), effort);
            restarted.transcript = TranscriptMode::Expanded;
            assert!(save_settings(&restarted).is_none());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unknown_or_missing_saved_effort_keeps_transcript_and_uses_default() {
        let dir = std::env::temp_dir().join(format!("modu-effort-fallback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ui.json");
        for text in [
            r#"{"transcript":"verbose","effort":"future-level"}"#,
            r#"{"transcript":"verbose"}"#,
        ] {
            std::fs::write(&path, text).unwrap();
            let mut chrome = Chrome::new("/tmp".into(), "test-model".into());
            load_settings(&mut chrome, Some(path.clone()));
            assert_eq!(chrome.effort, Effort::default());
            assert_eq!(chrome.transcript, TranscriptMode::Expanded);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn effort_save_failure_is_visible_but_does_not_block_current_session() {
        let path = std::env::temp_dir().join(format!("modu-effort-file-{}", std::process::id()));
        std::fs::write(&path, "not a directory").unwrap();
        let mut chrome = Chrome::new("/tmp".into(), "test-model".into());
        load_settings(&mut chrome, Some(path.join("ui.json")));
        let mut app = app_with(&[1]);
        let (mut client, mut rx) = quiet_client();
        set_effort(&mut app, &mut chrome, &mut client, Effort::Max);
        assert_eq!(chrome.effort, Effort::Max);
        assert!(chrome.toast.as_ref().unwrap().0.contains("not saved"));
        assert!(matches!(rx.try_recv(), Ok(Op::SetEffort { level, .. }) if level == "max"));
        std::fs::remove_file(path).unwrap();
    }

    fn item(label: &str) -> PickItem {
        PickItem {
            label: label.into(),
            hint: String::new(),
            id: label.into(),
        }
    }

    #[test]
    fn a_picker_highlight_cannot_leave_the_list() {
        // The bug this replaces: `Down` was `sel += 1` with no clamp, so the
        // list drew with no row highlighted and Enter did something different
        // in each of the three pickers — silently nothing in the palette, and
        // in the slash menu it fell back to the raw text and sent it to the
        // model.
        let mut p = Picker::new("t", vec![item("a"), item("b")], "");
        assert_eq!(p.selected(), Some("a"));

        p.move_by(1);
        assert_eq!(p.selected(), Some("b"));
        p.move_by(1);
        assert_eq!(
            p.selected(),
            Some("b"),
            "the end of the list is not the start"
        );
        p.move_by(-9);
        assert_eq!(p.selected(), Some("a"));
    }

    #[test]
    fn a_picker_with_nothing_matching_selects_nothing() {
        // An empty list must select nothing, so Enter cannot commit a row that
        // is not there.
        let p = Picker::new("t", vec![item("alpha")], "zzz");
        assert!(p.visible().is_empty());
        assert_eq!(p.selected(), None);
    }

    #[test]
    fn shrinking_the_query_cannot_strand_the_highlight() {
        // The query can change without the key handler running (a paste, or a
        // query rebuild from the composer), so the clamp has to be applied
        // wherever the list is re-derived — not only in `move_by`.
        let mut p = Picker::new("t", vec![item("alpha"), item("beta"), item("gamma")], "");
        p.move_by(2);
        assert_eq!(p.selected(), Some("gamma"));
        p.query = "a".into(); // still matches all three
        p.reclamp();
        assert_eq!(p.selected(), Some("gamma"));
        p.query = "alpha".into(); // one match, highlight at index 2
        p.reclamp();
        assert_eq!(
            p.selected(),
            Some("alpha"),
            "the highlight must follow the list"
        );
    }

    #[test]
    fn the_slash_menu_filters_on_the_command_not_its_arguments() {
        // `/effort off` must complete on `/effort`. Matching the whole text
        // empties the list, and the menu then looks broken on a command the
        // user typed correctly — which is exactly what happened first time.
        let p = slash_picker("/effort off", &[]);
        assert_eq!(p.visible().len(), 1);
        assert_eq!(p.selected(), Some("/effort"));
    }

    #[test]
    fn a_command_with_arguments_is_submitted_as_typed() {
        // The menu completes *names*; `submit` is what reads arguments. The
        // text has to arrive intact or `/effort max` becomes `/effort`.
        assert!(is_command_with_args("/effort max"));
        assert!(is_command_with_args("/effort  xhigh "));
        assert!(!is_command_with_args("/effort"));
        assert!(!is_command_with_args("  /effort "));
        // A name the menu does not have is not a command with arguments —
        // it must not be handed to `submit`, which would send it to the model.
        assert!(!is_command_with_args("/nope thing"));
    }

    #[test]
    fn shift_tab_advances_the_effort_and_tells_the_modu() {
        // Reported as "Shift+Tab does nothing". Terminals send the `kbt`
        // capability (`\x1b[Z`) for it, which crossterm decodes as `BackTab` —
        // a `Tab` carrying the SHIFT *flag* is a different thing that most
        // terminals never produce, and only that was matched.
        let (mut client, mut rx) = quiet_client();
        let mut chrome = Chrome::new("/tmp".into(), "test-model".into());
        let mut app = App::new();
        app.open_tab(1, "session 1");
        let mut quit = None;
        let mut new = None;
        chrome.effort = Effort::High;

        let flow = handle_key(
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::BackTab,
                KeyModifiers::NONE,
            )),
            &mut app,
            &mut chrome,
            &mut client,
            &mut quit,
            &mut new,
        );

        assert_eq!(flow, Flow::Continue);
        assert_eq!(chrome.effort, Effort::XHigh, "the key must move the level");
        // And the moving must be *sent*: a level that only changes on screen
        // is the defect this whole change removes.
        match rx.try_recv() {
            Ok(Op::SetEffort { level, .. }) => assert_eq!(level, "xhigh"),
            other => panic!("expected SetEffort, got {other:?}"),
        }
    }

    #[test]
    fn running_agent_keeps_breathing_without_a_streaming_parent() {
        let chrome = Chrome::new("/tmp".into(), "test".into());
        let mut app = App::new();
        app.open_tab(1, "parent");
        app.ingest_delta(1, "[subagent #1 started | worker]\n");
        assert!(needs_tick(&app, &chrome));
        assert_eq!(tick_interval(&app, &chrome), Duration::from_millis(100));
    }

    #[test]
    fn a_visible_toast_keeps_the_loop_waking() {
        // Without this the toast outlives its 3 seconds: the loop has no timer
        // when nothing is streaming, so nothing runs the expiry check.
        let mut chrome = Chrome::new("/tmp".into(), "test-model".into());
        let app = App::new();
        assert!(!needs_tick(&app, &chrome), "an idle loop must not spin");

        chrome.toast("saved");
        assert!(needs_tick(&app, &chrome));

        chrome.toast = None;
        assert!(!needs_tick(&app, &chrome));
    }

    #[test]
    fn a_finished_reply_does_not_keep_the_loop_waking() {
        let chrome = Chrome::new("/tmp".into(), "test-model".into());
        let mut app = App::new();
        app.open_tab(1, "finished");
        let pane = app.active_tab_mut().unwrap().pane_mut();
        pane.begin_turn();
        pane.push_line("› hello");
        pane.push_line("hello");
        pane.finish_turn(10, 10, 0, 0);
        assert!(!needs_tick(&app, &chrome));
    }

    #[test]
    fn no_menu_command_is_sent_to_the_model_as_chat() {
        // Every name the command menu offers must be answered on this side.
        //
        // The bug this pins shipped: `/compact` had no branch, fell through to
        // `Op::SendMessage`, and the agent replied with a paragraph *about*
        // compaction. Exit status was 0 and the reply was fluent, so the only
        // way to notice the command had not run was to know what it should have
        // printed. A new entry in `SLASH` with neither a branch nor a
        // `NOT_IN_TUI` reason fails here.
        let (mut client, mut rx) = quiet_client();
        let mut chrome = Chrome::new("/tmp".into(), "test-model".into());

        for (cmd, _) in ui::SLASH {
            let mut app = App::new();
            app.open_tab(1, "session 1");
            app.pane_for(1).expect("tab").insert_str(cmd);

            submit(&mut app, &mut chrome, &mut client);

            while let Ok(op) = rx.try_recv() {
                assert!(
                    !matches!(op, Op::SendMessage { .. }),
                    "{cmd} was sent to the model as a chat message"
                );
            }

            // 第二条断言：菜单里的命令必须**被认领**——要么有自己的分支，要么在
            // `NOT_IN_TUI` 里给出理由。只看"没发给模型"是不够的：`submit` 末尾那条
            // "unknown or unsupported arguments" 兜底同样没发给模型，于是一条既没有
            // 分支、也没进 NOT_IN_TUI 的新命令会静静通过，而它按下去什么都不做。
            // 这个洞是真的：`/ultracode on` 就这样在菜单旁边活了很久。
            let fell_through = app
                .pane_for(1)
                .expect("tab")
                .rows()
                .iter()
                .any(|r| r.text.contains("unknown or unsupported arguments"));
            assert!(
                !fell_through,
                "{cmd} has neither a branch nor a NOT_IN_TUI reason — it fell through to the unknown-command notice"
            );
        }
    }

    #[test]
    fn new_requests_a_real_reset_and_reset_ack_clears_the_tab() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        app.pane_for(1).unwrap().push_line("old conversation");
        app.pane_for(1).unwrap().insert_str("/new");
        submit(&mut app, &mut chrome, &mut client);
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::ResetSession { session: 1, .. })
        ));
        assert!(
            app.pane_for(1).unwrap().visible_count() > 0,
            "wait for backend acknowledgment"
        );
        handle_modu_event(
            ModuEvent::SessionReset { session: 1 },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert_eq!(app.pane_for(1).unwrap().visible_count(), 0);
        assert_eq!(app.active_tab().unwrap().state(), TabState::Idle);
    }

    #[test]
    fn the_subscribe_echo_does_not_toast_on_startup() {
        // Every tab sends `Subscribe` right after opening, and the in-process
        // backend answers that with the same `SessionCreated`. Without the
        // flag, that echo would fire the notice on every launch.
        let (mut client, _rx) = quiet_client();
        let mut chrome = Chrome::new("/tmp".into(), "test-model".into());
        let mut app = App::new();

        handle_modu_event(
            ModuEvent::SessionCreated { session: 1 },
            &mut app,
            &mut chrome,
            &mut client,
        );
        handle_modu_event(
            ModuEvent::SessionCreated { session: 1 },
            &mut app,
            &mut chrome,
            &mut client,
        );

        assert_eq!(app.len(), 1);
        assert!(
            chrome.toast.is_none(),
            "the subscribe echo must stay silent"
        );
    }

    #[test]
    fn a_refused_command_survives_the_collapsed_view() {
        // The notice **is** the answer to the command. Dropping it the way the
        // collapsed view drops ordinary system rows would leave `/cache`
        // looking like it did nothing; filing it as assistant text would put a
        // notice about what did *not* happen into the final reply. It is kept,
        // and kept as itself.
        let (mut client, _rx) = quiet_client();
        let mut chrome = Chrome::new("/tmp".into(), "test-model".into());
        chrome.transcript = TranscriptMode::Minimal;
        let mut app = App::new();
        app.open_tab(1, "session 1");
        app.pane_for(1).expect("tab").insert_str("/cache");

        submit(&mut app, &mut chrome, &mut client);

        let pane = app.pane_for(1).expect("tab");
        let shown =
            crate::transcript::collapse(pane.rows(), pane.turns(), pane.open_turn(), &|_, _| {
                String::new()
            });
        assert!(
            shown
                .iter()
                .any(|r| r.kind == crate::transcript::LineKind::Notice),
            "the refusal vanished from the collapsed view: {shown:?}"
        );
        // And it did not become model output.
        assert!(
            !shown
                .iter()
                .any(|r| r.kind == crate::transcript::LineKind::Assistant),
            "the notice was filed as the model's reply: {shown:?}"
        );
    }

    #[test]
    fn an_unavailable_command_says_so_instead_of_going_quiet() {
        // Silence would leave the user unable to tell "not supported" from
        // "typed it wrong".
        let (mut client, _rx) = quiet_client();
        let mut chrome = Chrome::new("/tmp".into(), "test-model".into());
        let mut app = App::new();
        app.open_tab(1, "session 1");
        app.pane_for(1).expect("tab").insert_str("/compact");

        submit(&mut app, &mut chrome, &mut client);

        let rows = app.pane_for(1).expect("tab").rows();
        let said = rows.iter().any(|r| r.text.contains("/compact —"));
        assert!(said, "expected an explanation, got {rows:?}");
    }

    #[test]
    fn reconnecting_backs_off_but_stays_quick_at_first() {
        // 本机 unix socket 上的 server 重启是秒级的事：前几次必须快，"接上"这件事
        // 才对得上用户的动作。封顶 30s 是给"一时半会儿起不来"留余地。
        assert_eq!(reconnect_delay(0), Duration::from_millis(500));
        assert_eq!(reconnect_delay(1), Duration::from_secs(1));
        assert_eq!(reconnect_delay(2), Duration::from_secs(2));
        assert_eq!(reconnect_delay(3), Duration::from_secs(4));
        assert_eq!(reconnect_delay(4), Duration::from_secs(8));
        // 指数涨到封顶，之后一直 30s
        assert_eq!(reconnect_delay(5), Duration::from_secs(16));
        assert_eq!(reconnect_delay(6), Duration::from_secs(30));
        assert_eq!(reconnect_delay(9), Duration::from_secs(30));
        assert_eq!(
            reconnect_delay(500),
            Duration::from_secs(30),
            "再多次也不许溢出/无限涨"
        );
    }

    #[test]
    fn reconnecting_refetches_every_tab() {
        // 断开期间服务端什么都可能发生（回合跑完、历史长了），所以每个标签页都要
        // 重新订阅 + 重取历史——少一样就是"连上了但屏幕是旧的"。
        let mut app = App::new();
        app.open_tab(1, "one");
        app.open_tab(2, "two");
        let ops = reattach_ops(&app);
        assert_eq!(ops.len(), 4, "两个标签页 × 两件事：{ops:?}");
        for session in [1, 2] {
            assert!(
                ops.contains(&Op::Subscribe { session }),
                "不重新订阅就收不到事件：{ops:?}"
            );
            assert!(
                ops.contains(&Op::GetWindow {
                    session,
                    from: 0,
                    len: 5000
                }),
                "{ops:?}"
            );
        }
        // 计划由 `Window` 处理器顺带取（那条路本来就在取），这里不重复发
        assert!(!ops.contains(&Op::GetPlan { session: 1 }), "{ops:?}");
    }

    #[test]
    fn reconnecting_clears_the_tabs_before_refetching() {
        // `GetWindow` 是**追加**语义。断开时屏幕上的内容还在（我们没退），重连后
        // 直接重取 = 同一场对话在屏幕上出现两遍。清空要在**发请求之前**。
        let mut app = app_with(&[1]);
        app.pane_for(1).unwrap().push_text("第一轮的回答\n");
        app.pane_for(1).unwrap().insert_str("正在打的草稿");

        let ops = on_reconnected(&mut app);

        let text: String = app
            .pane_for(1)
            .unwrap()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect();
        assert!(
            !text.contains("第一轮的回答"),
            "旧转录必须先清掉，否则重取回来是两份：{text:?}"
        );
        assert_eq!(
            app.pane_for(1).unwrap().input(),
            "正在打的草稿",
            "草稿是用户敲的，清转录不许连带抹掉"
        );
        // 清空是重连这条路的一部分，不是调用点随手少写一句就没了的东西
        assert_eq!(
            ops,
            vec![
                Op::Subscribe { session: 1 },
                Op::GetWindow {
                    session: 1,
                    from: 0,
                    len: 5000
                }
            ],
            "清完之后紧接着是重新订阅 + 重取历史"
        );
    }

    #[test]
    fn a_refetch_after_a_reconnect_says_what_it_could_not_recover() {
        // 断线期间服务端照跑、事件照推，推不出去的字节就没了——重取回来的转录里
        // 那一段**不存在**。这一点必须写出来：用户记得自己看到过"跑了半句"，
        // 重连后那半句不见了，不解释就是"它悄悄丢了我的东西"。
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, _rx) = quiet_client();
        app.mark_reattach_pending();

        handle_modu_event(
            ModuEvent::Window {
                session: 1,
                from: 0,
                turns: Vec::new(),
            },
            &mut app,
            &mut chrome,
            &mut client,
        );

        let text: String = app
            .pane_for(1)
            .unwrap()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect();
        assert!(
            text.contains("transcript refetched"),
            "缺了这句说明：{text:?}"
        );
        assert!(
            text.contains("not delivered"),
            "要说清断开那段没送到：{text:?}"
        );

        // 只报一次：后面每次窗口重放（切回冻结的标签页）都要再来一份，
        // 每来一份都说一遍"断开时丢过东西"就是噪声了。
        app.pane_for(1)
            .unwrap()
            .push_line("--- 分隔 ---".to_string());
        handle_modu_event(
            ModuEvent::Window {
                session: 1,
                from: 0,
                turns: Vec::new(),
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        let text: String = app
            .pane_for(1)
            .unwrap()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect();
        assert_eq!(
            text.matches("transcript refetched").count(),
            1,
            "重连只发生一次，这句话也只能有一句：{text:?}"
        );
    }

    #[test]
    fn a_draft_typed_while_disconnected_is_not_eaten() {
        // 断线时提交会把草稿吃进去、然后 send 失败——用户看到的是"我的话不见了，
        // 屏幕上什么都没发生"。必须留在输入框里。
        let mut app = app_with(&[1]);
        app.set_connected(false);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, _rx) = quiet_client();
        app.pane_for(1).unwrap().insert_str("important message");
        submit(&mut app, &mut chrome, &mut client);
        assert_eq!(
            app.pane_for(1).unwrap().input(),
            "important message",
            "草稿必须还在"
        );
        assert!(
            chrome
                .toast
                .as_ref()
                .is_some_and(|(t, _)| t.contains("not connected")),
            "还要说清为什么"
        );
    }

    #[test]
    fn the_backend_plan_replaces_a_stale_strip() {
        // 条带此前只认"流过去的清单文本"。会话一恢复、或某一轮里模型没重发清单，
        // 它就停在旧版本上——屏幕上"进程在走、列表不刷新"（用户报的正是这个）。
        // 后端那份是权威的：拿到了就照它改。
        let mut app = App::new();
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, _rx) = quiet_client();
        app.open_tab(1, "session 1");
        app.ingest_delta(1, "Todo list (0/2 done)\n  1. [▶] 第1轮\n  2. [ ] 第2轮\n");
        assert_eq!(app.todos(1).map(Vec::len), Some(2));

        handle_modu_event(
            ModuEvent::PlanState {
                session: 1,
                items: vec![
                    modu_protocol::PlanItemView {
                        step: "第1轮".into(),
                        status: modu_protocol::PlanItemStatus::Completed,
                    },
                    modu_protocol::PlanItemView {
                        step: "第2轮".into(),
                        status: modu_protocol::PlanItemStatus::InProgress,
                    },
                ],
            },
            &mut app,
            &mut chrome,
            &mut client,
        );

        let items = app.todos(1).expect("the backend's plan must land");
        assert_eq!(
            items[0].status,
            TodoStatus::Completed,
            "第1轮 在后端那边已经完成了"
        );
        assert_eq!(items[1].status, TodoStatus::InProgress);
        assert_eq!(items[1].step, "第2轮");
    }

    #[test]
    fn an_empty_backend_plan_clears_the_strip() {
        // 后端说"没有计划"，条带就该收走——否则它会一直挂着上一次的清单
        let mut app = App::new();
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, _rx) = quiet_client();
        app.open_tab(1, "session 1");
        app.ingest_delta(1, "Todo list (0/1 done)\n  1. [▶] 旧计划\n");
        assert!(app.todos(1).is_some());
        handle_modu_event(
            ModuEvent::PlanState {
                session: 1,
                items: Vec::new(),
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(app.todos(1).is_none(), "空计划要收走条带");
    }

    #[test]
    fn restoring_a_session_asks_the_backend_for_the_plan() {
        // 恢复会话时窗口重放走的是另一条路（不经过 `ingest_delta`），条带不会自己
        // 长出来——所以要**问后端要**。问在窗口回来那一刻：先有历史，再有计划，
        // 两者的行号才对得上。
        let mut app = App::new();
        app.open_tab(1, "session 1");
        let op = apply_modu_event(
            ModuEvent::Window {
                session: 1,
                from: 0,
                turns: Vec::new(),
            },
            &mut app,
        );
        assert_eq!(op, Some(Op::GetPlan { session: 1 }));
    }

    #[test]
    fn session_created_opens_a_tab_and_subscribes() {
        let mut app = App::new();
        let op = apply_modu_event(ModuEvent::SessionCreated { session: 7 }, &mut app);
        assert_eq!(app.len(), 1);
        assert_eq!(op, Some(Op::Subscribe { session: 7 }));
    }

    #[test]
    fn duplicate_session_created_does_not_open_a_second_tab() {
        // Reconnect or a duplicate notice must not double the tabs
        let mut app = App::new();
        apply_modu_event(ModuEvent::SessionCreated { session: 7 }, &mut app);
        let op = apply_modu_event(ModuEvent::SessionCreated { session: 7 }, &mut app);
        assert_eq!(app.len(), 1);
        assert_eq!(op, None);
    }

    #[test]
    fn every_approval_key_shown_on_screen_is_accepted() {
        // The bug this exists for: the shortcut bar advertised `1 / enter`
        // while the handler matched only `y`. Following the on-screen
        // instruction did nothing, and the session waited forever with the
        // interface looking perfectly healthy.
        for code in [KeyCode::Char('y'), KeyCode::Char('1'), KeyCode::Enter] {
            assert_eq!(
                approval_choice(code),
                Some(ApprovalChoice::Once),
                "{code:?}"
            );
        }
        assert_eq!(
            approval_choice(KeyCode::Char('a')),
            Some(ApprovalChoice::Always)
        );
        for code in [KeyCode::Char('n'), KeyCode::Esc] {
            assert_eq!(
                approval_choice(code),
                Some(ApprovalChoice::Deny),
                "{code:?}"
            );
        }
        // Nothing else answers a blocking prompt by accident. `q` especially:
        // it is what a user presses when they want *out*, and silently
        // approving a tool call because they typed it would be the worst
        // possible reading.
        for code in [
            KeyCode::Char('q'),
            KeyCode::Char('d'),
            KeyCode::Char(' '),
            KeyCode::Tab,
        ] {
            assert_eq!(approval_choice(code), None, "{code:?} must not answer");
        }

        // …and the line on screen names every one of them, so the two cannot
        // drift apart again in either direction.
        for token in ["y", "1", "enter", "a", "n", "esc"] {
            assert!(
                APPROVAL_KEYS.contains(token),
                "{token:?} is accepted but not advertised: {APPROVAL_KEYS}"
            );
        }
    }

    #[test]
    fn deltas_land_in_the_right_tab() {
        // Core routing guarantee: two sessions outputting at once must not cross
        let mut app = app_with(&[1, 2]);
        apply_modu_event(
            ModuEvent::Delta {
                session: 1,
                text: "one".into(),
            },
            &mut app,
        );
        apply_modu_event(
            ModuEvent::Delta {
                session: 2,
                text: "two".into(),
            },
            &mut app,
        );
        apply_modu_event(
            ModuEvent::Delta {
                session: 1,
                text: " more".into(),
            },
            &mut app,
        );

        assert_eq!(app.tabs()[0].pane().current_line(), "one more");
        assert_eq!(app.tabs()[1].pane().current_line(), "two");
    }

    #[test]
    fn deltas_for_unknown_sessions_are_ignored_not_panicking() {
        let mut app = app_with(&[1]);
        apply_modu_event(
            ModuEvent::Delta {
                session: 999,
                text: "stray".into(),
            },
            &mut app,
        );
        assert_eq!(app.len(), 1);
        assert_eq!(app.tabs()[0].pane().current_line(), "");
    }

    #[test]
    fn turn_complete_resets_streaming_and_records_cache_hit() {
        let mut app = app_with(&[1]);
        app.set_state(1, TabState::Streaming);
        app.pane_for(1).unwrap().begin_turn();
        app.pane_for(1).unwrap().mark_turn_start();

        apply_modu_event(
            ModuEvent::TurnComplete {
                session: 1,
                usage: UsageView {
                    prompt_tokens: 1000,
                    completion_tokens: 50,
                    model_ms: 5_000,
                    cache_read_tokens: 800,
                    cache_write_tokens: 0,
                },
            },
            &mut app,
        );

        assert_eq!(app.state_of(1), Some(TabState::Idle));
        // wire prompt total already includes cache: 800 / 1000 → 80%
        assert!((app.tabs()[0].pane().status().cache_hit_pct - 80.0).abs() < 0.01);
        assert_eq!(
            app.tabs()[0].pane().turns().get(1).and_then(|t| t.model_ms),
            Some(5_000),
            "the model-only duration reaches the turn footer for TPS"
        );
    }

    #[test]
    fn zero_usage_does_not_produce_a_nan_cache_rate() {
        // Division by zero produces NaN, and NaN pollutes rendering all the way
        let mut app = app_with(&[1]);
        apply_modu_event(
            ModuEvent::TurnComplete {
                session: 1,
                usage: UsageView::default(),
            },
            &mut app,
        );
        let pct = app.tabs()[0].pane().status().cache_hit_pct;
        assert!(!pct.is_nan(), "cache rate must not be NaN");
    }

    #[test]
    fn errors_mark_the_tab_and_show_the_message() {
        let mut app = app_with(&[1]);
        apply_modu_event(
            ModuEvent::Error {
                session: 1,
                message: "connection timed out".into(),
                fatal: false,
            },
            &mut app,
        );
        assert_eq!(app.state_of(1), Some(TabState::Error));
        // push_line commits the line immediately, so look at lines() not current_line()
        assert!(
            app.tabs()[0]
                .pane()
                .rows()
                .iter()
                .any(|r| r.text.contains("connection timed out"))
        );
    }

    #[test]
    fn compaction_is_surfaced_to_the_user() {
        // Context being compacted is a major event; the user should see it,
        // not just have content silently shrink
        let mut app = app_with(&[1]);
        apply_modu_event(
            ModuEvent::Compacted {
                session: 1,
                kept_from: 30,
                freed_tokens: 5000,
            },
            &mut app,
        );
        assert!(
            app.tabs()[0]
                .pane()
                .rows()
                .iter()
                .any(|r| r.text.contains("5000"))
        );
    }

    fn mcp_view(
        name: &str,
        status: modu_protocol::McpStatus,
        enabled: bool,
    ) -> modu_protocol::McpServerView {
        modu_protocol::McpServerView {
            name: name.into(),
            scope: "user".into(),
            transport: "http".into(),
            target: "https://x/mcp".into(),
            enabled,
            status,
            error: None,
            server: Some("srv 1".into()),
            tools: vec![modu_protocol::McpItemView {
                name: "search".into(),
                description: "Search".into(),
                arguments: vec![],
            }],
            prompts: vec![modu_protocol::McpItemView {
                name: "review".into(),
                description: "Review a PR".into(),
                arguments: vec!["pr".into(), "focus?".into()],
            }],
            resources: false,
            authenticated: Some(false),
            login_url: None,
        }
    }

    #[test]
    fn slash_mcp_lists_servers_and_toggles_one_from_its_menu() {
        use modu_protocol::McpStatus;
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/w".into(), "m".into());
        let (mut client, mut rx) = quiet_client();
        app.mcp = vec![
            mcp_view("gh", McpStatus::Connected, true),
            mcp_view("db", McpStatus::Disabled, false),
        ];
        submit_line("/mcp", &mut app, &mut chrome, &mut client);
        assert!(matches!(rx.try_recv(), Ok(Op::ListMcp { session: 1 })));
        let Overlay::Pick {
            picker,
            action: PickAction::McpList,
        } = &chrome.overlay
        else {
            panic!("{:?}", chrome.overlay)
        };
        assert_eq!(picker.items[0].label, "✔ gh");
        assert!(
            picker.items[0]
                .hint
                .starts_with("connected · 1 tool · 1 prompt")
        );
        assert_eq!(picker.items[1].label, "○ db");

        // Enter on `db` opens its menu; the first action is Enable.
        commit_pick(
            PickAction::McpList,
            "db",
            &mut app,
            &mut chrome,
            &mut client,
        );
        let Overlay::Pick {
            picker,
            action: PickAction::McpAction,
        } = &chrome.overlay
        else {
            panic!()
        };
        assert_eq!(picker.selected(), Some("toggle:db"));
        assert_eq!(picker.items[1].label, "Enable");
        assert!(picker.items.iter().any(|i| i.label == "Authenticate"));
        commit_pick(
            PickAction::McpAction,
            "toggle:db",
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(
            matches!(rx.try_recv(), Ok(Op::SetMcpEnabled { session: 1, ref name, enabled: true }) if name == "db")
        );

        // The backend's report refreshes the open menu in place.
        app.mcp[1] = mcp_view("db", McpStatus::Connected, true);
        handle_modu_event(
            ModuEvent::McpServers {
                session: 1,
                servers: app.mcp.clone(),
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        let Overlay::Pick { picker, .. } = &chrome.overlay else {
            panic!()
        };
        assert_eq!(picker.items[1].label, "Disable");
        // …and its prompts reach the slash menu.
        assert!(
            chrome
                .mcp_prompts
                .iter()
                .any(|(c, _)| c == "/mcp__db__review")
        );
    }

    #[test]
    fn mcp_subcommands_and_prompts_reach_the_backend() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/w".into(), "m".into());
        let (mut client, mut rx) = quiet_client();
        submit_line("/mcp disable gh", &mut app, &mut chrome, &mut client);
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::SetMcpEnabled { enabled: false, .. })
        ));
        submit_line("/mcp auth gh", &mut app, &mut chrome, &mut client);
        assert!(matches!(rx.try_recv(), Ok(Op::McpAuthenticate { .. })));
        // An MCP prompt is a message for the backend to expand, not an unknown command.
        submit_line("/mcp__gh__review 123", &mut app, &mut chrome, &mut client);
        let sent = std::iter::from_fn(|| rx.try_recv().ok())
            .find(|op| matches!(op, Op::SendMessage { .. }));
        assert!(
            matches!(sent, Some(Op::SendMessage { ref text, .. }) if text == "/mcp__gh__review 123"),
            "{sent:?}"
        );
        assert!(is_command_with_args("/mcp__gh__review 123"));
    }

    #[test]
    fn goal_restart_discards_then_runs_and_discard_only_discards() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/w".into(), "m".into());
        let (mut client, mut rx) = quiet_client();
        submit_line(
            "/goal restart fix the parser",
            &mut app,
            &mut chrome,
            &mut client,
        );
        let sent: Vec<Op> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let discard = sent
            .iter()
            .position(|op| matches!(op, Op::DiscardGoal { session: 1 }));
        let run = sent.iter().position(|op| matches!(op, Op::RunGoal { objective, research: false, .. } if objective == "fix the parser"));
        assert!(
            matches!((discard, run), (Some(d), Some(r)) if d < r),
            "{sent:?}"
        );

        submit_line("/goal discard", &mut app, &mut chrome, &mut client);
        let sent: Vec<Op> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            sent.iter()
                .any(|op| matches!(op, Op::DiscardGoal { session: 1 })),
            "{sent:?}"
        );
        assert!(
            !sent.iter().any(|op| matches!(op, Op::RunGoal { .. })),
            "{sent:?}"
        );
    }

    #[test]
    fn a_restored_session_pairs_each_call_with_its_result() {
        // The server keeps calls on the assistant turn and results on the tool
        // turn. 0.4.13 only read calls from the tool turn, so a restored session
        // showed bare previews with no call above them.
        use crate::transcript::ToolStatus;
        use modu_protocol::{RoleView, ToolResultView, TurnView};
        let mut app = app_with(&[1]);
        let turn = |role,
                    text: &str,
                    calls: Vec<&str>,
                    ids: Vec<&str>,
                    results: Vec<ToolResultView>,
                    tool| TurnView {
            role,
            text: text.into(),
            tokens: 1,
            tool_calls: calls.into_iter().map(String::from).collect(),
            output_preview: String::new(),
            is_tool_result: tool,
            tool_call_ids: ids.into_iter().map(String::from).collect(),
            tool_results: results,
        };
        apply_modu_event(
            ModuEvent::Window {
                session: 1,
                from: 0,
                turns: vec![
                    turn(RoleView::User, "q", vec![], vec![], vec![], false),
                    turn(
                        RoleView::Assistant,
                        "看一下",
                        vec!["Read(a.rs)", "Bash(ls)"],
                        vec!["r", "b"],
                        vec![],
                        false,
                    ),
                    turn(
                        RoleView::Tool,
                        "",
                        vec![],
                        vec![],
                        vec![
                            ToolResultView {
                                call_id: "b".into(),
                                ok: false,
                                preview: "  │ no such dir\n".into(),
                            },
                            ToolResultView {
                                call_id: "r".into(),
                                ok: true,
                                preview: "  │ fn a()\n".into(),
                            },
                        ],
                        true,
                    ),
                    turn(RoleView::Assistant, "好了", vec![], vec![], vec![], false),
                ],
            },
            &mut app,
        );
        let pane = app.tabs()[0].pane();
        let tools: Vec<_> = pane
            .rows()
            .iter()
            .filter_map(|r| r.tool.as_deref())
            .collect();
        assert_eq!(tools.len(), 2);
        assert_eq!(
            (tools[0].headline.as_str(), tools[0].status),
            ("Bash(ls)", ToolStatus::Failed)
        );
        assert_eq!(tools[0].preview, vec!["no such dir".to_string()]);
        assert_eq!(
            (tools[1].headline.as_str(), tools[1].status),
            ("Read(a.rs)", ToolStatus::Ok)
        );
        assert!(pane.rows().iter().any(|r| r.text == "好了"));
    }

    #[test]
    fn window_events_rebuild_a_frozen_tab() {
        let mut app = app_with(&[1]);
        use modu_protocol::{RoleView, TurnView};
        apply_modu_event(
            ModuEvent::Window {
                session: 1,
                from: 0,
                turns: vec![
                    TurnView {
                        role: RoleView::User,
                        text: "previous question".into(),
                        tokens: 10,
                        tool_calls: vec![],
                        output_preview: String::new(),
                        is_tool_result: false,
                        tool_call_ids: vec![],
                        tool_results: vec![],
                    },
                    TurnView {
                        role: RoleView::Tool,
                        text: String::new(),
                        tokens: 5,
                        tool_calls: vec!["Bash(ls)".into()],
                        output_preview: "  │ a.txt\n  │ b.txt\n".into(),
                        is_tool_result: true,
                        tool_call_ids: vec![],
                        tool_results: vec![],
                    },
                ],
            },
            &mut app,
        );
        let lines: Vec<&str> = app.tabs()[0]
            .pane()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect();
        assert!(lines.iter().any(|l| l.contains("previous question")));
        assert!(lines.iter().any(|l| l.contains("Bash(ls)")));
        // Showing only the call and not the result, the user cannot tell what
        // the agent actually read
        assert!(
            lines.iter().any(|l| l.contains("a.txt")),
            "tool result must be shown: {lines:?}"
        );
    }

    #[test]
    fn tool_turn_without_a_preview_leaves_no_blank_line() {
        // Pushing an empty line for an empty result accumulates a blank slab
        // after several calls
        let mut app = app_with(&[1]);
        use modu_protocol::{RoleView, TurnView};
        apply_modu_event(
            ModuEvent::Window {
                session: 1,
                from: 0,
                turns: vec![TurnView {
                    role: RoleView::Tool,
                    text: String::new(),
                    tokens: 1,
                    tool_calls: vec!["Write(a.txt)".into()],
                    output_preview: String::new(),
                    is_tool_result: true,
                    tool_call_ids: vec![],
                    tool_results: vec![],
                }],
            },
            &mut app,
        );
        let lines: Vec<&str> = app.tabs()[0]
            .pane()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect();
        assert_eq!(
            lines.len(),
            1,
            "should only have the tool-call line: {lines:?}"
        );
        assert!(lines[0].contains("Write(a.txt)"));
    }

    #[test]
    fn approval_request_pauses_the_tab_and_shows_what_is_being_asked() {
        // The session is stopped waiting for an answer; the prompt must be
        // visible and complete
        let mut app = app_with(&[1]);
        app.set_state(1, TabState::Streaming);

        apply_modu_event(
            ModuEvent::ApprovalNeeded {
                session: 1,
                request_id: 9,
                tool: "Write".into(),
                preview: "Write(/tmp/x.txt)".into(),
                reason: "outside the workspace".into(),
                agent: None,
            },
            &mut app,
        );

        // Must not keep showing "generating" — it is not generating, it is stuck
        assert_eq!(app.state_of(1), Some(TabState::AwaitingApproval));
        assert_eq!(
            app.active_pending_approval().map(|(id, _)| id),
            Some(9),
            "must record request_id, otherwise the answer has nowhere to go"
        );
        let lines: Vec<&str> = app.tabs()[0]
            .pane()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect();
        assert!(
            lines.iter().any(|l| l.contains("/tmp/x.txt")),
            "must say what is being approved"
        );
        assert!(
            lines.iter().any(|l| l.contains("outside the workspace")),
            "must say why"
        );
        assert!(
            lines.iter().any(|l| l.contains('y') && l.contains('n')),
            "must give options"
        );
    }

    #[test]
    fn approval_requests_do_not_leak_into_other_tabs() {
        let mut app = app_with(&[1, 2]);
        apply_modu_event(
            ModuEvent::ApprovalNeeded {
                session: 2,
                request_id: 1,
                tool: "Bash".into(),
                preview: "Bash(rm -rf /tmp/x)".into(),
                reason: "outside the workspace".into(),
                agent: None,
            },
            &mut app,
        );
        assert_eq!(app.state_of(2), Some(TabState::AwaitingApproval));
        assert_eq!(
            app.state_of(1),
            Some(TabState::Idle),
            "the other session is unaffected"
        );
    }

    #[test]
    fn context_usage_updates_the_status_bar() {
        let mut app = app_with(&[1]);
        apply_modu_event(
            ModuEvent::ContextUsage {
                session: 1,
                used_tokens: 12_345,
                window: 670_000,
            },
            &mut app,
        );
        let s = app.tabs()[0].pane().status();
        assert_eq!(s.context_tokens, 12_345);
        assert_eq!(s.context_window, 670_000);
        let pct = s.context_pct().unwrap();
        assert!((pct - (12345.0 / 670_000.0 * 100.0)).abs() < 0.01);
    }

    #[test]
    fn events_for_one_session_do_not_touch_anothers_state() {
        let mut app = app_with(&[1, 2]);
        app.set_state(2, TabState::Streaming);

        apply_modu_event(
            ModuEvent::Error {
                session: 1,
                message: "only affects the first".into(),
                fatal: false,
            },
            &mut app,
        );

        assert_eq!(app.state_of(1), Some(TabState::Error));
        assert_eq!(
            app.state_of(2),
            Some(TabState::Streaming),
            "the second session must not be involved"
        );
        assert_eq!(app.tabs()[1].pane().visible_count(), 0);
    }

    // ───────────── 0.4.19 structured sub-agents ─────────────

    fn sub(session: u64, update: modu_protocol::SubagentUpdate) -> ModuEvent {
        ModuEvent::Subagent { session, update }
    }

    fn started(id: u64, agent_type: &str) -> modu_protocol::SubagentUpdate {
        modu_protocol::SubagentUpdate::Started {
            id,
            parent: None,
            depth: 1,
            topic: format!("topic {id}"),
            agent_type: agent_type.into(),
            model: "m".into(),
            background: true,
        }
    }

    #[test]
    fn structured_subagent_events_fill_the_strip_and_the_child_pane() {
        use modu_protocol::SubagentUpdate as U;
        let mut app = app_with(&[1]);
        apply_modu_event(sub(1, started(2, "Explore")), &mut app);
        apply_modu_event(
            sub(
                1,
                U::ToolStarted {
                    id: 2,
                    call_id: "c1".into(),
                    name: "Read".into(),
                    headline: "Read(src/a.rs)".into(),
                },
            ),
            &mut app,
        );
        apply_modu_event(
            sub(
                1,
                U::Text {
                    id: 2,
                    text: "⚙ Read(src/a.rs)\nfound it\n".into(),
                },
            ),
            &mut app,
        );
        apply_modu_event(
            sub(
                1,
                U::ToolFinished {
                    id: 2,
                    call_id: "c1".into(),
                    ok: true,
                    preview: "1 line".into(),
                    diff: None,
                },
            ),
            &mut app,
        );
        let tree = app.subagent_tree();
        assert_eq!(tree.len(), 1);
        let child = tree[0].agent;
        assert_eq!(child.status, crate::subagent::SubagentStatus::Running);
        assert!(
            tree[0].headline().contains("Explore"),
            "{}",
            tree[0].headline()
        );
        assert_eq!(child.tool_calls, 1);
        // The ⚙ text copy is dropped: the card already shows the call.
        let tools = child
            .pane
            .rows()
            .iter()
            .filter(|r| r.tool.is_some())
            .count();
        let copies = child
            .pane
            .rows()
            .iter()
            .filter(|r| r.tool.is_none() && r.text.starts_with('⚙'))
            .count();
        assert_eq!((tools, copies), (1, 0));
        drop(tree);
        apply_modu_event(
            sub(
                1,
                U::Finished {
                    id: 2,
                    ok: true,
                    tokens: 120,
                    elapsed_ms: 9,
                    tool_calls: 1,
                },
            ),
            &mut app,
        );
        let tree = app.subagent_tree();
        assert_eq!(tree[0].agent.status, crate::subagent::SubagentStatus::Done);
        assert_eq!(tree[0].agent.tokens, 120);
    }

    #[test]
    fn a_new_message_keeps_running_background_children_on_the_strip() {
        use modu_protocol::SubagentUpdate as U;
        let mut app = app_with(&[1]);
        apply_modu_event(sub(1, started(2, "general-purpose")), &mut app);
        apply_modu_event(sub(1, started(3, "general-purpose")), &mut app);
        apply_modu_event(
            sub(
                1,
                U::Finished {
                    id: 3,
                    ok: true,
                    tokens: 1,
                    elapsed_ms: 1,
                    tool_calls: 0,
                },
            ),
            &mut app,
        );
        app.begin_user_message(1);
        let ids: Vec<u64> = app.subagent_tree().iter().map(|r| r.agent.id).collect();
        assert_eq!(ids, vec![2]);
    }

    #[test]
    fn an_auto_turn_opens_a_turn_without_a_prompt() {
        let mut app = app_with(&[1]);
        apply_modu_event(
            ModuEvent::AutoTurn {
                session: 1,
                reason: "background agents finished".into(),
            },
            &mut app,
        );
        assert_eq!(app.tabs()[0].state(), TabState::Streaming);
        assert!(
            app.tabs()[0]
                .pane()
                .rows()
                .iter()
                .any(|r| r.text.contains("[Background agents finished"))
        );
    }

    #[test]
    fn an_approval_from_a_child_names_it() {
        let mut app = app_with(&[1]);
        apply_modu_event(sub(1, started(4, "Explore")), &mut app);
        apply_modu_event(
            ModuEvent::ApprovalNeeded {
                session: 1,
                request_id: 1,
                tool: "Bash".into(),
                preview: "Bash(curl x)".into(),
                reason: "network".into(),
                agent: Some(modu_protocol::AgentTag {
                    id: 4,
                    topic: "topic 4".into(),
                    agent_type: "Explore".into(),
                }),
            },
            &mut app,
        );
        let text: Vec<&str> = app.tabs()[0]
            .pane()
            .rows()
            .iter()
            .map(|r| r.text.as_str())
            .collect();
        assert!(
            text.iter().any(|t| t.contains("↳ from agent #1 · Explore")),
            "{text:?}"
        );
    }

    #[test]
    fn x_in_the_tasks_pane_stops_the_highlighted_child() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();
        apply_modu_event(sub(1, started(7, "general-purpose")), &mut app);
        chrome.tasks_open = true;
        chrome.focus = Focus::Tasks;
        press(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::CancelSubagent {
                session: 1,
                agent: 7
            })
        ));
        apply_modu_event(
            sub(
                1,
                modu_protocol::SubagentUpdate::Finished {
                    id: 7,
                    ok: false,
                    tokens: 0,
                    elapsed_ms: 1,
                    tool_calls: 0,
                },
            ),
            &mut app,
        );
        press(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(
            rx.try_recv().is_err(),
            "a finished child is not asked to stop"
        );
    }

    #[test]
    fn the_child_frame_draws_edit_diffs() {
        use modu_protocol::{DiffLineView, DiffTag, FileDiffView, SubagentUpdate as U};
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        apply_modu_event(sub(1, started(2, "general-purpose")), &mut app);
        apply_modu_event(
            sub(
                1,
                U::ToolStarted {
                    id: 2,
                    call_id: "e".into(),
                    name: "Edit".into(),
                    headline: "Edit(src/lib.rs)".into(),
                },
            ),
            &mut app,
        );
        apply_modu_event(
            sub(
                1,
                U::ToolFinished {
                    id: 2,
                    call_id: "e".into(),
                    ok: true,
                    preview: String::new(),
                    diff: Some(FileDiffView {
                        added: 1,
                        removed: 1,
                        created: false,
                        lines: vec![
                            DiffLineView {
                                tag: DiffTag::Removed,
                                line: 3,
                                text: "OLD_LINE_TEXT".into(),
                            },
                            DiffLineView {
                                tag: DiffTag::Added,
                                line: 3,
                                text: "NEW_LINE_TEXT".into(),
                            },
                        ],
                        omitted: 0,
                    }),
                },
            ),
            &mut app,
        );
        chrome.viewing = Some(2);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|f| crate::ui::draw(f, &mut app, &mut chrome))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            screen.contains("NEW_LINE_TEXT") && screen.contains("OLD_LINE_TEXT"),
            "diff missing from the child frame"
        );
        assert!(screen.contains("Edit(src/lib.rs)") || screen.contains("Update(src/lib.rs)"));
    }

    #[test]
    fn pool_commands_save_activate_and_surface_failover_events() {
        let mut app = app_with(&[1]);
        let mut chrome = Chrome::new("/tmp".into(), "test".into());
        let (mut client, mut rx) = quiet_client();

        submit_line(
            "/pool set go-auto --apis opencode-go-1,opencode-go-2 --models deepseek-v4.1-flash,glm-5 --strategy priority --cooldown 900",
            &mut app,
            &mut chrome,
            &mut client,
        );
        match rx.try_recv() {
            Ok(Op::SaveModelGroup {
                session: 1,
                group,
                activate: true,
            }) => {
                assert_eq!(group.name, "go-auto");
                assert_eq!(group.strategy, "priority");
                assert_eq!(group.cooldown_secs, 900);
                assert_eq!(group.routes.len(), 4);
                assert_eq!(group.routes[0].profile, "opencode-go-1");
                assert_eq!(
                    group.routes[0].model.as_deref(),
                    Some("deepseek-v4.1-flash")
                );
                assert_eq!(group.routes[3].profile, "opencode-go-2");
                assert_eq!(group.routes[3].model.as_deref(), Some("glm-5"));
            }
            other => panic!("expected SaveModelGroup, got {other:?}"),
        }

        handle_modu_event(
            ModuEvent::SubscriptionFailover {
                session: 1,
                group: "go-auto".into(),
                from: "opencode-go-1".into(),
                to: "opencode-go-2".into(),
                model: "deepseek-v4.1-flash".into(),
                base_url: "https://opencode.ai/zen/go/v1".into(),
                reason: "quota limit".into(),
            },
            &mut app,
            &mut chrome,
            &mut client,
        );
        assert!(chrome.model_label.contains("opencode-go-2"));
        assert_eq!(chrome.next_model, "deepseek-v4.1-flash");

        submit_line("/pool next", &mut app, &mut chrome, &mut client);
        assert!(matches!(
            rx.try_recv(),
            Ok(Op::RotateModelGroup {
                session: 1,
                reset_cooldowns: false
            })
        ));
    }
}
