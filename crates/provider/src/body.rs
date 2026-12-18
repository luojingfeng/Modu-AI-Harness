//! 请求体的编码：**先数一遍长度，再流式写出去**。
//!
//! # 为什么不是 `serde_json::to_vec`
//!
//! 原来 `stream()` 的做法是 `to_vec(&to_wire(req))` 得到一份完整的字节体，
//! 交给 HTTP 层。这份字节体要活到"上传完 + 收到响应头"——实测 100 个回合同时
//! 在飞时，100 × 3.6 MB = **367 MB** 同时躺在堆上（`xtask mem-live` 的真机数字：
//! 峰值 962 MB / 1 GiB 预算）。而其中**没有任何一份是必须完整存在的**：HTTP 允许
//! 边算边发。
//!
//! # 两条硬约束，决定了这里为什么长这样
//!
//! 1. **字节必须和 `to_vec` 完全一致。** 前缀缓存建立在"同一段历史上一回合发了
//!    什么字节、这一回合还是那些字节"之上（`crates/cli/tests/cache_prefix_stability.rs`）。
//!    所以这里用的是**同一个 `serde_json` serializer**（`to_writer`），而不是手写
//!    JSON 骨架——手写迟早会在某个转义或字段顺序上和 serializer 分道扬镳，而那种
//!    漂移不会报错，只会让缓存静默失效。
//! 2. **长度要能提前知道**（`Content-Length`，不走 chunked）。本地假后端
//!    （`client.rs` 的 `scripted_server`、`xtask/mem_live.rs` 的 `serve_mock`）
//!    都靠 `content-length` 读请求体；改成 chunked 会同时打坏测试和真机探针。
//!    代价是序列化跑两遍——但第二遍是流式的，第一遍一个字节都不落地。

use std::io::{self, Write};

use bytes::Bytes;
use serde::Serialize;

/// 一次编码的长度信息。
pub struct BodyLen {
    /// 请求体的字节数，用作 `Content-Length`。
    pub bytes: usize,
    /// 字符数。限流（`max_request_chars`）数的是**字符**不是字节——
    /// 中文会话里两者差三倍，用错单位会让上限形同虚设。
    pub chars: usize,
    /// 其中 ASCII 字符的个数。宽字符 = `chars - ascii`。
    ///
    /// 顺手数出来的：token 估计按"ASCII 四个一 token、宽字符四分之三个一 token"
    /// 算（`modu_core::estimate_tokens`），只知道字符总数是不够的。
    /// prewarm 要问"这段前缀有多大"，而它不该为了这个问题把几 MB 物化出来。
    pub ascii: usize,
}

impl BodyLen {
    /// 宽字符（非 ASCII）个数。
    pub fn wide(&self) -> usize {
        self.chars - self.ascii
    }
}

/// 流式写出的分块大小。
///
/// 16 KiB：小到"在飞的数据"可以忽略（100 个请求 × 几个块 ≈ 几 MB，
/// 而不是 367 MB），大到不至于让一次 3.6 MB 的请求变成 200 多次通道往返。
const CHUNK: usize = 16 * 1024;

/// 通道容量（块数）。**必须有界**：无界通道等于把整个请求体攒在队列里，
/// 峰值回到改造前。有界才有背压——网络慢的时候阻塞的是序列化那一侧。
const QUEUE: usize = 2;

/// 数一遍：字节数 + 字符数，不物化任何东西。
pub fn count_body<T: Serialize>(wire: &T) -> Result<BodyLen, crate::ClientError> {
    let mut counter = Counter::default();
    serde_json::to_writer(&mut counter, wire)
        .map_err(|e| crate::ClientError::Parse(e.to_string()))?;
    Ok(BodyLen {
        bytes: counter.bytes,
        chars: counter.chars,
        ascii: counter.ascii,
    })
}

