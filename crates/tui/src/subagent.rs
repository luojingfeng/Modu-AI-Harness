//! Subagent lifecycle blocks, tasks pane, and framed child transcript.
//!
//! Mirrors Grok Build: a compact parent-scrollback block, Ctrl+G tasks pane,
//! Enter opens a fullscreen framed view of the child's transcript.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Cap on one child's transcript held in the parent.
///
/// The tabs are bounded (`MAX_BUFFERED_TABS` × the pane cap) and the parent
/// transcript is bounded, but this was not: a fan-out whose children run for a
/// long time could grow the frontend without limit, which is the one property
/// the TUI design promises never to do.
pub const MAX_TRANSCRIPT_BYTES: usize = 256 * 1024;

/// Cap on children tracked at once. Finished ones are dropped oldest-first;
/// running ones never are, because the user may still want to watch them.
pub const MAX_SUBAGENTS: usize = 64;

/// Recorded child session, shown in the parent TUI.
#[derive(Debug)]
pub struct SubagentView {
    pub id: u64,
    pub session: u64,
    /// 这个子代理领到的任务主题，一行。空串表示父进程还没把主题报上来
    /// （旧格式的 `started` 行，或别的前端），此时只显示 `agent#N`。
    pub topic: String,
    /// 嵌套层级：主会话直接派的算 1，它再派的是 2……（主会话本身是 0）
    ///
    /// 来自标记行里的 `d<层>`，只用来画缩进——它说明"第几层"，说明不了"是谁的孩子"。
    pub depth: u32,
    /// 派它的那个子代理的**全局 id**；`None` 是主会话直接派的。
    ///
    /// 这是"谁是谁的孩子"的唯一来源，整棵树（显示顺序、层级编号）都从它长出来：
    /// 同一层的两个代理同时在跑、各自又派了孩子时，光看层级那些孙子归谁根本分不出。
    pub parent: Option<u64>,
    pub status: SubagentStatus,
    pub started: Instant,
    pub finished: Option<Instant>,
    pub tokens: u64,
    pub activity: String,
    pub transcript: String,
    /// `general-purpose`, `Explore`, a definition name… Empty from old servers.
    pub agent_type: String,
    pub model: String,
    pub background: bool,
    pub tool_calls: u32,
    /// The child's transcript as rows, with tool cards and diffs, fed by
    /// structured events. Empty against servers that only send text.
    pub pane: crate::pane::Pane,
}

/// Rows a child's framed view keeps.
pub const CHILD_PANE_ROWS: usize = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentStatus {
    Running,
    Done,
    Failed,
}

impl SubagentStatus {
    pub fn bullet(self) -> &'static str {
        match self {
            SubagentStatus::Running => "●",
            SubagentStatus::Done => "✓",
            SubagentStatus::Failed => "×",
        }
    }
}

impl SubagentView {
    pub fn elapsed(&self) -> Duration {
        self.finished
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(self.started)
    }

    pub fn elapsed_label(&self) -> String {
        let s = self.elapsed().as_secs();
        if s < 60 {
            format!("{s}s")
        } else if s < 3600 {
            format!("{}m", s / 60)
        } else {
            format!("{}h", s / 3600)
        }
    }

    /// Append child output, keeping the transcript under its cap.
    ///
    /// Drops **whole lines** from the front. Cutting mid-line would leave a
    /// partial first line, and the cap is a memory guard, not a byte-exact
    /// budget — a few hundred bytes of overshoot buys a readable transcript.
    pub fn push_transcript(&mut self, chunk: &str) {
        self.transcript.push_str(chunk);
        let excess = self.transcript.len().saturating_sub(MAX_TRANSCRIPT_BYTES);
        if excess == 0 {
            return;
        }
        // `String::drain` needs a char boundary; `excess` is a byte count.
        let mut cut = excess;
        while cut < self.transcript.len() && !self.transcript.is_char_boundary(cut) {
            cut += 1;
        }
        let cut = match self.transcript[cut..].find('\n') {
            Some(i) => cut + i + 1,
            None => self.transcript.len(),
        };
        self.transcript.drain(..cut);
    }
}

