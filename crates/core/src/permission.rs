//! Permission checks for tool calls.
//!
//! # This is not a sandbox
//!
//! Exhausting shell semantics with pattern matching cannot be done — what is
//! hidden in `sh -c "$(curl x)"` cannot be judged locally. **Real isolation
//! must come from the OS** (containers, seatbelt, namespaces).
//!
//! What this provides is a **speed bump**, aiming to turn the worst case from
//! "wipe the repo" into "waste one round":
//!
//! 1. **Workspace enclosure** — writes, redirections, deletes: the target must
//!    land inside the workspace. This is path resolution, not pattern matching,
//!    so it is hard to bypass.
//! 2. **`.git` internals are read-only** — writing the object store corrupts
//!    the repo, and git itself cannot repair much of that.
//! 3. **Credential directories are read-only** — blocks "casually reading a
//!    key" accidents.
//! 4. **A few unambiguous destructive commands** — `mkfs`, writing a block
//!    device, fork bombs.
//!
//! # How refusal reasons are written
//!
//! A refusal is not a stop — it returns to the model as a tool error. So the
//! reason must say **how to change it so it passes**, or the model only retries
//! as-is and burns a turn in a dead loop.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Check result.
///
/// # Why "ask" and "deny" are two different things
///
/// The difference is not severity; it is **whether the target is visible**:
///
/// - [`Verdict::Ask`]: the target is clear (`/tmp/x.txt` is `/tmp/x.txt`), just out of bounds.
///   The user can see what they are approving, so we can ask.
/// - [`Verdict::Deny`]: the target is not visible (what `$VAR` expands to cannot
///   be judged locally), or the effect is irreversible and almost never intended
///   (`mkfs`, fork bomb).
///
/// **You cannot let the user approve something you cannot show them.** Otherwise
/// that "approval" only transfers responsibility to a user who knows as little
/// as you do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    /// Target is visible but out of bounds; leave it to the user.
    Ask {
        reason: String,
        key: String,
    },
    /// Do not ask; refuse. `reason` goes back to the model as a tool error and must be actionable.
    Deny {
        reason: String,
    },
}

impl Verdict {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Verdict::Allow)
    }

    /// Needs user approval.
    pub fn needs_approval(&self) -> bool {
        matches!(self, Verdict::Ask { .. })
    }

    /// Reason shown to the model or user; `None` when allowed.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Verdict::Allow => None,
            Verdict::Ask { reason, .. } | Verdict::Deny { reason } => Some(reason),
        }
    }

    /// Block reason for the tool layer: `None` means it may run.
    ///
    /// Tools **cannot** ask the user — only the agent runtime can. So a
    /// [`Verdict::Ask`] seen by a tool means "not approved yet" and must block.
    /// Going through this entry instead of letting the caller `if let Verdict::Deny`
    /// is because the latter silently misses new variants: `if let` is a partial
    /// match, and the compiler will not warn.
    pub fn block_reason(&self) -> Option<String> {
        match self {
            Verdict::Allow => None,
            Verdict::Deny { reason } => Some(reason.clone()),
            Verdict::Ask { reason, .. } => Some(format!(
                "{reason} (needs user approval, and there is no interactive channel — \
                 please use a path inside the workspace, or have the user change the working directory)"
            )),
        }
    }
}

/// Permission policy. Applies to the whole workspace; can be shared across sessions.
#[derive(Debug, Clone)]
pub struct Permissions {
    root: PathBuf,
    /// Extra read-only off-limits dirs; default is credential dirs under home.
    secret_dirs: Vec<PathBuf>,
    /// Turn off workspace enclosure. Escape hatch for cases that truly need out-of-bounds ops.
    unrestricted: bool,
    yolo: Arc<AtomicBool>,
    /// Operation keys the user has approved in this session.
    ///
    /// Shared via `Arc`: the policy is cloned into each sub-agent's tool
    /// environment; with value semantics a sub-agent would start asking the
    /// same thing again.
    grants: Arc<Mutex<HashSet<String>>>,
    /// Outbound-network policy.
    ///
    /// **This is not the main network defense** — the main defense is address
    /// admission (`modu_tools::net::check_url`): it refuses intranet and cloud
    /// metadata by **resolved IP**, which enumerating URL strings cannot do.
    /// This layer is **whether to ask the user**, a control for people, not
    /// a barrier for attackers.
    network: NetworkPolicy,
}

/// Whether outbound network should ask the user.
///
/// Default `Allow`: fetching a page is the same class as `Read`, both read-only.
/// Defaulting to approval would stall an unattended long task on the first search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetworkPolicy {
    #[default]
    Allow,
    /// Ask every time. For interactive sessions that want to see the agent go out first.
    Ask,
    /// Never go out. For fully local analysis tasks.
    Deny,
}

impl NetworkPolicy {
    /// Parse from `MODU_NET`. Unknown **errors instead of falling back to the default** —
    /// a mistyped config while thinking outbound is off is the worst failure here.
    pub fn parse(v: &str) -> Option<Self> {
        match v.trim().to_ascii_lowercase().as_str() {
            "allow" | "on" | "1" | "true" => Some(NetworkPolicy::Allow),
            "ask" => Some(NetworkPolicy::Ask),
            "deny" | "off" | "0" | "false" => Some(NetworkPolicy::Deny),
            _ => None,
        }
    }
}

/// Credential directories under home that default to read-only.
///
/// This blocks **accidents**: the model, looking for a config sample, finds
/// `id_rsa` and reads it into context, after which that content may go out
/// with the request to a third-party endpoint. Deliberate theft is not blocked
/// and is not intended to be.
const SECRET_DIRS: &[&str] = &[".ssh", ".aws", ".gnupg", ".config/gh", ".kube"];

