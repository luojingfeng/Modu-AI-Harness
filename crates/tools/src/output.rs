//! Bounded incremental stdout/stderr, consumed once across concurrent pollers.
use std::sync::Mutex;
#[derive(Debug, Default)]
pub struct OutputFeed {
    state: Mutex<State>,
}
#[derive(Debug, Default)]
struct State {
    chunks: std::collections::VecDeque<String>,
    bytes: usize,
    omitted: bool,
    tails: [Vec<u8>; 2],
}
impl OutputFeed {
    pub fn push(&self, stream: usize, bytes: &[u8]) {
        let mut state = self.state.lock().unwrap();
        state.tails[stream].extend_from_slice(bytes);
        let end = match std::str::from_utf8(&state.tails[stream]) {
            Ok(_) => state.tails[stream].len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => state.tails[stream].len(),
        };
        let mut text = String::from_utf8_lossy(&state.tails[stream][..end]).into_owned();
        state.tails[stream].drain(..end);
        if text.is_empty() {
            return;
        }
        if stream == 1 {
            text.insert_str(0, "[stderr] ");
        }
        const CAP: usize = 32 * 1024;
        if text.len() > CAP {
            let mut from = text.len() - CAP;
            while !text.is_char_boundary(from) {
                from += 1;
            }
            text = text[from..].into();
            state.omitted = true;
        }
        while state.bytes + text.len() > CAP {
            if let Some(old) = state.chunks.pop_front() {
                state.bytes -= old.len();
                state.omitted = true;
            } else {
                break;
            }
        }
        state.bytes += text.len();
        state.chunks.push_back(text);
    }
    pub fn drain(&self) -> String {
        let mut state = self.state.lock().unwrap();
        let mut text = if state.omitted {
            "[incremental output omitted older bytes]\n".to_string()
        } else {
            String::new()
        };
        for chunk in state.chunks.drain(..) {
            text.push_str(&chunk);
        }
        state.bytes = 0;
        state.omitted = false;
        text
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn split_utf8_and_stderr_are_retained_once() {
        let feed = super::OutputFeed::default();
        let bytes = "你好".as_bytes();
        feed.push(0, &bytes[..2]);
        assert_eq!(feed.drain(), "");
        feed.push(0, &bytes[2..]);
        feed.push(1, b"warning");
        assert_eq!(feed.drain(), "你好[stderr] warning");
        assert!(feed.drain().is_empty());
    }
}
