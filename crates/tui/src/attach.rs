//! Attachments: paths dragged, dropped or pasted into the composer.
//!
//! # What the user sees, and what is actually sent
//!
//! A dropped file arrives as an absolute path — 60+ characters of `/Users/…`
//! that push the actual question off the input box and bury it in the transcript.
//! The display: a bracketed token in the text (`[Image #1]`
//! for pictures, `[main.rs]` for files), and one muted `└ [Image #1]` line
//! under the message, instead of a path or a drawn box.
//!
//! So there are two texts and they must not be confused:
//!
//! * the **shorthand** — what the buffer holds and what every surface renders
//!   (`[main.rs]`, or `[Image #1]`), and
//! * the **path** — what the agent must receive, because a model that gets
//!   `[main.rs]` has no idea which file that is.
//!
//! [`shorthand`] turns one into the other; [`expand`] turns it back at submit
//! time, using the attachment table the pane kept. The buffer never holds a
//! hidden pointer: the shorthand *is* the text, and expansion is a lookup that
//! degrades to "send the shorthand as-is" if the user edited it apart.

use std::path::Path;

const IMAGE_EXT: [&str; 10] = [
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "tiff", "tif", "heic", "svg",
];

/// One path that arrived from outside the keyboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// The real path, sent to the agent and never shown.
    pub path: String,
    /// What the token shows: file name, `dir/`, or `imageN`.
    pub label: String,
    /// A picture: labelled `imageN` rather than by name, and never a directory.
    pub image: bool,
}

impl Attachment {
    /// The one-row token used in the input box and inside a message's text.
    ///
    /// Token shape: `[Image #1]` for a pasted picture, `[main.rs]` for
    /// a file. The number is the picture's identity (see [`ImageLabels`]), not
    /// its position in this message.
    pub fn chip(&self) -> String {
        if self.image {
            let n = self.label.strip_prefix("image").unwrap_or(&self.label);
            format!("[Image #{n}]")
        } else {
            format!("[{}]", self.label)
        }
    }
}

/// 图片编号：**同一张图共用同一个号**。
///
/// 用户要的是「粘两次同一张图 = 两个 image1，再粘一张新的才是 image2」。所以
/// 编号按图片身份发，不按出现次数发：同一个编号可以出现在多条消息里、也可以
/// 在同一条消息里出现两次。
///
/// 身份是**内容**（前 256 KiB + 长度）而不是路径：终端每次粘贴常常落一个新
/// 临时文件，"同一张图"因此会有两个不同路径。读不到文件（路径不存在、权限）
/// 时退回按路径判身份，宁可少合并也不要多合并。
#[derive(Debug, Clone, Default)]
pub struct ImageLabels {
    seen: Vec<(String, usize)>,
    next: usize,
}

impl ImageLabels {
    /// 这张图的编号：见过的复用，没见过的发下一个号。
    pub fn label(&mut self, path: &str) -> String {
        let key = identity(path);
        if let Some((_, n)) = self.seen.iter().find(|(k, _)| *k == key) {
            return format!("image{n}");
        }
        self.next += 1;
        self.seen.push((key, self.next));
        format!("image{}", self.next)
    }

    /// 把已经发出去的编号记回来（从队列里召回一条消息时用）。
    ///
    /// 不记回来的话，召回之后同一张图会被当成新的，编出第二个号。
    pub fn remember(&mut self, path: &str, label: &str) {
        let Some(n) = label
            .strip_prefix("image")
            .and_then(|d| d.parse::<usize>().ok())
        else {
            return;
        };
        let key = identity(path);
        if !self.seen.iter().any(|(k, _)| *k == key) {
            self.seen.push((key, n));
        }
        self.next = self.next.max(n);
    }
}