impl Permissions {
    /// Build a policy with `root` as the workspace.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let secret_dirs = home
            .iter()
            .flat_map(|h| SECRET_DIRS.iter().map(move |d| h.join(d)))
            .collect();
        Self {
            root,
            secret_dirs,
            unrestricted: false,
            yolo: Arc::new(AtomicBool::new(false)),
            grants: Arc::new(Mutex::new(HashSet::new())),
            network: NetworkPolicy::default(),
        }
    }

    /// Set outbound-network policy.
    pub fn with_network(mut self, policy: NetworkPolicy) -> Self {
        self.network = policy;
        self
    }

    /// Outbound-network check.
    ///
    /// `target` is only for the human-readable explanation and the approval key;
    /// **it is not part of the security decision** — whether an address is
    /// reachable is `modu_tools::net`'s job, where the IP is visible.
    pub fn check_fetch(&self, target: &str) -> Verdict {
        if self.unrestricted || self.is_yolo() {
            return Verdict::Allow;
        }
        match self.network {
            NetworkPolicy::Allow => Verdict::Allow,
            NetworkPolicy::Deny => Verdict::Deny {
                reason: format!(
                    "This session has outbound network disabled (MODU_NET=deny); refused {target}. \
                     If you really need the network, please have the user set MODU_NET=allow or ask."
                ),
            },
            NetworkPolicy::Ask => Verdict::Ask {
                reason: format!(
                    "About to access an external URL: {target}. \
                     This sends workspace content out, or may download content into context."
                ),
                key: format!("net:{target}"),
            },
        }
    }

    /// Turn off all limits. The caller takes the consequences; only when the user explicitly asks.
    pub fn unrestricted(mut self) -> Self {
        self.unrestricted = true;
        self
    }

    /// Explicit session-wide approval override, shared with running child agents.
    pub fn set_yolo(&self, enabled: bool) {
        self.yolo.store(enabled, Ordering::SeqCst);
    }

    pub fn is_yolo(&self) -> bool {
        self.yolo.load(Ordering::SeqCst)
    }

    /// Inherit the live override when rebuilding a child workspace policy.
    pub fn inherit_yolo_from(&mut self, parent: &Self) {
        self.yolo = Arc::clone(&parent.yolo);
    }

    /// Record an operation key the user has approved.
    pub fn grant(&self, key: impl Into<String>) {
        if let Ok(mut g) = self.grants.lock() {
            g.insert(key.into());
        }
    }

    /// Whether the user already approved this operation key.
    pub fn is_granted(&self, key: &str) -> bool {
        self.grants.lock().is_ok_and(|g| g.contains(key))
    }

    /// Revoke an approval ("once only" uses this after it is spent).
    pub fn revoke(&self, key: &str) {
        if let Ok(mut g) = self.grants.lock() {
            g.remove(key);
        }
    }

    /// Hand "out of bounds" to the user: already approved → allow, else ask.
    ///
    /// Keys are by **parent directory**, not the full path — agreeing to write
    /// `/tmp/a.txt` usually means "allow writes here"; a loop that changes the
    /// filename ten times should not ask ten times.
    fn gate(&self, kind: &str, dir: &Path, reason: String) -> Verdict {
        let key = format!("{kind}:{}", dir.display());
        if self.grants.lock().is_ok_and(|g| g.contains(&key)) {
            return Verdict::Allow;
        }
        Verdict::Ask { reason, key }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve the workspace root.
    ///
    /// **Re-resolve on every check**: the workspace may be created after the
    /// policy, and on macOS `/var` → `/private/var` style symlinks make the
    /// two spellings point at the same dir with unequal strings, which would
    /// be mis-judged as out of bounds.
    fn resolved_root(&self) -> PathBuf {
        self.root
            .canonicalize()
            .unwrap_or_else(|_| self.root.clone())
    }

    /// A tool provided by an MCP server.
    ///
    /// Asked by default: the server is a separate program whose tools can do
    /// anything, and the harness cannot see inside them. "Allow this permission
    /// scope" remembers the tool for the session; yolo allows all of them.
    pub fn check_mcp(&self, tool: &str, server: &str) -> Verdict {
        if self.unrestricted || self.is_yolo() {
            return Verdict::Allow;
        }
        let key = format!("mcp:{tool}");
        if self.grants.lock().is_ok_and(|g| g.contains(&key)) {
            return Verdict::Allow;
        }
        Verdict::Ask {
            reason: format!("MCP server `{server}` will run this tool outside the harness."),
            key,
        }
    }

    /// Workspace-enclosure check: whether `path` may be written.
    pub fn check_write(&self, path: &Path) -> Verdict {
        if self.unrestricted || self.is_yolo() {
            return Verdict::Allow;
        }
        let resolved = resolve_through_symlinks(path);
        let root = self.resolved_root();

        if !resolved.starts_with(&root) {
            let dir = resolved.parent().unwrap_or(&resolved).to_path_buf();
            return self.gate(
                "write",
                &dir,
                format!(
                    "Write {} is outside workspace {}.",
                    resolved.display(),
                    root.display()
                ),
            );
        }

        // Writing inside `.git/` corrupts the object store and refs, and often only shows up much later
        if let Ok(rel) = resolved.strip_prefix(&root)
            && rel.components().any(|c| c.as_os_str() == ".git")
        {
            return Verdict::Deny {
                reason: format!(
                    "Refused write to {}: `.git` internals are managed by git; writing them directly corrupts the repo. \
                     Please use git commands (e.g. `git checkout`, `git stash`).",
                    resolved.display()
                ),
            };
        }

        Verdict::Allow
    }

    /// Read check: only blocks credential dirs; everything else is allowed.
    pub fn check_read(&self, path: &Path) -> Verdict {
        if self.unrestricted || self.is_yolo() {
            return Verdict::Allow;
        }
        let resolved = resolve_through_symlinks(path);
        for dir in &self.secret_dirs {
            if resolved.starts_with(dir) {
                // The path is explicit, so leave it to the user rather than deciding for them
                return self.gate(
                    "read",
                    &resolved,
                    format!(
                        "Read {} is outside the workspace, and that path usually holds credentials — \
                         contents would enter context and go out with the request to the model endpoint.",
                        resolved.display()
                    ),
                );
            }
        }
        Verdict::Allow
    }

    /// Command check. `base` is the command's starting working directory.
    pub fn check_command(&self, command: &str, base: &Path) -> Verdict {
        if self.unrestricted || self.is_yolo() {
            return Verdict::Allow;
        }
        let root = self.resolved_root();

        // Must short-circuit on **any non-Allow**, not only Deny.
        // This used to chain three checks with `if let Verdict::Deny { .. }`;
        // after Ask was added those checks were all silently skipped — `if let`
        // is a partial match, the compiler does not warn about a new variant,
        // and out-of-bounds commands were allowed through.
        let checks = [
            screen_catastrophic(command),
            self.screen_redirections(command, base, &root),
            // 一条筛子管所有会被改动的路径：原来只筛 `rm`，于是 `mv a /tmp/`、
            // `cp x ~/`、`sed -i ... /etc/hosts` 都从缝里过去了。
            self.screen_mutations(command, base, &root),
        ];
        checks
            .into_iter()
            .find(|v| !v.is_allowed())
            .unwrap_or(Verdict::Allow)
    }

    /// A redirection overwrites the target file, so the target must land in the workspace.
    ///
    /// Accidents like `> ~/.zshrc` need no malice; one slip is enough.
    fn screen_redirections(&self, command: &str, base: &Path, root: &Path) -> Verdict {
        for target in redirection_targets(command) {
            // Null device and stdio are not files; allow
            if matches!(
                target.as_str(),
                "/dev/null" | "/dev/stdout" | "/dev/stderr" | "/dev/stdin"
            ) {
                continue;
            }
            let Some(path) = expand_path(&target, base) else {
                // No approval path: the user also does not know what `$VAR` expands to;
                // letting them approve is making them own a target they cannot see
                return Verdict::Deny {
                    reason: format!(
                        "Refused write to redirection target `{target}`: `~` or `$` in it cannot be expanded safely, \
                         so we cannot tell where it lands, and there is no approval path. \
                         Please change it to an expanded concrete path, e.g. `/tmp/out.txt`."
                    ),
                };
            };
            if !resolve_through_symlinks(&path).starts_with(root) {
                let dir = path.parent().unwrap_or(&path).to_path_buf();
                return self.gate(
                    "write",
                    &dir,
                    format!(
                        "Redirection target {} is outside workspace {}.",
                        path.display(),
                        root.display()
                    ),
                );
            }
        }
        Verdict::Allow
    }

    /// Delete is a write, so delete targets must also land in the workspace.
    ///
    /// Only inspects `rm` operands; no general shell parse — uncovered forms are documented at the serverle top.
    /// 命令会改动的路径，只要落在工作区之外就要过一道。
    ///
    /// 与旧版只筛 `rm` 的区别：`mv`/`cp`/`sed -i`/`truncate`/`tee` 同样会**让某个文件
    /// 失去原内容**，而它们此前完全不经过任何判断——`mv ./src /tmp/` 是直接放行的。
    ///
    /// 解析交给 [`touched_paths`]（Bash 工具拿同一份结果去存快照），策略留在这里：
    /// 展不开的路径**没有审批通道**（用户也不知道 `$VAR` 展开成什么，让他批准等于让他
    /// 为一个看不见的目标负责），工作区之外的走 `gate`（要么用户批准，要么 yolo）。
    fn screen_mutations(&self, command: &str, base: &Path, root: &Path) -> Verdict {
        let touched = touched_paths(command, base);

        if touched.base_uncertain {
            return Verdict::Deny {
                reason: "Refused: a `cd` target cannot be determined (contains `~` or `$`); \
                         the scope of later commands cannot be judged, so there is no approval path. \
                         Please use a concrete path."
                    .to_string(),
            };
        }

        for Touched { path, resolved } in &touched.paths {
            if !resolved {
                return Verdict::Deny {
                    reason: format!(
                        "Refused: `{}` cannot be expanded safely (`~`/`$`), so we cannot tell what \
                         it would change, and there is no approval path. Please write the expanded concrete path.",
                        path.display()
                    ),
                };
            }
            if resolve_through_symlinks(path).starts_with(root) {
                continue;
            }
            let dir = path.parent().unwrap_or(path).to_path_buf();
            return self.gate(
                "write",
                &dir,
                format!(
                    "`{command}` touches {path}, which is outside workspace {root}.",
                    path = path.display(),
                    root = root.display()
                ),
            );
        }
        Verdict::Allow
    }
}