/// 树里的一个节点：一条子代理记录，加上它在树上的位置。
///
/// 编号是**算出来的**，不是记录里的字段。它取决于同层兄弟的先后，而兄弟是随时会来的：
/// 存成字段就得在每一条 `started` 上把整棵树重编一遍，屏幕上必然有一段时间新旧编号
/// 并存。渲染时算一次，树是什么样，编号就是什么样。
pub struct Row<'a> {
    pub agent: &'a SubagentView,
    /// 层级编号：`1`、`1-1`、`1-2-1`。根按它们出现的先后编号。
    pub label: String,
}

impl Row<'_> {
    /// 这一行要缩进的前缀：第 1 层不缩进，每深一层两格。
    ///
    /// 缩进表达**归属**，和编号说的是同一件事的两遍：`1-1-1` 比 `1-1` 多缩两格，
    /// 竖着扫一眼就能看出这一支有几层。名字本身不带缩进（全屏框的标题要用原名）。
    pub fn indent(&self) -> &'static str {
        let level = self
            .agent
            .depth
            .saturating_sub(1)
            .min(Self::INDENTS.len() as u32 - 1);
        Self::INDENTS[level as usize]
    }

    /// 缩进表：`depth-1` 直接查表，避免每帧拼字符串（条带每 120ms 重画一次）。
    const INDENTS: [&'static str; 4] = ["", "  ", "    ", "      "];

    /// 展示名：`agent #1-2-1`。
    ///
    /// 编号是**路径**而不是全局序号：`#7` 那种编号排下去看不出主语是谁的谁，
    /// 而 `1-2-1` 本身就把"谁派的"写在了名字里。`agent` 与编号之间留一个空格，
    /// 是用户要的读法：这是两个词，不是一个符号串。
    pub fn name(&self) -> String {
        format!("agent #{}", self.label)
    }

    /// 一行抬头：`agent #1-2-1  修复缓存前缀`。
    ///
    /// tasks 面板与子代理全屏框共用，派生只写一处，两处才不会各说各话。
    pub fn headline(&self) -> String {
        let mut name = self.name();
        // The default type goes unnamed.
        let kind = self.agent.agent_type.as_str();
        if !kind.is_empty() && kind != "general-purpose" {
            name.push_str(&format!(" · {kind}"));
        }
        if self.agent.topic.is_empty() {
            name
        } else {
            format!("{name}  {}", self.agent.topic)
        }
    }
}

/// 把一个会话的子代理排成**显示树**：父在前，它的孩子紧跟其后（深度优先前序），
/// 每个节点带上层级编号。
///
/// 条带、Ctrl+G 面板、以及"回车打开的是哪一个"三处共用这一个顺序。三处各排各的，
/// 用户按方向键选中的那一行和打开的那个代理迟早对不上。
///
/// 编号是**位置**编号，不是全局 id：根按出现顺序排 1、2、3，所以"1 号的孩子"永远
/// 落在 `1` 和 `2` 中间——用户就是这么读的（`#7` 那种全局编号排下来，两个相邻的
/// 编号之间可能隔着好几个别人的孩子）。代价是某个根被 `MAX_SUBAGENTS` 裁掉之后，
/// 排在它后面的根会往前挪一位：位置编号本来就是这个意思。
pub fn tree<'a>(agents: impl IntoIterator<Item = &'a SubagentView>) -> Vec<Row<'a>> {
    let agents: Vec<&SubagentView> = agents.into_iter().collect();
    let known: HashSet<u64> = agents.iter().map(|a| a.id).collect();
    // 孩子表在遍历前一次建好：条带每 120ms 重画一次，逐行回头扫全表是 O(n²)。
    // 同一父下的顺序就是**到达顺序**——兄弟的编号是它们出现的先后。
    let mut kids: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut roots: Vec<usize> = Vec::new();
    for (i, a) in agents.iter().enumerate() {
        // `p` 只认**比自己小**的 id：父一定先于孩子出生，id 是同一个计数器发的。
        // 有了这条，父子关系不可能成环——从根出发的遍历就一定能走到每一个节点，
        // 不必再养一份"没走到的是谁"的兜底。
        match a.parent.filter(|p| *p < a.id && known.contains(p)) {
            Some(p) => kids.entry(p).or_default().push(i),
            // 父不在这一屏里（早先被 MAX_SUBAGENTS 裁掉了，或标记行是老格式）就当根：
            // 编号会另起一个，但**不丢行**——面板少一行比编号不连续难查得多。
            None => roots.push(i),
        }
    }
    let mut rows = Vec::with_capacity(agents.len());
    // 显式栈：树的形状由**外部输入**（标记行）决定，递归写法遇到意外的环就是栈溢出，
    // 而 `panic = "abort"` 下那是整个 TUI 一起走。
    let mut stack: Vec<(usize, String)> = Vec::new();
    for (k, &i) in roots.iter().enumerate().rev() {
        stack.push((i, (k + 1).to_string()));
    }
    while let Some((i, label)) = stack.pop() {
        rows.push(Row {
            agent: agents[i],
            label: label.clone(),
        });
        if let Some(children) = kids.get(&agents[i].id) {
            // 倒着进栈：出栈才是从左到右的 1、2、3
            for (j, &c) in children.iter().enumerate().rev() {
                stack.push((c, format!("{label}-{}", j + 1)));
            }
        }
    }
    rows
}