/// 图片身份：内容优先，读不到就退回路径。
fn identity(path: &str) -> String {
    use std::io::Read as _;
    let Ok(mut file) = std::fs::File::open(path) else {
        return format!("path:{path}");
    };
    let mut buf = vec![0u8; 256 * 1024];
    let n = file.read(&mut buf).unwrap_or(0);
    buf.truncate(n);
    // FNV-1a：只为"是不是同一张图"，不是密码学用途，标准库就够。
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in &buf {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{n}:{h:016x}")
}

/// Replace path-like tokens with chips.
///
/// Returns the shorthand text and the attachments in the order they appear.
pub fn shorthand(text: &str, images: &mut ImageLabels) -> (String, Vec<Attachment>) {
    let mut out = String::with_capacity(text.len());
    let mut items = Vec::new();
    for piece in split_keeping_whitespace(text) {
        let Some(path) = as_path(piece) else {
            out.push_str(piece);
            continue;
        };
        let image = is_image(&path);
        let label = if image {
            images.label(&path)
        } else {
            name_of(&path)
        };
        let item = Attachment { path, label, image };
        out.push_str(&item.chip());
        items.push(item);
    }
    (out, items)
}

/// Put the paths back for the message that goes to the agent.
///
/// Occurs in order: the n-th `[main.rs]` in the text is the n-th attachment
/// labelled `main.rs`. Anything the user deleted or edited stays deleted — the
/// shorthand text is sent for it, which is a visible-but-harmless failure rather
/// than a silently wrong path.
pub fn expand(text: &str, items: &[Attachment]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut used = vec![false; items.len()];
    let mut rest = text;
    while !rest.is_empty() {
        // The leftmost chip wins; ties go to the earliest attachment, which is
        // what makes two files of the same name expand in the order they were
        // dropped.
        let mut best: Option<(usize, usize)> = None;
        for (i, item) in items.iter().enumerate() {
            if used[i] {
                continue;
            }
            if let Some(pos) = rest.find(&item.chip())
                && best.is_none_or(|(at, _)| pos < at)
            {
                best = Some((pos, i));
            }
        }
        let Some((pos, i)) = best else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        // 含空格的路径**带引号还回去**：那是终端当初给它的形状，也是模型往命令里
        // 拼的时候唯一不会歧义的形状（`/tmp/我的 文档/a.rs` 会被当成两个参数）。
        if items[i].path.contains(char::is_whitespace) {
            out.push('\'');
            out.push_str(&items[i].path);
            out.push('\'');
        } else {
            out.push_str(&items[i].path);
        }
        used[i] = true;
        rest = &rest[pos + items[i].chip().len()..];
    }
    out
}

/// The path if this token is one, `None` otherwise.
///
/// Deliberately **syntactic**: this runs on every paste, and a filesystem probe
/// per token would make a big paste an I/O burst. The shapes accepted are the
/// ones a drag or a copy produces — absolute, `~`, explicitly relative, or
/// shell-escaped paths — and a URL is never one of them.
fn as_path(token: &str) -> Option<String> {
    let trimmed = token.trim();
    // 终端把**含空格的路径**拖进来时会自己加引号，所以"被引号包着"是路径的强信号。
    let (raw, quoted, single_quoted) = match trimmed
        .strip_prefix('\'')
        .and_then(|t| t.strip_suffix('\''))
    {
        Some(inner) => (inner, true, true),
        None => match trimmed.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
            Some(inner) => (inner, true, false),
            None => (trimmed, false, false),
        },
    };
    let raw = raw
        // Trailing sentence punctuation is part of the sentence, not the path.
        .trim_end_matches([',', ';', '。', '，', ')', ']', '}']);
    // macOS terminal/Finder integrations often paste shell-escaped paths
    // (`88-\ Auto\ Company/README.md`) rather than quoting the whole path.
    // Decode only the candidate kept in the attachment table; ordinary prompt
    // text is left alone when it is not path-shaped.
    let shell_escaped = !single_quoted && raw.contains('\\');
    let unquoted = if shell_escaped {
        unescape_shell_path(raw)
    } else {
        raw.to_string()
    };
    // 空白：没加引号的 token 里出现空白，那是句子不是路径。**加了引号的例外**——
    // 那里的空格是终端替我们保下来的，正是要支持的那类路径（`…/projects 24-TV…`）。
    if unquoted.len() < 3
        || unquoted.contains("://")
        || (!quoted && !shell_escaped && unquoted.contains(char::is_whitespace))
    {
        return None;
    }
    let explicit = unquoted
        .strip_prefix("~/")
        .or_else(|| unquoted.strip_prefix('/'))
        .or_else(|| unquoted.strip_prefix("./"));
    if let Some(rest) = explicit {
        // A second separator is what separates a path from a slash command.
        if !rest.contains('/') && !rest.contains('.') {
            return None;
        }
    } else if !(quoted || shell_escaped)
        || !unquoted.contains('/')
        || Path::new(&unquoted).extension().is_none()
    {
        // Relative paths are accepted only when quotes or shell escapes give
        // us a strong file signal. This keeps ordinary prose such as `1/2`
        // untouched.
        return None;
    }
    Some(unquoted)
}