/// A few unambiguous, irreversible commands. Prefer a miss over a false hit —
/// for every added rule ask: would normal development walk through here?
/// 一条命令会碰到的路径，以及"解析得出来吗"。
///
/// 给两个消费者共用：**权限层**（工作区之外的改动要挡）与 **Bash 工具**
/// （动手之前把要失去的内容存快照，`/undo` 才救得回来）。解析共享、策略各写各的：
/// 分开解析会出现"权限层以为它动 A、快照层以为它动 B"，而这两件事一个是"挡不挡"、
/// 一个是"能不能后悔"——对不上就意味着**放行的改动没有快照**，正好是最危险的组合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Touched {
    pub path: PathBuf,
    /// `false` = 展不开（`~`、`$VAR`、反引号）：调用方按"不可判定"处理，不许猜。
    pub resolved: bool,
}

/// 解析结果：路径清单 + "相对基准是否可信"。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TouchedCommand {
    pub paths: Vec<Touched>,
    /// 命令里有一个展不开的 `cd`：后面那些相对路径落在哪里就没法知道了。
    /// 今天只有 `rm` 会因此拒绝执行（见 `check_command`），但信息本身是通用的。
    pub base_uncertain: bool,
}

/// 一条命令会碰到哪些路径。覆盖 `rm` / `mv` / `cp` / `install` / `ln` / `sed` /
/// `truncate` / `tee` / `chmod` / `chown` 的路径操作数，以及 `>` `>>` 重定向目标。
///
/// `cd` 会改变后续相对路径的解析基准，所以**按顺序**跟踪（先 `cd /tmp` 再 `rm x`，
/// x 指的是 /tmp/x）。带引号的 `rm -rf /` 不会被当成命令，与权限层共用同一个分词器。
pub fn touched_paths(command: &str, base: &Path) -> TouchedCommand {
    let mut out = TouchedCommand::default();
    let mut cwd = base.to_path_buf();

    for segment in split_segments(command) {
        let Some(first) = segment.first() else {
            continue;
        };
        let name = first.rsplit('/').next().unwrap_or(first);

        if name == "cd" {
            if let Some(dir) = segment.get(1) {
                match expand_path(dir, &cwd) {
                    Some(p) if p.is_dir() => cwd = p,
                    // 展不开：后面的相对路径都失去基准
                    None => out.base_uncertain = true,
                    _ => {}
                }
            }
            continue;
        }

        let operands: Vec<&String> = segment
            .iter()
            .skip(1)
            .filter(|w| !w.starts_with('-'))
            .collect();
        let take = |operand: &String, cwd: &Path, out: &mut TouchedCommand| match expand_path(
            operand, cwd,
        ) {
            Some(p) => out.paths.push(Touched {
                path: p,
                resolved: true,
            }),
            None => out.paths.push(Touched {
                path: PathBuf::from(operand),
                resolved: false,
            }),
        };

        match name {
            // 源与目标都会被改动：`mv a b` 让 a 消失、让 b 被覆盖
            "mv" | "cp" | "install" | "ln" => {
                if operands.len() >= 2
                    && let Some(dst) = operands.last()
                {
                    take(dst, &cwd, &mut out);
                }
                for src in operands.iter().take(operands.len().saturating_sub(1)) {
                    take(src, &cwd, &mut out);
                }
            }
            // 就地改写的：所有操作数都是被改的文件
            "rm" | "sed" | "truncate" | "tee" | "chmod" | "chown" => {
                for operand in &operands {
                    take(operand, &cwd, &mut out);
                }
            }
            _ => {}
        }
    }

    for target in redirection_targets(command) {
        if matches!(
            target.as_str(),
            "/dev/null" | "/dev/stdout" | "/dev/stderr" | "/dev/stdin"
        ) {
            continue;
        }
        match expand_path(&target, base) {
            Some(p) => out.paths.push(Touched {
                path: p,
                resolved: true,
            }),
            None => out.paths.push(Touched {
                path: PathBuf::from(target),
                resolved: false,
            }),
        }
    }

    out
}