/// Child stream is multiplexed on the parent text callback as
/// `\u{1e}SA{id}\u{1f}{chunk}` so the TUI can fill the framed view live
/// without a protocol bump.
pub const SA_RS: char = '\u{1e}';
pub const SA_US: char = '\u{1f}';

/// Split a parent delta into (text for the parent scrollback, child chunks).
pub fn split_wire(text: &str) -> (String, Vec<(u64, String)>) {
    if !text.contains(SA_RS) {
        return (text.to_string(), Vec::new());
    }
    let mut display = String::new();
    let mut kids = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(SA_RS) {
        display.push_str(&rest[..i]);
        rest = &rest[i + SA_RS.len_utf8()..];
        if let Some(rest2) = rest.strip_prefix("SA")
            && let Some(us) = rest2.find(SA_US)
        {
            if let Ok(id) = rest2[..us].parse::<u64>() {
                let after = &rest2[us + SA_US.len_utf8()..];
                let end = after.find(SA_RS).unwrap_or(after.len());
                kids.push((id, after[..end].to_string()));
                rest = &after[end..];
                continue;
            }
        }
        display.push(SA_RS);
    }
    display.push_str(rest);
    (display, kids)
}

/// Parse `[subagent #N started | topic]` / finished lines from parent-visible text.
pub fn parse_lifecycle(text: &str) -> Vec<Lifecycle> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("[subagent #") {
            let id_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            if id_len > 0 {
                let id_s = &rest[..id_len];
                let tail = &rest[id_len..];
                if let Ok(id) = id_s.parse::<u64>() {
                    if tail.contains("started") {
                        let (depth, parent) = started_markers(tail);
                        out.push(Lifecycle::Started {
                            id,
                            topic: started_topic(tail),
                            depth,
                            parent,
                        });
                    } else if tail.contains("usage") {
                        let tokens = tail
                            .split(|c: char| !c.is_ascii_digit())
                            .filter_map(|s| s.parse().ok())
                            .next_back()
                            .unwrap_or(0);
                        out.push(Lifecycle::Usage { id, tokens });
                    } else if tail.contains("finished") || tail.contains("failed") {
                        let tokens = tail
                            .split(|c: char| !c.is_ascii_digit())
                            .filter_map(|s| s.parse().ok())
                            .next_back()
                            .unwrap_or(0);
                        out.push(Lifecycle::Finished {
                            id,
                            tokens,
                            ok: !tail.contains("failed"),
                        });
                    }
                }
            }
        }
        if let Some(rest) = line.strip_prefix("<subagent #")
            && let Some(bar) = rest.find(" report")
        {
            if let Ok(id) = rest[..bar].parse::<u64>() {
                out.push(Lifecycle::ReportHeader {
                    id,
                    meta: rest.to_string(),
                });
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
pub enum Lifecycle {
    Started {
        id: u64,
        topic: String,
        depth: u32,
        parent: Option<u64>,
    },
    Usage {
        id: u64,
        tokens: u64,
    },
    Finished {
        id: u64,
        tokens: u64,
        ok: bool,
    },
    ReportHeader {
        id: u64,
        meta: String,
    },
}

/// 从 `started` 行的尾巴里取层级与父：` started d2 p3 | 复核缓存]` → `(2, Some(3))`。
///
/// 只看 `|` **之前**那一段。主题是任务文本（模型写的、用户打的），里面出现 `d2`
/// 这样的词完全可能，把主题当标记读会把一个正常任务读成"第 2 层"。
///
/// 没有 `d` 就是第 1 层、没有 `p` 就是主会话直接派的——老格式（升级前就在跑的会话、
/// 别的前端）走到这里必须是一条能走通的路，而不是解析失败。**不能**顺手把裸数字
/// 当标记：同一行里还有 token 数，认错了会把 1234 读成层级或父号。
fn started_markers(tail: &str) -> (u32, Option<u64>) {
    let (mut depth, mut parent) = (1, None);
    for word in tail.split('|').next().unwrap_or("").split_whitespace() {
        let word = word.trim_end_matches(']');
        if let Some(d) = word
            .strip_prefix('d')
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|d| *d >= 1)
        {
            depth = d;
        } else if let Some(p) = word
            .strip_prefix('p')
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|p| *p >= 1)
        {
            parent = Some(p);
        }
    }
    (depth, parent)
}