/// Decode the backslash escapes emitted by terminal file-copy integrations.
/// This is deliberately a tiny shell-path decoder, not a shell parser.
fn unescape_shell_path(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut escaped = false;
    for c in text.chars() {
        if escaped {
            out.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else {
            out.push(c);
        }
    }
    if escaped {
        out.push('\\');
    }
    out
}

fn is_image(path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    IMAGE_EXT.contains(&ext.as_str())
}

/// Last component, with a trailing `/` when it names a directory.
fn name_of(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    let name = Path::new(trimmed)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| trimmed.to_string());
    let dir = path.ends_with('/') || Path::new(trimmed).is_dir();
    if dir { format!("{name}/") } else { name }
}

/// Split on whitespace, keeping the whitespace itself as pieces.
///
/// Whitespace has to survive: it is what separates one attachment from the next
/// in the shorthand, and dropping it would glue the message's words together.
fn split_keeping_whitespace(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        // 引号开头：**整段**是一个 token，里面的空白不算分隔符。
        // 终端拖入含空格的路径时给的就是这种形状；在这里切开，后面就再也拼不回
        // 一条路径了（用户看到的是半条路径加半条路径）。
        if rest.starts_with(['\'', '"']) {
            let quote = rest.as_bytes()[0] as char;
            let len = rest[1..].find(quote).map_or_else(
                || {
                    // 引号没闭合：退化成按空白切，至少不会把剩下的全吞掉
                    rest.char_indices()
                        .find(|(_, c)| c.is_whitespace())
                        .map(|(i, _)| i)
                        .unwrap_or(rest.len())
                },
                |i| i + 2,
            );
            let (head, tail) = rest.split_at(len);
            rest = tail;
            return Some(head);
        }
        // An escaped blank belongs to the path. The previous implementation
        // split at it and created the visible `[88-\\]` / `Auto\\ Company…`
        // corruption reported from the TUI.
        let mut escaped = false;
        let cut = rest
            .char_indices()
            .find(|(_, c)| {
                if escaped {
                    escaped = false;
                    false
                } else if *c == '\\' {
                    escaped = true;
                    false
                } else {
                    c.is_whitespace()
                }
            })
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        if cut > 0 {
            let (head, tail) = rest.split_at(cut);
            rest = tail;
            return Some(head);
        }
        let end = rest
            .char_indices()
            .find(|(_, c)| !c.is_whitespace())
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        let (head, tail) = rest.split_at(end);
        rest = tail;
        Some(head)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str, label: &str, image: bool) -> Attachment {
        Attachment {
            path: path.into(),
            label: label.into(),
            image,
        }
    }

    #[test]
    fn a_dropped_path_becomes_a_short_chip() {
        let (text, items) = shorthand(
            "/Users/dev/projects/modu/src/main.rs 继续修改",
            &mut ImageLabels::default(),
        );
        assert_eq!(text, "[main.rs] 继续修改");
        assert_eq!(
            items,
            vec![item(
                "/Users/dev/projects/modu/src/main.rs",
                "main.rs",
                false
            )]
        );
    }

    #[test]
    fn a_dropped_path_with_spaces_becomes_a_chip_too() {
        // 终端拖一个**含空格**的路径进来时会自己加引号，整条是一个 token：
        //     '/Users/…/projects 24-wave-strategy/WaveTrend_LazyBear_1.01.mq5'
        // 以前的实现两处都挡：分词器按空格把它切成两半，`as_path` 又把"含空白"
        // 当成"这不是路径"。于是拖进来的东西原样贴在输入框里——路径长得能占满一整行。
        let dropped = "'/Users/dev/projects 24-wave-strategy/WaveTrend_LazyBear_1.01.mq5' 改一下";
        let (text, items) = shorthand(dropped, &mut ImageLabels::default());
        assert_eq!(text, "[WaveTrend_LazyBear_1.01.mq5] 改一下");
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].path, "/Users/dev/projects 24-wave-strategy/WaveTrend_LazyBear_1.01.mq5",
            "发出去的必须是真路径"
        );
    }

    #[test]
    fn a_shell_escaped_path_with_spaces_stays_one_attachment() {
        // Finder/terminal integrations may paste the shell-escaped form rather
        // than adding quotes. The old splitter stopped at the first escaped
        // space, turning the directory into a bogus `88-\\` attachment and
        // leaving `Auto\\ Company/README.md` visible beside it.
        let dropped = r"/tmp/88-\ Auto\ Company/README.md 读一下";
        let (text, items) = shorthand(dropped, &mut ImageLabels::default());
        assert_eq!(text, "[README.md] 读一下");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].path, "/tmp/88- Auto Company/README.md");
        assert_eq!(
            expand(&text, &items),
            "'/tmp/88- Auto Company/README.md' 读一下"
        );
    }

    #[test]
    fn a_relative_shell_escaped_path_is_also_an_attachment() {
        let dropped = r"Auto\ Company/README.md";
        let (text, items) = shorthand(dropped, &mut ImageLabels::default());
        assert_eq!(text, "[README.md]");
        assert_eq!(items[0].path, "Auto Company/README.md");
    }

    #[test]
    fn a_quoted_path_with_a_space_expands_back_with_the_space() {
        // 还原成**带引号**的样子：那是终端给它的形状，也是模型往命令里拼时唯一
        // 不歧义的形状（不带引号会被当成两个参数）。
        let dropped = "看看 '/tmp/我的 文档/a.rs'";
        let (text, items) = shorthand(dropped, &mut ImageLabels::default());
        assert_eq!(text, "看看 [a.rs]");
        assert_eq!(expand(&text, &items), "看看 '/tmp/我的 文档/a.rs'");
    }

    #[test]
    fn a_sentence_in_quotes_is_not_a_path() {
        // 加了引号不等于路径：只有**看起来像路径**的才换 chip。
        let (text, items) = shorthand("他说 '这样 不行' 就走了", &mut ImageLabels::default());
        assert_eq!(text, "他说 '这样 不行' 就走了");
        assert!(items.is_empty());
    }

    #[test]
    fn pictures_are_numbered_instead_of_named() {
        // 用户要的是 image1、image2 —— 图片文件名（orca-paste-1789828721071-….png）
        // 又长又无意义，写名字等于没换。
        let pasted = "'/tmp/orca-paste-1789828721071.png' /tmp/照片.png";
        let (text, items) = shorthand(pasted, &mut ImageLabels::default());
        assert_eq!(text, "[Image #1] [Image #2]");
        assert_eq!(items[0].label, "image1");
        assert_eq!(items[1].label, "image2");
        assert!(items.iter().all(|i| i.image));
    }

    #[test]
    fn the_same_picture_twice_keeps_one_number_and_a_new_one_takes_the_next() {
        // 用户要的：粘贴两次同一张图 → 两个 image1；再粘一张不同的 → image2。
        let tmp = std::env::temp_dir();
        let a = tmp.join(format!("modu-attach-a-{}.png", std::process::id()));
        let a2 = tmp.join(format!("modu-attach-a-copy-{}.png", std::process::id()));
        let b = tmp.join(format!("modu-attach-b-{}.png", std::process::id()));
        std::fs::write(&a, b"PNG-A").unwrap();
        // 同一张图换个路径：终端每次粘贴常常落一个新临时文件
        std::fs::write(&a2, b"PNG-A").unwrap();
        std::fs::write(&b, b"PNG-B").unwrap();

        let mut labels = ImageLabels::default();
        let (first, items) = shorthand(&a.display().to_string(), &mut labels);
        assert_eq!(first, "[Image #1]");
        let (second, items2) = shorthand(&a2.display().to_string(), &mut labels);
        assert_eq!(second, "[Image #1]", "同一张图必须还是 Image #1");
        let (third, items3) = shorthand(&b.display().to_string(), &mut labels);
        assert_eq!(third, "[Image #2]", "换了一张图才升级编号");
        assert_eq!(items[0].label, items2[0].label);
        assert_ne!(items3[0].label, items[0].label);

        for path in [&a, &a2, &b] {
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn a_recalled_number_is_not_handed_out_twice() {
        // 从队列里召回：编号要记回来，否则同一张图会再拿一个新号。
        let tmp = std::env::temp_dir().join(format!("modu-attach-r-{}.png", std::process::id()));
        std::fs::write(&tmp, b"PNG-R").unwrap();
        let path = tmp.display().to_string();
        let mut labels = ImageLabels::default();
        assert_eq!(labels.label(&path), "image1");
        let mut recalled = ImageLabels::default();
        recalled.remember(&path, "image1");
        assert_eq!(recalled.label(&path), "image1");
        assert_eq!(recalled.label("/nope/definitely-missing-2.png"), "image2");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn slash_commands_urls_and_ordinary_words_are_left_alone() {
        for text in [
            "/model deepseek-v4",
            "https://example.com/a/b",
            "看 main.rs 这个文件",
            "1/2 的比例",
        ] {
            let (out, items) = shorthand(text, &mut ImageLabels::default());
            assert!(items.is_empty(), "{text} must not become an attachment");
            assert_eq!(out, text);
        }
    }

    #[test]
    fn the_message_sent_to_the_agent_carries_the_real_path() {
        let (text, items) = shorthand("/Users/dev/图.png 分析一下", &mut ImageLabels::default());
        assert_eq!(text, "[Image #1] 分析一下");
        assert_eq!(expand(&text, &items), "/Users/dev/图.png 分析一下");
    }

    #[test]
    fn two_attachments_expand_in_order() {
        let (text, items) = shorthand("/a/main.rs /b/main.rs", &mut ImageLabels::default());
        assert_eq!(text, "[main.rs] [main.rs]");
        assert_eq!(expand(&text, &items), "/a/main.rs /b/main.rs");
    }

    #[test]
    fn an_edited_chip_expands_to_what_is_there_rather_than_to_a_guess() {
        // 用户把框删了/改了：宁可把留在那儿的文字原样发出去，也不要猜他想指哪个文件。
        let (_, items) = shorthand("/a/main.rs", &mut ImageLabels::default());
        assert_eq!(expand("帮我看看这个", &items), "帮我看看这个");
    }

    #[test]
    fn a_directory_says_so_with_a_trailing_slash() {
        // Use a real directory with more than one path component: the
        // shorthand lexer deliberately ignores single-component root paths
        // such as `/tmp`.
        let tmp = std::env::temp_dir().join(format!("modu-attach-dir-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let (text, items) = shorthand(
            &format!("{} 看看", tmp.display()),
            &mut ImageLabels::default(),
        );
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(items[0].label.ends_with('/'), "{}", items[0].label);
        assert!(text.starts_with('[') && text.contains("] 看看"), "{text}");
    }
}