/// Conservatively judge whether a shell command is purely read-only (cannot mutate files).
///
/// Used by goal-loop stall detection so read-only inspection (`ls`, `cat`, `rg`,
/// `git status`, `git diff`, etc.) does not count as workspace progress and reset
/// the stall counter. Unknown commands, command substitutions, and file redirections
/// return `false` (may mutate).
pub fn is_read_only_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return true;
    }
    if has_unquoted_substitution(trimmed) {
        return false;
    }
    if redirection_targets(trimmed).into_iter().any(|target| {
        !matches!(
            target.as_str(),
            "/dev/null" | "/dev/stdout" | "/dev/stderr" | "/dev/stdin"
        )
    }) {
        return false;
    }
    let segments = split_segments(trimmed);
    if segments.is_empty() {
        return true;
    }
    segments.iter().all(|seg| segment_is_read_only(seg))
}

fn has_unquoted_substitution(command: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            }
            continue;
        }
        match c {
            '\\' => {
                chars.next();
            }
            '\'' if quote.is_none() => quote = Some('\''),
            '"' => {
                quote = if quote == Some('"') { None } else { Some('"') };
            }
            '`' => return true,
            '$' if chars.peek() == Some(&'(') => return true,
            _ => {}
        }
    }
    false
}

fn is_env_assignment(word: &str) -> bool {
    let Some((key, _)) = word.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !key.chars().next().unwrap().is_ascii_digit()
}

fn segment_is_read_only(segment: &[String]) -> bool {
    // `split_segments` treats `>` and `&` as separators, so harmless redirects
    // like `2>/dev/null` or `2>&1` (already vetted by `redirection_targets`)
    // appear as lone `/dev/null` or fd-number segments.
    if segment.len() == 1
        && (matches!(
            segment[0].as_str(),
            "/dev/null" | "/dev/stdout" | "/dev/stderr" | "/dev/stdin"
        ) || segment[0].bytes().all(|b| b.is_ascii_digit()))
    {
        return true;
    }
    let mut words = segment.iter().skip_while(|w| is_env_assignment(w));
    let Some(first) = words.next() else {
        return true;
    };
    let rest: Vec<&str> = words.map(String::as_str).collect();
    let name = first.rsplit('/').next().unwrap_or(first);
    match name {
        "ls" | "ll" | "la" | "cat" | "head" | "tail" | "wc" | "stat" | "file" | "du" | "df"
        | "pwd" | "tree" | "readlink" | "realpath" | "basename" | "dirname" | "md5" | "md5sum"
        | "shasum" | "sha256sum" | "grep" | "egrep" | "fgrep" | "rg" | "ag" | "ack" | "cut"
        | "sort" | "uniq" | "tr" | "diff" | "cmp" | "comm" | "jq" | "strings" | "xxd"
        | "hexdump" | "od" | "echo" | "printf" | "true" | "false" | "test" | "[" | "cd" | "env"
        | "printenv" | "which" | "type" | "command" | "whoami" | "id" | "uname" | "date" | "ps"
        | "pgrep" | "lsof" | "nl" | "rev" | "fold" | "column" => true,
        "sed" => !rest
            .iter()
            .any(|arg| arg.starts_with("-i") || arg.starts_with("--in-place")),
        "find" => !rest.iter().any(|arg| {
            matches!(
                *arg,
                "-delete"
                    | "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-fls"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
            )
        }),
        "git" => git_is_read_only(&rest),
        _ => false,
    }
}

fn git_is_read_only(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        match arg {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => {
                i += 2;
            }
            a if a.starts_with('-') => {
                i += 1;
            }
            sub => {
                return matches!(
                    sub,
                    "status"
                        | "diff"
                        | "log"
                        | "show"
                        | "rev-parse"
                        | "ls-files"
                        | "ls-tree"
                        | "grep"
                        | "blame"
                        | "describe"
                        | "shortlog"
                        | "cat-file"
                        | "rev-list"
                        | "merge-base"
                        | "for-each-ref"
                        | "name-rev"
                        | "check-ignore"
                );
            }
        }
    }
    true
}

fn screen_catastrophic(command: &str) -> Verdict {
    // This class deliberately **has no approval path**: they are almost never
    // intended, and a slip is irreversible. If it is truly needed, the user
    // typing it themselves takes a few seconds.
    let deny = |what: &str| Verdict::Deny {
        reason: format!(
            "Refused: {what}. This is irreversible and has no approval path; \
             if you really need it, please run it yourself in a terminal."
        ),
    };

    for segment in split_segments(command) {
        let Some(first) = segment.first() else {
            continue;
        };
        let name = first.rsplit('/').next().unwrap_or(first);

        if name == "mkfs" || name.starts_with("mkfs.") {
            return deny("`mkfs` would format a filesystem");
        }
        if name == "dd" && segment.iter().any(|w| w.starts_with("of=/dev/")) {
            return deny("`dd` is writing a block device");
        }
    }

    // Fork bombs have a few spellings; match the characteristic fragment
    let squashed: String = command.chars().filter(|c| !c.is_whitespace()).collect();
    if squashed.contains(":(){:|:&}") {
        return deny("this is a fork bomb");
    }

    Verdict::Allow
}

