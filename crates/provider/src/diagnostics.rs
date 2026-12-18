//! 进程内前端独占终端时，把供应商诊断交给界面，而不是直接写 stderr。
//!
//! 两种接管方式，二选一，先到先得：
//! - [`capture`]：内嵌 TUI（`modu` CLI 里跑的 agent）用通道把诊断送进对话历史；
//! - [`capture_to_file`]：服务端没有屏幕，但它的 stderr 可能是**别的进程**正在画的全屏
//!   TUI 所用的同一个 tty。诊断裸写过去会落在光标所在处——在 TUI 里那就是输入框
//!   （实测：`[retry 1/5, waiting 5s] HTTP error: …` 覆盖了 `❯ ` 后面的占位符）。
//!   服务端因此把诊断落到自己的日志文件。
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tokio::sync::mpsc;

enum Sink {
    /// In-process front end: the receiver renders these into the conversation.
    Channel(mpsc::UnboundedSender<String>),
    /// A daemon with no screen of its own: append to a log file instead of a shared tty.
    File(PathBuf),
}

static SINK: Mutex<Option<Sink>> = Mutex::new(None);

pub struct DiagnosticsGuard {
    _private: (),
}

/// 只允许一个进程内前端接管；退出时恢复普通 REPL / 服务端日志行为。
pub fn capture() -> Result<(DiagnosticsGuard, mpsc::UnboundedReceiver<String>), &'static str> {
    let mut sink = SINK.lock().unwrap_or_else(|error| error.into_inner());
    if sink.is_some() {
        return Err("provider diagnostics are already captured");
    }
    let (sender, receiver) = mpsc::unbounded_channel();
    *sink = Some(Sink::Channel(sender));
    Ok((DiagnosticsGuard { _private: () }, receiver))
}

/// Take over diagnostics and append them to `path` instead of stderr.
///
/// The caller keeps the guard: dropping it restores the stderr fallback.
pub fn capture_to_file(path: impl Into<PathBuf>) -> Result<DiagnosticsGuard, &'static str> {
    let mut sink = SINK.lock().unwrap_or_else(|error| error.into_inner());
    if sink.is_some() {
        return Err("provider diagnostics are already captured");
    }
    *sink = Some(Sink::File(path.into()));
    Ok(DiagnosticsGuard { _private: () })
}

pub(crate) fn emit(message: String) {
    let sink = SINK
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    match sink {
        // 接管期间即使前端刚关闭，也不再向全屏终端裸写一行。
        Some(Sink::Channel(sender)) => {
            let _ = sender.send(message);
        }
        Some(Sink::File(path)) => {
            let _ = append_line(&path, &message);
        }
        None => eprintln!("{message}"),
    }
}

fn append_line(path: &Path, message: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{message}")
}

impl Clone for Sink {
    fn clone(&self) -> Self {
        match self {
            Self::Channel(sender) => Self::Channel(sender.clone()),
            Self::File(path) => Self::File(path.clone()),
        }
    }
}

impl Drop for DiagnosticsGuard {
    fn drop(&mut self) {
        *SINK.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One process-wide sink means these tests must run one at a time, and must leave the
    /// fallback in place for every other test in the crate.
    fn with_exclusive_sink(test: impl FnOnce()) {
        static LOCK: Mutex<()> = Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());
        *SINK.lock().unwrap_or_else(|error| error.into_inner()) = None;
        test();
        *SINK.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }

    #[test]
    fn file_sink_appends_without_touching_stderr() {
        with_exclusive_sink(|| {
            let path = std::env::temp_dir()
                .join(format!("modu-diagnostics-test-{}.log", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let guard = capture_to_file(&path).expect("first capture wins");
            emit("[retry 1/5, waiting 5s] HTTP error".to_string());
            emit("second line".to_string());
            let log = std::fs::read_to_string(&path).expect("diagnostics log");
            assert!(log.contains("[retry 1/5, waiting 5s] HTTP error"), "{log}");
            // Other tests run in parallel and share this process-wide sink, so their retry lines
            // can land here too: assert our two lines and their order, not the file's length.
            let first = log.find("[retry 1/5, waiting 5s] HTTP error");
            let second = log.find("second line");
            assert!(second > first, "our lines keep their order: {log}");
            drop(guard);
            // After the guard is dropped the fallback is stderr again: the file stops growing.
            emit("after drop".to_string());
            let after = std::fs::read_to_string(&path).expect("diagnostics log");
            assert!(!after.contains("after drop"), "{after}");
            let _ = std::fs::remove_file(&path);
        });
    }

    #[test]
    fn a_second_capture_is_refused() {
        with_exclusive_sink(|| {
            let first = capture().expect("first capture wins");
            assert!(capture_to_file(std::env::temp_dir().join("unused.log")).is_err());
            drop(first);
            assert!(capture_to_file(std::env::temp_dir().join("unused.log")).is_ok());
        });
    }
}