/// 边序列化边发块。
///
/// `len` 是 `count_body` 数出来的字节数，只用来**断言**流里确实出去了这么多——
/// 少了说明 serializer 两次跑出了不同结果（前缀缓存会因此静默失效），
/// 这种错必须当场炸掉，而不是留下一个"缓存命中率莫名下降"的谜。
/// `write` 在阻塞池上跑一次，把请求体写进这个 writer——**按需要自己决定粒度**。
/// 生产路径传进来的是一次"按消息序列化"的闭包（`anthropic::AnthropicView` /
/// `openai::OpenAiView`），所以同一时刻堆上只有一条消息的树。
pub fn stream_body<F>(
    len: usize,
    write: F,
) -> impl futures::stream::Stream<Item = Result<Bytes, io::Error>> + Send + 'static
where
    F: FnOnce(&mut dyn Write) -> Result<(), serde_json::Error> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(QUEUE);
    tokio::task::spawn_blocking(move || {
        let mut writer = ChunkWriter {
            tx,
            buf: Vec::with_capacity(CHUNK),
            written: 0,
        };
        if let Err(error) = write(&mut writer) {
            let _ = writer.tx.blocking_send(Err(io::Error::other(error)));
            return;
        }
        let written = writer.written;
        if written != len {
            let _ = writer.tx.blocking_send(Err(io::Error::other(format!(
                "request body changed size between counting and writing: {len} vs {written}"
            ))));
            return;
        }
        let _ = writer.flush_chunk();
    });
    futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

/// 计数写者：一个字节都不留。
#[derive(Default)]
struct Counter {
    bytes: usize,
    chars: usize,
    ascii: usize,
}

impl Write for Counter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes += buf.len();
        // UTF-8 里只有**续接字节**高两位是 10；数其余的就是字符数。
        // JSON 由 serializer 产出、必为合法 UTF-8，所以这与 `chars().count()`
        // 完全一致（而 `from_utf8_lossy` 在非法输入上会把它算成 1 个替换字符，
        // 那是另一套语义，用不到这里）。ASCII 字符另外记一笔：token 估计要用。
        for byte in buf {
            if *byte & 0xC0 != 0x80 {
                self.chars += 1;
                if *byte < 0x80 {
                    self.ascii += 1;
                }
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 攒够一块就发一块的写者。
struct ChunkWriter {
    tx: tokio::sync::mpsc::Sender<Result<Bytes, io::Error>>,
    buf: Vec<u8>,
    written: usize,
}

impl ChunkWriter {
    fn flush_chunk(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK));
        self.tx
            .blocking_send(Ok(Bytes::from(chunk)))
            .map_err(|_| io::Error::other("body dropped"))
    }
}