/// 从 `started` 行的尾巴里取任务主题：` started | 修复缓存前缀]` → `修复缓存前缀`。
///
/// 老格式（没有 `|`，也不带主题）返回空串——前端升级总是晚于已在跑的会话，
/// 空主题必须是一条能走通的路，而不是解析失败。
fn started_topic(tail: &str) -> String {
    match tail.split_once('|') {
        Some((_, topic)) => topic.trim().trim_end_matches(']').trim().to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn child() -> SubagentView {
        SubagentView {
            id: 1,
            session: 1,
            topic: "c".into(),
            depth: 1,
            parent: None,
            status: SubagentStatus::Running,
            started: Instant::now(),
            finished: None,
            tokens: 0,
            activity: String::new(),
            transcript: String::new(),
            agent_type: String::new(),
            model: String::new(),
            background: false,
            tool_calls: 0,
            pane: crate::pane::Pane::with_cap(crate::subagent::CHILD_PANE_ROWS),
        }
    }

    #[test]
    fn a_child_transcript_stops_growing_at_the_cap() {
        // The parent's tabs and its own transcript are both bounded; this was
        // the one path that was not.
        let mut v = child();
        for _ in 0..40 {
            v.push_transcript(&"x".repeat(10 * 1024));
            v.push_transcript("\n");
        }
        assert!(
            v.transcript.len() <= MAX_TRANSCRIPT_BYTES,
            "grew to {}",
            v.transcript.len()
        );
    }

    #[test]
    fn trimming_a_child_transcript_does_not_split_a_multibyte_char() {
        // `drain` needs a char boundary while the excess is a byte count, so a
        // naive cut panics — and with `panic = "abort"` that takes the whole TUI
        // down, not just the transcript.
        let mut v = child();
        for _ in 0..200 {
            v.push_transcript(&"中".repeat(2 * 1024));
            v.push_transcript("\n");
        }
        assert!(v.transcript.len() <= MAX_TRANSCRIPT_BYTES + 4);
    }

    #[test]
    fn split_wire_keeps_plain_text() {
        let (d, k) = split_wire("hello");
        assert_eq!(d, "hello");
        assert!(k.is_empty());
    }

    #[test]
    fn split_wire_extracts_child_chunks() {
        let raw = format!("keep{SA_RS}SA3{SA_US}child-text{SA_RS}SA3{SA_US} more");
        let (d, k) = split_wire(&raw);
        assert_eq!(d, "keep");
        assert_eq!(k, vec![(3, "child-text".into()), (3, " more".into())]);
    }

    #[test]
    fn lifecycle_parses_start_and_finish() {
        let ev = parse_lifecycle(
            "[subagent #7 started]\n[subagent #7 finished | 1234 tokens this turn]\n",
        );
        assert!(matches!(ev[0], Lifecycle::Started { id: 7, .. }));
        match ev[1] {
            Lifecycle::Finished { id, tokens, ok } => {
                assert_eq!(id, 7);
                assert_eq!(tokens, 1234);
                assert!(ok);
            }
            _ => panic!("expected finish"),
        }
    }

    #[test]
    fn a_started_line_carries_the_task_topic() {
        // 父进程把任务主题挂在 started 行上，条带才有东西可显示。
        let ev = parse_lifecycle("[subagent #7 started | 修复 TUI 缓存前缀]\n");
        match &ev[0] {
            Lifecycle::Started { id, topic, .. } => {
                assert_eq!(*id, 7);
                assert_eq!(topic, "修复 TUI 缓存前缀");
            }
            other => panic!("expected start, got {other:?}"),
        }
    }

    #[test]
    fn a_started_line_without_a_topic_still_parses() {
        // 旧格式 / 主题为空：必须走通，条带只显示 `agent#N`。
        let ev = parse_lifecycle("[subagent #9 started]\n");
        match &ev[0] {
            Lifecycle::Started { id, topic, .. } => {
                assert_eq!(*id, 9);
                assert!(topic.is_empty(), "{topic:?}");
            }
            other => panic!("expected start, got {other:?}"),
        }
        // 主题里带 `|` 时不能被截断到第一个分隔符为止
        let ev = parse_lifecycle("[subagent #9 started | a | b]\n");
        match &ev[0] {
            Lifecycle::Started { topic, .. } => assert_eq!(topic, "a | b"),
            other => panic!("expected start, got {other:?}"),
        }
    }

    #[test]
    fn the_headline_pairs_the_agent_name_with_its_topic() {
        let mut v = child();
        v.id = 3;
        let rows = tree([&v]);
        assert_eq!(rows[0].name(), "agent #1");
        assert_eq!(rows[0].headline(), "agent #1  c");
        v.topic = String::new();
        let rows = tree([&v]);
        // 没有主题时不留下尾随空格：抬头必须能被原样嵌进一行标题
        assert_eq!(rows[0].headline(), "agent #1");
    }

    #[test]
    fn a_started_line_carries_the_nesting_depth_and_the_parent() {
        // 子代理也能派子代理：`#2` 是 `#1` 派的，标记行里带 `d2 p1`。
        // 层级画缩进，父决定归属——同一层有两个代理在跑时，只有父分得清谁是谁的孩子。
        let ev = parse_lifecycle("[subagent #2 started d2 p1 | 复核缓存前缀]\n");
        match &ev[0] {
            Lifecycle::Started {
                id,
                depth,
                parent,
                topic,
            } => {
                assert_eq!((*id, *depth, *parent), (2, 2, Some(1)));
                assert_eq!(topic, "复核缓存前缀");
            }
            other => panic!("expected start, got {other:?}"),
        }
    }

    #[test]
    fn marker_lookalikes_inside_the_topic_are_not_read_as_markers() {
        // 主题是任务文本，里面出现 `d3`、`p9` 这样的词完全可能。标记只在 `|` 之前，
        // 把主题读成标记会让一个正常任务凭空多出一层、还认错了爹。
        let ev = parse_lifecycle("[subagent #5 started d1 | 把 d3 那段和 p9 那个文件对比一下]\n");
        match &ev[0] {
            Lifecycle::Started { depth, parent, .. } => assert_eq!((*depth, *parent), (1, None)),
            other => panic!("expected start, got {other:?}"),
        }
    }

    #[test]
    fn a_started_line_without_a_depth_is_the_first_level() {
        // 老格式（升级前就在跑的会话、别的前端）没有这一段：当第 1 层、主会话
        // 直接派的，而不是解析失败——前端升级总是晚于已经在跑的会话。
        let ev = parse_lifecycle("[subagent #7 started | 干活]\n[subagent #8 started]\n");
        for e in &ev {
            match e {
                Lifecycle::Started { depth, parent, .. } => {
                    assert_eq!((*depth, *parent), (1, None));
                }
                other => panic!("expected start, got {other:?}"),
            }
        }
    }

    #[test]
    fn the_indent_shows_who_spawned_whom() {
        // 层级用**缩进**表达：第 1 层不缩进，每深一层挪两格。
        let mut first = child();
        first.depth = 1;
        let mut second = child();
        second.id = 2;
        second.depth = 2;
        second.parent = Some(1);
        let mut third = child();
        third.id = 3;
        third.depth = 3;
        third.parent = Some(2);
        let rows = tree([&first, &second, &third]);
        assert_eq!(rows[0].indent(), "");
        assert_eq!(rows[1].indent(), "  ");
        assert_eq!(rows[2].indent(), "    ");
        // 名字本身不带缩进：缩进是行的事，名字还是 `agent #1-2-1`（全屏框的标题要用它）。
        assert_eq!(rows[2].name(), "agent #1-1-1");
    }

    /// 一棵树：`#1` 派出 `#3`，主会话后来又派出 `#2`。
    ///
    /// 关键是**到达顺序不是树序**：`#2` 比 `#3` 后到（它的编号大），但它是根，
    /// 得排在 `#1` 那一支的后面。
    fn nest() -> Vec<SubagentView> {
        let mut root = child();
        root.id = 1;
        let mut later = child();
        later.id = 2;
        let mut kid = child();
        kid.id = 3;
        kid.depth = 2;
        kid.parent = Some(1);
        let mut grandkid = child();
        grandkid.id = 4;
        grandkid.depth = 3;
        grandkid.parent = Some(3);
        vec![root, later, kid, grandkid]
    }

    #[test]
    fn children_are_listed_directly_under_the_agent_that_spawned_them() {
        // 用户要的读法：`#1` 派出的那些行，显示在 `#1` 和下一个根之间。
        let agents = nest();
        let rows = tree(&agents);
        let order: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(order, ["1", "1-1", "1-1-1", "2"]);
    }

    #[test]
    fn a_label_is_the_path_from_the_root_down() {
        // 编号不是全局序号，是**路径**：1 号派出的第一个是 `1-1`，它再派的是
        // `1-1-1`。这样光看名字就知道在树上的哪一根。
        let mut parent = child();
        parent.id = 1;
        let mut a = child();
        a.id = 2;
        a.depth = 2;
        a.parent = Some(1);
        let mut b = child();
        b.id = 3;
        b.depth = 2;
        b.parent = Some(1);
        // `c` 是 `a`（`1-1`）的孩子：`1-1-1`
        let mut c = child();
        c.id = 4;
        c.depth = 3;
        c.parent = Some(2);
        let rows = tree([&parent, &a, &b, &c]);
        let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, ["1", "1-1", "1-1-1", "1-2"]);
    }

    #[test]
    fn an_agent_whose_parent_is_gone_becomes_a_root() {
        // 父被 MAX_SUBAGENTS 裁掉了（或标记行是老格式）：编号另起一个，
        // 但**不丢行**——面板少一行比编号不连续难查得多。
        let mut orphan = child();
        orphan.id = 9;
        orphan.depth = 2;
        orphan.parent = Some(1);
        let rows = tree([&orphan]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "1");
    }

    #[test]
    fn a_parent_that_could_not_have_spawned_it_is_ignored() {
        // 父一定先于孩子出生，id 是同一个计数器发的：`p` 比自己大的标记行是错的
        // （串了会话、或前端自己拼的），认了它就会造出环，遍历再也走不到那些节点。
        let mut weird = child();
        weird.id = 3;
        weird.parent = Some(5);
        let rows = tree([&weird]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "1");
    }
}