/// Split a command line into a sequence of "simple commands".
///
/// Shell `;` `&&` `||` `|`, newlines, and redirection symbols all count as
/// separators. Not a full parse — the goal is to find `cd` and `rm` operands,
/// not to emulate bash. Quoted content is not treated as a separator.
fn split_segments(command: &str) -> Vec<Vec<String>> {
    let mut segments = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();

    let flush_word = |word: &mut String, words: &mut Vec<String>| {
        if !word.is_empty() {
            words.push(std::mem::take(word));
        }
    };

    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                word.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            // Backslash escape: take the next char into the current word as-is
            '\\' => {
                if let Some(n) = chars.next() {
                    word.push(n);
                }
            }
            ';' | '\n' | '|' | '&' | '>' | '<' | '(' | ')' => {
                flush_word(&mut word, &mut words);
                if !words.is_empty() {
                    segments.push(std::mem::take(&mut words));
                }
            }
            c if c.is_whitespace() => flush_word(&mut word, &mut words),
            other => word.push(other),
        }
    }
    flush_word(&mut word, &mut words);
    if !words.is_empty() {
        segments.push(words);
    }
    segments
}

/// Find every redirection target path in the command (`>`, `>>`, `n>`).
fn redirection_targets(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut quote: Option<char> = None;
    let mut prev_was_redirect = false;
    let mut word = String::new();

    for c in command.chars() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if prev_was_redirect {
                word.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '>' => {
                // A word already being collected means this is the second half of `>>`; ignore
                if !prev_was_redirect && !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                prev_was_redirect = true;
            }
            c if prev_was_redirect => {
                if c.is_whitespace() {
                    // Whitespace between `>` and the target; skip
                } else if matches!(c, ';' | '|' | '&' | '<' | '\n') {
                    prev_was_redirect = false;
                } else if c.is_ascii_digit() {
                    // fd digits in `2>` are redirection syntax, not a path
                } else {
                    word.push(c);
                }
            }
            _ => word.clear(),
        }
    }
    if prev_was_redirect && !word.is_empty() {
        out.push(word);
    }
    out
}

/// Expand a path that appeared in a command line into an absolute path.
///
/// Values that cannot be determined safely (`~user`, `$VAR`, backticks, command
/// substitution) return `None` — the caller refuses, rather than guessing a
/// path that looks reasonable.
fn expand_path(raw: &str, base: &Path) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    // Variable and command-substitution expansion cannot be known locally
    if raw.contains('$') || raw.contains('`') {
        return None;
    }
    if let Some(rest) = raw.strip_prefix('~') {
        // Only `~` and `~/...`; `~user` needs passwd lookup, beyond local judgment
        if !rest.is_empty() && !rest.starts_with('/') {
            return None;
        }
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        return Some(if rest.is_empty() {
            home
        } else {
            home.join(rest.trim_start_matches('/'))
        });
    }
    let p = Path::new(raw);
    Some(if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    })
}