impl Write for ChunkWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.written += buf.len();
        let mut rest = buf;
        while !rest.is_empty() {
            let room = CHUNK - self.buf.len();
            let take = room.min(rest.len());
            self.buf.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.buf.len() == CHUNK {
                self.flush_chunk()?;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use serde::Serializer;
    use std::sync::Arc;

    /// 像真实会话那样的一段内容：中文、转义、工具参数、长文本。
    #[derive(Serialize)]
    struct Sample {
        model: String,
        messages: Vec<Turn>,
        tools: Vec<String>,
    }

    #[derive(Serialize)]
    struct Turn {
        role: &'static str,
        content: String,
    }

    fn sample() -> Sample {
        Sample {
            model: "deepseek-flash".into(),
            messages: vec![
                Turn {
                    role: "user",
                    content: "帮我看看 \"引号\" 和 \\反斜杠\\ 还有换行\n\t制表".into(),
                },
                Turn {
                    role: "assistant",
                    content: "好。".repeat(20_000),
                },
                Turn {
                    role: "tool",
                    content: r#"{"path":"/tmp/中文 目录/x.rs","line":42}"#.into(),
                },
            ],
            tools: vec!["Read".into(), "Write".into()],
        }
    }

    async fn collect<S>(mut stream: S) -> Vec<u8>
    where
        S: futures::stream::Stream<Item = Result<Bytes, io::Error>> + Unpin,
    {
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            out.extend_from_slice(&item.expect("stream must not fail"));
        }
        out
    }

    #[tokio::test]
    async fn the_counting_pass_agrees_with_the_serializer() {
        let wire = sample();
        let one_shot = serde_json::to_vec(&wire).unwrap();
        let len = count_body(&wire).unwrap();
        let text = String::from_utf8_lossy(&one_shot);
        assert_eq!(len.bytes, one_shot.len());
        assert_eq!(len.chars, text.chars().count());
        assert_eq!(len.ascii, text.chars().filter(char::is_ascii).count());
        assert_eq!(len.wide(), text.chars().filter(|c| !c.is_ascii()).count());
        assert_eq!(
            modu_core::estimate_tokens_from_counts(len.ascii as u32, len.wide() as u32),
            modu_core::estimate_tokens(&text),
            "prewarm 只能靠计数估大小，估出来的必须和读全文一样"
        );
    }

    #[tokio::test]
    async fn the_streamed_body_is_byte_identical_to_the_one_shot_encoding() {
        // 前缀缓存全靠这一条：流式发出去的字节必须和 to_vec 一字不差。
        let wire = Arc::new(sample());
        let expected = serde_json::to_vec(&*wire).unwrap();
        let len = count_body(&*wire).unwrap().bytes;
        let got = collect(Box::pin(stream_body(len, {
            let wire = Arc::clone(&wire);
            move |w| serde_json::to_writer(w, &*wire)
        })))
        .await;
        assert_eq!(got, expected, "流式编码与一次性编码必须逐字节相同");
    }

    #[tokio::test]
    async fn a_body_larger_than_one_chunk_arrives_intact() {
        // 跨块边界不许丢字节、不许重复。上面那份样本远大于 16 KiB。
        let wire = Arc::new(sample());
        let len = count_body(&*wire).unwrap().bytes;
        assert!(len > CHUNK * 3, "样本要跨过多个块才有意义：{len}");
        let mut chunks = 0;
        let mut got = Vec::new();
        let mut stream = Box::pin(stream_body(len, {
            let wire = Arc::clone(&wire);
            move |w| serde_json::to_writer(w, &*wire)
        }));
        while let Some(item) = stream.next().await {
            let item = item.unwrap();
            assert!(!item.is_empty(), "不许发空块");
            chunks += 1;
            got.extend_from_slice(&item);
        }
        assert!(chunks > 3, "应当是分块发出去的，实际 {chunks} 块");
        assert_eq!(got, serde_json::to_vec(&*wire).unwrap());
    }

    #[tokio::test]
    async fn a_length_that_disagrees_with_the_written_bytes_is_reported() {
        // serializer 两次跑出不同结果 = 前缀缓存静默失效。必须当场炸，
        // 而不是让它变成一个"缓存命中率莫名下降"的谜。
        struct Always(Sample);
        impl Serialize for Always {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                self.0.serialize(s)
            }
        }
        let wire = Arc::new(Always(sample()));
        let real = count_body(&wire.0).unwrap().bytes;
        let mut stream = Box::pin(stream_body(real + 1, {
            let wire = Arc::clone(&wire);
            move |w| serde_json::to_writer(w, &*wire)
        }));
        let mut failure = None;
        while let Some(item) = stream.next().await {
            if let Err(error) = item {
                failure = Some(error.to_string());
                break;
            }
        }
        let failure = failure.expect("长度对不上必须报错");
        assert!(failure.contains("changed size"), "{failure}");
    }

    #[tokio::test]
    async fn a_serialisation_error_surfaces_as_a_stream_error() {
        struct Boom;
        impl Serialize for Boom {
            fn serialize<S: Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("boom"))
            }
        }
        // 出错时计数那一步就会拒绝，正常路径上不该走到这里——但真走到了
        // （例如某个字段的 Serialize 依赖运行期状态），必须是个错误而不是半截 JSON。
        assert!(count_body(&Boom).is_err());
        let mut stream = Box::pin(stream_body(0, |w| serde_json::to_writer(w, &Boom)));
        let mut failed = false;
        while let Some(item) = stream.next().await {
            if item.is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed, "序列化失败必须体现在流上");
    }
}