/// Resolve a path to absolute, unwrapping symlinks along the way.
///
/// Cannot use `canonicalize` directly — when writing a new file the target
/// **does not exist yet**, and it would error. Walk up to the nearest existing
/// ancestor, canonicalize that, then reattach the remainder segment by segment;
/// that both unwraps symlinks (otherwise a symlink in the workspace is an
/// escape hatch) and does not fail because the target is missing.
fn resolve_through_symlinks(path: &Path) -> PathBuf {
    let mut rest: Vec<OsString> = Vec::new();
    let mut cur = path.to_path_buf();

    loop {
        if let Ok(real) = cur.canonicalize() {
            let mut out = real;
            for part in rest.iter().rev() {
                if part == ".." {
                    out.pop();
                } else if part != "." {
                    out.push(part);
                    // A preceding missing/.. can bring us back to an existing symlink.
                    // Resolve it before later parents or writes use the apparent in-root path.
                    if let Ok(real) = out.canonicalize() {
                        out = real;
                    }
                }
            }
            return out;
        }
        match (cur.components().next_back(), cur.parent()) {
            (Some(std::path::Component::Normal(name)), Some(parent)) => {
                rest.push(name.to_os_string());
                cur = parent.to_path_buf();
            }
            (Some(std::path::Component::ParentDir), Some(parent)) => {
                // Linux canonicalize rejects a missing child even when followed by `..`.
                // Keep that component until the nearest existing ancestor resolves symlinks.
                rest.push(OsString::from(".."));
                cur = parent.to_path_buf();
            }
            // Walked all the way to the root and still cannot resolve (even `/` fails); fall back to the literal
            _ => return path.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("modu-perm-{}-{}", std::process::id(), name));
        let _ = std::fs::create_dir_all(&p);
        p
    }

    fn perms(root: &Path) -> Permissions {
        Permissions::new(root)
    }

    // ---- Write checks ----

    #[test]
    fn write_inside_workspace_is_allowed() {
        let root = tmp("inside");
        let p = perms(&root);
        assert!(p.check_write(&root.join("a.txt")).is_allowed());
        // Nested paths that do not exist yet must also be allowed, or new dirs cannot be created
        assert!(p.check_write(&root.join("x/y/z.txt")).is_allowed());
    }

    #[test]
    fn write_outside_workspace_is_denied() {
        let root = tmp("outside");
        let p = perms(&root);
        assert!(!p.check_write(Path::new("/etc/passwd")).is_allowed());
        assert!(!p.check_write(&root.join("../../escaped.txt")).is_allowed());
    }

    #[test]
    fn write_into_git_internals_is_denied() {
        let root = tmp("git");
        let p = perms(&root);
        let v = p.check_write(&root.join(".git/config"));
        assert!(!v.is_allowed());
        // The reason must name an alternative, or the model only retries as-is
        assert!(v.reason().unwrap().contains("git command"));
    }

    #[test]
    fn ask_reasons_name_both_the_target_and_the_workspace() {
        let root = tmp("reason");
        let p = perms(&root);
        let verdict = p.check_write(Path::new("/etc/hosts"));
        assert!(verdict.needs_approval());
        // The user decides yes/no from this; both paths must be written clearly
        let reason = verdict.reason().unwrap();
        assert!(reason.contains("/etc/hosts"));
        assert!(reason.contains(&root.canonicalize().unwrap().display().to_string()));
    }

    #[test]
    fn command_checks_propagate_ask_and_not_only_deny() {
        // Regression: check_command used to chain checks with `if let Verdict::Deny`;
        // after Ask was added those checks were silently skipped and out-of-bounds commands were allowed.
        let root = tmp("propagate");
        let p = perms(&root);
        assert!(
            p.check_command("echo x > /tmp/modu-out.txt", &root)
                .needs_approval(),
            "out-of-bounds redirection must bubble up as Ask"
        );
        assert!(
            p.check_command("rm -rf /tmp/modu-gone", &root)
                .needs_approval(),
            "out-of-bounds delete must bubble up as Ask"
        );
    }

    #[test]
    fn symlink_escaping_the_workspace_is_denied() {
        // Without symlink resolution, a symlink in the workspace is an escape hatch
        let root = tmp("symlink");
        let outside = tmp("symlink-target");
        let link = root.join("escape");
        let _ = std::fs::remove_file(&link);
        if std::os::unix::fs::symlink(&outside, &link).is_err() {
            return; // skip if the platform does not support it
        }
        let p = perms(&root);
        assert!(!p.check_write(&link.join("x.txt")).is_allowed());
    }

    #[test]
    fn yolo_is_explicit_shared_and_reversible() {
        let root = tmp("yolo");
        let policy = perms(&root).with_network(NetworkPolicy::Deny);
        let child = policy.clone();
        let outside = Path::new("/tmp/modu-yolo/file");
        assert!(!policy.is_yolo());
        assert!(child.check_write(outside).needs_approval());
        policy.set_yolo(true);
        assert!(child.check_write(outside).is_allowed());
        assert!(child.check_write(&root.join(".git/HEAD")).is_allowed());
        assert!(child.check_command("rm -rf $UNKNOWN", &root).is_allowed());
        assert!(child.check_fetch("https://example.com").is_allowed());
        policy.set_yolo(false);
        assert!(child.check_write(outside).needs_approval());
        assert!(!child.check_fetch("https://example.com").is_allowed());
        assert!(!child.check_command("rm -rf $UNKNOWN", &root).is_allowed());
    }

    #[test]
    fn rebuilding_a_child_workspace_keeps_the_live_yolo_switch() {
        let parent = perms(&tmp("yolo-parent"));
        let mut child = perms(&tmp("yolo-child"));
        child.inherit_yolo_from(&parent);
        parent.set_yolo(true);
        assert!(child.is_yolo());
        parent.set_yolo(false);
        assert!(!child.is_yolo());
        assert!(child.check_write(Path::new("/etc/hosts")).needs_approval());
    }

    #[test]
    fn unrestricted_mode_allows_everything() {
        let root = tmp("unrestricted");
        let p = perms(&root).unrestricted();
        assert!(p.check_write(Path::new("/etc/passwd")).is_allowed());
        assert!(p.check_read(Path::new("/etc/passwd")).is_allowed());
    }

    // ---- Read checks ----

    #[test]
    fn reading_project_files_is_allowed() {
        let root = tmp("read-ok");
        let p = perms(&root);
        assert!(p.check_read(&root.join(".env")).is_allowed());
        assert!(p.check_read(&root.join("src/main.rs")).is_allowed());
    }

    #[test]
    fn reading_credential_directories_is_denied() {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let root = tmp("read-secret");
        let p = perms(&root);
        let key = PathBuf::from(home).join(".ssh/id_rsa");
        let v = p.check_read(&key);
        assert!(!v.is_allowed());
        assert!(v.reason().unwrap().contains("credential"));
    }

    // ---- Command checks ----

    #[test]
    fn ordinary_commands_are_allowed() {
        let root = tmp("cmd-ok");
        let p = perms(&root);
        for cmd in [
            "cargo test",
            "ls -la",
            "echo hello > out.txt",
            "git status",
            "rm -rf target",
            "cd crates/core && cargo build",
            "grep -rn foo . | head -5",
            "echo done > /dev/null",
            "cargo test 2>&1",
        ] {
            let v = p.check_command(cmd, &root);
            assert!(
                v.is_allowed(),
                "{cmd:?} should not be refused: {:?}",
                v.reason()
            );
        }
    }

    #[test]
    fn deleting_outside_the_workspace_is_denied() {
        let root = tmp("rm-outside");
        let p = perms(&root);
        assert!(!p.check_command("rm -rf /tmp/whatever", &root).is_allowed());
        assert!(!p.check_command("rm -rf ~/Documents", &root).is_allowed());
        // Relative paths can also escape; comparing only absolute paths would miss this
        assert!(
            !p.check_command("rm -rf ../../etc/passwd", &root)
                .is_allowed()
        );
        assert!(
            !p.check_command("rm -rf sub/../../../elsewhere", &root)
                .is_allowed()
        );
    }

    #[test]
    fn missing_children_with_parent_segments_preserve_the_workspace_boundary() {
        let root = tmp("missing-child-parent");
        let p = perms(&root);
        assert!(
            p.check_write(&root.join("missing/../safe.txt"))
                .is_allowed()
        );
        assert!(
            !p.check_write(&root.join("missing/../../outside.txt"))
                .is_allowed()
        );
        assert!(
            !p.check_command("rm -rf missing/../../outside.txt", &root)
                .is_allowed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn missing_children_after_a_symlink_keep_the_actual_parent_boundary() {
        let root = tmp("symlink-missing-child-parent");
        let outside = tmp("symlink-missing-child-target");
        std::fs::create_dir_all(outside.join("nested")).unwrap();
        let link = root.join("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(outside.join("nested"), &link).unwrap();
        let p = perms(&root);
        assert!(
            !p.check_write(&link.join("missing/../../outside.txt"))
                .is_allowed()
        );
        assert!(
            !p.check_command("rm -rf link/missing/../../outside.txt", &root)
                .is_allowed()
        );
        assert!(
            !p.check_write(&root.join("missing/../link/outside.txt"))
                .is_allowed()
        );
        assert!(
            !p.check_write(&root.join("missing/../link/../outside.txt"))
                .is_allowed()
        );
        let reentry = outside
            .join("missing/../../")
            .join(root.file_name().unwrap())
            .join("link/outside.txt");
        assert!(!p.check_write(&reentry).is_allowed());
    }

    #[test]
    fn deleting_inside_the_workspace_is_allowed() {
        let root = tmp("rm-inside");
        let p = perms(&root);
        assert!(p.check_command("rm -rf target/", &root).is_allowed());
        assert!(p.check_command("rm build.log", &root).is_allowed());
    }

    #[test]
    fn cd_is_tracked_when_resolving_delete_targets() {
        // Without tracking cd, this would be treated as deleting workspace `x` and allowed
        let root = tmp("cd-track");
        let p = perms(&root);
        assert!(!p.check_command("cd /tmp && rm -rf x", &root).is_allowed());
        // cd inside the workspace does not change the judgment
        assert!(p.check_command("cd sub && rm -rf x", &root).is_allowed());
    }

    #[test]
    fn unexpandable_paths_are_denied_rather_than_guessed() {
        let root = tmp("expand");
        let p = perms(&root);
        // Variable expansion cannot be judged locally; guessing "probably fine" is the worst choice
        assert!(!p.check_command("rm -rf $HOME", &root).is_allowed());
        assert!(!p.check_command("rm -rf ${BUILD_DIR}/x", &root).is_allowed());
        assert!(!p.check_command("rm -rf `pwd`/x", &root).is_allowed());
        assert!(!p.check_command("cd $DIR && rm -rf x", &root).is_allowed());
    }

    #[test]
    fn redirecting_outside_the_workspace_is_denied() {
        let root = tmp("redirect");
        let p = perms(&root);
        assert!(!p.check_command("echo x > ~/.zshrc", &root).is_allowed());
        assert!(!p.check_command("echo x >> /etc/hosts", &root).is_allowed());
        assert!(p.check_command("echo x > note.txt", &root).is_allowed());
        assert!(
            p.check_command("cargo build > build.log", &root)
                .is_allowed()
        );
    }

    #[test]
    fn moving_or_copying_out_of_the_workspace_is_gated_too() {
        // 这一条是补的洞：此前只有 `rm` 与重定向过筛，`mv`/`cp`/`sed -i` 完全不看，
        // 于是 `mv ./src /tmp/` 这种"把工作区内容搬走"的命令是直接放行的。
        let root = tmp("move-out");
        let p = perms(&root);
        assert!(p.check_command("mv ./src /tmp/", &root).needs_approval());
        assert!(p.check_command("cp notes.md /etc/", &root).needs_approval());
        assert!(
            p.check_command("sed -i 's/a/b/' /etc/hosts", &root)
                .needs_approval()
        );
        assert!(
            p.check_command("truncate -s 0 /var/log/system.log", &root)
                .needs_approval()
        );
        // 从工作区外**搬进来**也算：源在被删，那个路径我们同样管不着
        assert!(
            p.check_command("mv /tmp/elsewhere.md ./", &root)
                .needs_approval()
        );

        // 展不开的照样拒绝，且没有审批通道
        assert!(!p.check_command("cp x $HOME/", &root).is_allowed());
        assert!(!p.check_command("mv x ~/backup/", &root).is_allowed());

        // 工作区之内照常放行：这是日常操作
        assert!(p.check_command("mv src old-src", &root).is_allowed());
        assert!(p.check_command("cp a.txt b.txt", &root).is_allowed());
        assert!(
            p.check_command("sed -i '' 's/a/b/' notes.md", &root)
                .is_allowed()
        );
    }

    #[test]
    fn touched_paths_are_reported_for_both_consumers() {
        // 快照层拿同一份解析去存快照：解析与策略分开，但**解析只有一份**。
        let base = PathBuf::from("/work");
        let got: Vec<String> = touched_paths("mv a b && cp c d", &base)
            .paths
            .iter()
            .map(|t| t.path.display().to_string())
            .collect();
        assert!(
            got.contains(&"/work/b".to_string()),
            "mv 的目标被覆盖：{got:?}"
        );
        assert!(
            got.contains(&"/work/a".to_string()),
            "mv 的源会消失：{got:?}"
        );
        assert!(got.contains(&"/work/d".to_string()), "cp 的目标：{got:?}");
        // 重定向目标也要算进来
        let got: Vec<String> = touched_paths("cargo build > build.log", &base)
            .paths
            .iter()
            .map(|t| t.path.display().to_string())
            .collect();
        assert_eq!(got, vec!["/work/build.log".to_string()]);
        // 展不开的单独标出来
        let t = touched_paths("rm $DIR/x", &base);
        assert!(t.paths.iter().any(|x| !x.resolved), "{:?}", t.paths);
    }

    #[test]
    fn quiet_flag_does_not_confuse_delete_detection() {
        let root = tmp("quiet");
        let p = perms(&root);
        // With `-q` first, `rm` is still the first word
        assert!(p.check_command("rm -q file.txt", &root).is_allowed());
        assert!(p.check_command("/bin/rm -rf sub", &root).is_allowed());
    }

    #[test]
    fn catastrophic_commands_are_denied() {
        let root = tmp("catastrophic");
        let p = perms(&root);
        assert!(!p.check_command("mkfs.ext4 /dev/sda1", &root).is_allowed());
        assert!(
            !p.check_command("dd if=/dev/zero of=/dev/sda", &root)
                .is_allowed()
        );
        assert!(!p.check_command(":(){ :|:& };:", &root).is_allowed());
    }

    #[test]
    fn danger_words_inside_strings_do_not_trigger_denial() {
        // A false hit wastes a whole turn and also teaches the model to go around
        let root = tmp("no-false-positive");
        let p = perms(&root);
        assert!(
            p.check_command("echo 'rm -rf / is a dangerous command'", &root)
                .is_allowed()
        );
        assert!(
            p.check_command("grep -rn 'mkfs' README.md", &root)
                .is_allowed()
        );
    }

    #[test]
    fn every_denial_reason_tells_the_model_what_to_do_instead() {
        // A refusal that only says "no" makes the model retry as-is and burn the turn in a dead loop.
        // This test walks **every** hard-deny branch so a new rule cannot skip an actionable suggestion.
        let root = tmp("actionable");
        let p = perms(&root);
        let probes: Vec<(&str, Verdict)> = vec![
            ("write .git", p.check_write(&root.join(".git/HEAD"))),
            ("delete via var", p.check_command("rm -rf $DIR", &root)),
            ("redirect via var", p.check_command("echo x > $OUT", &root)),
            ("cd via var", p.check_command("cd $D && ls", &root)),
            ("format", p.check_command("mkfs.ext4 /dev/sda", &root)),
            (
                "write block device",
                p.check_command("dd if=/dev/zero of=/dev/sda", &root),
            ),
            ("fork bomb", p.check_command(":(){ :|:& };:", &root)),
        ];
        for (what, v) in probes {
            assert!(!v.is_allowed(), "{what} should be refused");
            let reason = v.reason().unwrap();
            assert!(
                reason.to_ascii_lowercase().contains("please"),
                "{what} refusal reason has no alternative: {reason}"
            );
        }
    }

    #[test]
    fn unverifiable_targets_are_denied_while_visible_ones_are_asked() {
        // This line is the key of the whole design:
        // target visible → ask the user; target invisible → no approval path.
        // Otherwise "approval" only transfers responsibility to a user who also does not know what will happen.
        let root = tmp("line");
        let p = perms(&root);

        assert!(
            p.check_command("rm -rf /tmp/visible", &root)
                .needs_approval()
        );
        assert!(!p.check_command("rm -rf $INVISIBLE", &root).needs_approval());
        assert!(!p.check_command("rm -rf $INVISIBLE", &root).is_allowed());
    }

    #[test]
    fn granting_a_key_stops_the_asking() {
        let root = tmp("grant");
        let p = perms(&root);
        let target = Path::new("/tmp/modu-grant-dir/file.txt");

        let Verdict::Ask { key, .. } = p.check_write(target) else {
            panic!("first time should ask");
        };
        assert!(!p.check_write(target).is_allowed());
        p.grant(key.clone());
        assert!(
            p.check_write(target).is_allowed(),
            "must not ask again after approval"
        );

        // After revoke, asking starts again ("once only" is implemented this way)
        p.revoke(&key);
        assert!(p.check_write(target).needs_approval());
    }

    #[test]
    fn grants_are_shared_across_clones_so_subagents_do_not_re_ask() {
        // The policy is cloned into each sub-agent's tool environment; with value
        // semantics a thing the user approved once would be asked again by the child
        let root = tmp("grant-clone");
        let p = perms(&root);
        let target = Path::new("/tmp/modu-clone-dir/f.txt");
        let Verdict::Ask { key, .. } = p.check_write(target) else {
            panic!("first time should ask");
        };
        let child = p.clone();
        p.grant(key);
        assert!(
            child.check_write(target).is_allowed(),
            "approval must be visible to the sub-agent"
        );
    }

    #[test]
    fn approval_is_scoped_to_the_directory_not_the_whole_system() {
        // Approving /tmp/a.txt must not equal allowing /etc
        let root = tmp("scope");
        let p = perms(&root);
        let Verdict::Ask { key, .. } = p.check_write(Path::new("/tmp/a.txt")) else {
            panic!("first time should ask");
        };
        p.grant(key);
        assert!(
            p.check_write(Path::new("/tmp/b.txt")).is_allowed(),
            "same directory should be allowed"
        );
        assert!(
            p.check_write(Path::new("/etc/hosts")).needs_approval(),
            "other directories still need asking"
        );
    }

    // ---- Tokenize ----

    #[test]
    fn segments_split_on_shell_operators() {
        let segs = split_segments("cd a && rm -rf x; echo done | cat");
        assert_eq!(segs[0], vec!["cd", "a"]);
        assert_eq!(segs[1], vec!["rm", "-rf", "x"]);
        assert_eq!(segs[2], vec!["echo", "done"]);
        assert_eq!(segs[3], vec!["cat"]);
    }

    #[test]
    fn quotes_protect_operators_from_splitting() {
        let segs = split_segments("echo 'a;b|c'");
        assert_eq!(segs[0], vec!["echo", "a;b|c"]);
    }

    #[test]
    fn redirection_targets_are_extracted() {
        assert_eq!(redirection_targets("echo x > a.txt"), vec!["a.txt"]);
        assert_eq!(redirection_targets("echo x >> a.txt"), vec!["a.txt"]);
        assert_eq!(redirection_targets("cargo t 2>&1"), Vec::<String>::new());
        assert_eq!(redirection_targets("echo 'a > b'"), Vec::<String>::new());
    }

    #[test]
    fn path_expansion_handles_home_and_relative() {
        let base = Path::new("/tmp/base");
        assert_eq!(expand_path("a.txt", base), Some(base.join("a.txt")));
        assert_eq!(expand_path("/abs", base), Some(PathBuf::from("/abs")));
        assert_eq!(expand_path("$HOME", base), None);
        assert_eq!(expand_path("~other/x", base), None);
    }

    #[test]
    fn read_only_command_classification_catches_inspection_and_mutations() {
        assert!(is_read_only_command("ls -la && git -C /tmp status"));
        assert!(is_read_only_command("rg foo src/ | head -n 20"));
        assert!(is_read_only_command(
            "cat a.json 2>/dev/null | jq '.items | length'"
        ));
        assert!(is_read_only_command("sed -n '1,20p' a.txt"));
        assert!(is_read_only_command("find src -name '*.rs'"));

        assert!(!is_read_only_command("echo hi > out.txt"));
        assert!(!is_read_only_command("sed -i '' 's/a/b/' a.txt"));
        assert!(!is_read_only_command("find . -name '*.tmp' -delete"));
        assert!(!is_read_only_command("git commit -m 'x'"));
        assert!(!is_read_only_command("python3 make_report.py"));
        assert!(!is_read_only_command("echo $(touch pwn)"));
        assert!(!is_read_only_command("ls | tee out.log"));
    }
}
