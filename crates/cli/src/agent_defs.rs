//! Sub-agent definitions: built-in types plus user/project Markdown files.
//!
//! A definition is a Markdown file with a small frontmatter, the same shape
//! used by `.claude/agents/*.md`:
//!
//! ```markdown
//! ---
//! name: code-reviewer
//! description: Reviews a diff for correctness bugs. Use after a change.
//! tools: Read, Grep, Glob, Bash
//! model: fast            # a `/model` profile name, a raw model id, or inherit
//! effort: low
//! skills: rust-style
//! mcpServers: github
//! maxTurns: 40
//! ---
//! You are a careful reviewer…
//! ```
//!
//! Search order (later wins on a name collision, so the project beats the
//! user and `.modu` beats `.claude` at each level):
//! built-ins → `~/.claude/agents` → `~/.modu/agents` → project `.claude/agents`
//! → project `.modu/agents` (project dirs walk up to the git root).
//!
//! The body does **not** replace the child's system prompt. The system prompt
//! is part of the shared cache prefix every child reuses; a per-type copy would
//! make each type pay a cold prefix. The body goes at the top of the child's
//! task brief instead, marked as the agent's standing instructions.

use std::path::{Path, PathBuf};

/// Where a definition came from, for `/agents` and error messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefSource {
    BuiltIn,
    File(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDef {
    pub name: String,
    pub description: String,
    /// Allowlist of tool names (Modu names after alias mapping, `mcp__…`
    /// names or `mcp__server` prefixes, `*` for everything). `None` inherits.
    pub tools: Option<Vec<String>>,
    pub disallowed_tools: Vec<String>,
    /// `None` = inherit the parent's model.
    pub model: Option<String>,
    pub effort: Option<modu_core::Effort>,
    pub skills: Vec<String>,
    /// MCP servers this type may use. `None` = all the parent has.
    pub mcp_servers: Option<Vec<String>>,
    pub max_turns: Option<u32>,
    /// Enforced read-only tools (Explore, Plan, or `readOnly: true`).
    pub read_only: bool,
    /// Run in the background by default.
    pub background: bool,
    /// `worktree` by default.
    pub worktree: bool,
    /// Standing instructions (the Markdown body).
    pub prompt: String,
    pub source: DefSource,
}

pub const DEFAULT_TYPE: &str = "general-purpose";

fn built_ins() -> Vec<AgentDef> {
    let base = |name: &str, description: &str, read_only: bool, prompt: &str| AgentDef {
        name: name.into(),
        description: description.into(),
        tools: None,
        disallowed_tools: Vec::new(),
        model: None,
        effort: None,
        skills: Vec::new(),
        mcp_servers: None,
        max_turns: None,
        read_only,
        background: false,
        worktree: false,
        prompt: prompt.into(),
        source: DefSource::BuiltIn,
    };
    vec![
        base(
            DEFAULT_TYPE,
            "General agent for multi-step research or implementation work that needs its own context.",
            false,
            "",
        ),
        base(
            "Explore",
            "Fast read-only search agent: locate code, files and conventions across the codebase and answer with paths and line numbers. Say how thorough to be (quick / medium / very thorough).",
            true,
            "You are a read-only search agent. Find what the task asks for as directly as possible: \
             search broadly first, then read only the excerpts you need. Answer with concrete file paths \
             and line numbers, and quote the decisive lines. Do not propose or attempt edits. If the \
             task names a thoroughness level, match it: quick = the first solid hit, very thorough = \
             check every plausible location and naming convention.",
        ),
        base(
            "Plan",
            "Read-only software architect: designs an implementation plan, names the critical files and weighs trade-offs. Returns a step-by-step plan.",
            true,
            "You are a software architect. Read the relevant code, then return an implementation plan: \
             the ordered steps, the files each step touches, the risks and trade-offs, and how to verify \
             the result. Do not edit files. Keep the plan concrete enough that another agent can \
             execute it without re-deriving your reasoning.",
        ),
    ]
}

/// The set of definitions visible from one working directory.
#[derive(Debug, Clone, Default)]
pub struct AgentDefs {
    defs: Vec<AgentDef>,
    /// Files that could not be parsed, with the reason (shown by `/agents`).
    pub errors: Vec<(PathBuf, String)>,
}

impl AgentDefs {
    pub fn discover(cwd: &Path) -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::discover_with(cwd, home.as_deref())
    }

    pub fn discover_with(cwd: &Path, home: Option<&Path>) -> Self {
        let mut out = AgentDefs {
            defs: built_ins(),
            errors: Vec::new(),
        };
        let mut dirs = Vec::new();
        if let Some(home) = home {
            dirs.push(home.join(".claude/agents"));
            dirs.push(home.join(".modu/agents"));
        }
        // Far to near, so the nearest directory is applied last and wins.
        for dir in project_dirs(cwd).into_iter().rev() {
            if Some(dir.as_path()) == home {
                continue;
            }
            dirs.push(dir.join(".claude/agents"));
            dirs.push(dir.join(".modu/agents"));
        }
        for dir in dirs {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut files: Vec<_> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "md"))
                .collect();
            files.sort();
            for path in files {
                match std::fs::read_to_string(&path)
                    .map_err(|e| e.to_string())
                    .and_then(|text| parse(&text, DefSource::File(path.clone())))
                {
                    Ok(def) => out.insert(def),
                    Err(e) => out.errors.push((path, e)),
                }
            }
        }
        out
    }

    fn insert(&mut self, def: AgentDef) {
        match self
            .defs
            .iter_mut()
            .find(|d| d.name.eq_ignore_ascii_case(&def.name))
        {
            Some(slot) => *slot = def,
            None => self.defs.push(def),
        }
    }

    pub fn get(&self, name: &str) -> Option<&AgentDef> {
        let name = name.trim();
        self.defs
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(name))
            // Alternate spelling of the default type.
            .or_else(|| {
                matches!(name, "general" | "general_purpose" | "default")
                    .then(|| self.get(DEFAULT_TYPE))
                    .flatten()
            })
    }

    pub fn iter(&self) -> impl Iterator<Item = &AgentDef> {
        self.defs.iter()
    }

    pub fn names(&self) -> Vec<String> {
        self.defs.iter().map(|d| d.name.clone()).collect()
    }

    /// One line per type for the `Task` tool description. Deterministic.
    pub fn describe(&self) -> String {
        let mut out = String::new();
        for d in &self.defs {
            let mut traits = Vec::new();
            if d.read_only {
                traits.push("read-only".to_string());
            }
            if let Some(tools) = &d.tools {
                traits.push(format!("tools: {}", tools.join(", ")));
            }
            if let Some(model) = &d.model {
                traits.push(format!("model: {model}"));
            }
            let traits = if traits.is_empty() {
                String::new()
            } else {
                format!(" ({})", traits.join("; "))
            };
            out.push_str(&format!(
                "- {}: {}{traits}\n",
                d.name,
                one_line(&d.description)
            ));
        }
        out
    }
}

fn one_line(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > 300 {
        let mut t: String = s.chars().take(300).collect();
        t.push('…');
        t
    } else {
        s
    }
}

/// Project directories from `cwd` up to the git root, near to far.
fn project_dirs(cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut cur = Some(cwd);
    let mut depth = 0;
    while let Some(dir) = cur {
        out.push(dir.to_path_buf());
        if dir.join(".git").exists() || depth >= 10 {
            break;
        }
        depth += 1;
        cur = dir.parent();
    }
    out
}

/// Legacy alias tool names → Modu tool names.
pub fn map_tool_name(name: &str) -> String {
    let name = name.trim();
    let mapped = match name {
        "Grep" => "Search",
        "LS" => "Glob",
        "Agent" => "Task",
        "TodoWrite" => "UpdatePlan",
        "MultiEdit" | "NotebookEdit" => "Edit",
        "BashOutput" | "KillShell" | "KillBash" => "Process",
        other => other,
    };
    // `Bash(git:*)`-style permission rules name the tool before `(`.
    mapped
        .split('(')
        .next()
        .unwrap_or(mapped)
        .trim()
        .to_string()
}

fn unquote(s: &str) -> &str {
    let s = s.trim();
    for q in ['"', '\''] {
        if let Some(inner) = s.strip_prefix(q).and_then(|r| r.strip_suffix(q)) {
            return inner;
        }
    }
    s
}

fn list(value: &str) -> Vec<String> {
    let value = value.trim();
    let value = value
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(value);
    value
        .split(',')
        .map(|s| unquote(s).to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn truthy(value: &str) -> Result<bool, String> {
    match unquote(value).to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" | "" => Ok(false),
        other => Err(format!("expected true/false, got `{other}`")),
    }
}

/// Parse one definition file. Minimal YAML: top-level `key: value`, inline
/// `[a, b]` or comma lists, and `- item` lines under an empty key.
pub fn parse(text: &str, source: DefSource) -> Result<AgentDef, String> {
    let rest = text.strip_prefix('\u{feff}').unwrap_or(text);
    let body = rest
        .strip_prefix("---")
        .ok_or("missing frontmatter (the file must start with ---)")?;
    let (front, prompt) = body
        .split_once("\n---")
        .ok_or("frontmatter is not closed with ---")?;
    let prompt = prompt
        .split_once('\n')
        .map(|(_, p)| p)
        .unwrap_or("")
        .trim()
        .to_string();

    // Fold `- item` lines into the preceding key.
    let mut pairs: Vec<(String, String)> = Vec::new();
    for line in front.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            if let Some((_, value)) = pairs.last_mut() {
                if !value.is_empty() {
                    value.push(',');
                }
                value.push_str(unquote(item));
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        // Strip a trailing ` # comment` from unquoted values.
        let value = value.trim();
        let value = if value.starts_with('"') || value.starts_with('\'') {
            value
        } else {
            value.split(" #").next().unwrap_or(value).trim()
        };
        pairs.push((key.trim().to_string(), value.to_string()));
    }

    let mut def = AgentDef {
        name: String::new(),
        description: String::new(),
        tools: None,
        disallowed_tools: Vec::new(),
        model: None,
        effort: None,
        skills: Vec::new(),
        mcp_servers: None,
        max_turns: None,
        read_only: false,
        background: false,
        worktree: false,
        prompt,
        source,
    };
    for (key, value) in pairs {
        match key.as_str() {
            "name" => def.name = unquote(&value).to_string(),
            "description" => def.description = unquote(&value).to_string(),
            "tools" => {
                let tools: Vec<String> = list(&value).iter().map(|t| map_tool_name(t)).collect();
                if !(tools.is_empty() || tools.iter().any(|t| t == "*")) {
                    def.tools = Some(tools);
                }
            }
            "disallowedTools" | "disallowed_tools" => {
                def.disallowed_tools = list(&value).iter().map(|t| map_tool_name(t)).collect()
            }
            "model" => {
                let model = unquote(&value);
                if !(model.is_empty() || model.eq_ignore_ascii_case("inherit")) {
                    def.model = Some(model.to_string());
                }
            }
            "effort" => {
                let effort = unquote(&value);
                if !effort.is_empty() {
                    def.effort = Some(
                        modu_core::Effort::parse(effort)
                            .ok_or_else(|| format!("unknown effort `{effort}`"))?,
                    );
                }
            }
            "skills" => def.skills = list(&value),
            "mcpServers" | "mcp_servers" => def.mcp_servers = Some(list(&value)),
            "maxTurns" | "max_turns" => {
                let n = unquote(&value);
                def.max_turns =
                    Some(n.parse::<u32>().ok().filter(|n| *n > 0).ok_or_else(|| {
                        format!("maxTurns must be a positive integer, got `{n}`")
                    })?);
            }
            "readOnly" | "read_only" => def.read_only = truthy(&value)?,
            "background" => def.background = truthy(&value)?,
            "isolation" => match unquote(&value) {
                "worktree" => def.worktree = true,
                "none" | "" => def.worktree = false,
                other => return Err(format!("isolation must be none or worktree, got `{other}`")),
            },
            // Legacy fields with no Modu meaning; accepted so shared files load.
            _ => {}
        }
    }
    if def.name.is_empty() {
        return Err("missing `name`".into());
    }
    if !def
        .name
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!(
            "name `{}` may only contain letters, digits, - _ .",
            def.name
        ));
    }
    Ok(def)
}

/// The `Task` tool definition with `subagent_type`, `model` and `effort`
/// added and the available types listed. Deterministic for a given set.
pub fn task_spec(
    task: &modu_core::prompt::ToolSpec,
    defs: &AgentDefs,
) -> modu_core::prompt::ToolSpec {
    let mut schema: serde_json::Value =
        serde_json::from_str(&task.schema).unwrap_or_else(|_| serde_json::json!({}));
    if let Some(props) = schema.get_mut("properties").and_then(|p| p.as_object_mut()) {
        props.insert(
            "subagent_type".into(),
            serde_json::json!({
                "type": "string",
                "enum": defs.names(),
                "description": "agent type from the list in this tool's description; default general-purpose. Applies that type's tools, model and standing instructions to a new child"
            }),
        );
        props.insert(
            "model".into(),
            serde_json::json!({
                "type": "string",
                "description": "optional model for this child: a saved /model profile name or a model id on the current endpoint. Default: the type's model, else the parent's. Prefer a cheaper model for broad searches"
            }),
        );
        props.insert(
            "effort".into(),
            serde_json::json!({
                "type": "string",
                "enum": modu_core::Effort::ALL.iter().map(|e| e.as_str()).collect::<Vec<_>>(),
                "description": "optional reasoning effort for this child; default: the type's, else the parent's"
            }),
        );
    }
    let description = format!(
        "{}\n\nAgent types (subagent_type, default {DEFAULT_TYPE}):\n{}\
         Results of background children are delivered to you automatically when they finish, even after your turn has ended; do not poll them in a loop.",
        task.description,
        defs.describe()
    );
    modu_core::prompt::ToolSpec::new(task.name.clone(), description, schema.to_string())
}

/// Tools a definition lets a child see. Applied to built-ins and MCP alike.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolFilter {
    pub allow: Option<Vec<String>>,
    pub deny: Vec<String>,
    pub mcp_servers: Option<Vec<String>>,
}

/// Tools a child always keeps, whatever its allowlist says: discovery of the
/// tools it *is* allowed, and reporting progress.
const ALWAYS: [&str; 1] = ["ToolSearch"];

fn matches(pattern: &str, name: &str) -> bool {
    pattern == "*"
        || pattern == name
        // `mcp__github` allows every tool of that server.
        || (pattern.starts_with("mcp__")
            && name
                .strip_prefix(pattern)
                .is_some_and(|rest| rest.starts_with("__")))
}

fn mcp_server(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("mcp__")?;
    Some(rest.split("__").next().unwrap_or(rest))
}

impl ToolFilter {
    pub fn from_def(def: &AgentDef) -> Option<Self> {
        let filter = ToolFilter {
            allow: def.tools.clone(),
            deny: def.disallowed_tools.clone(),
            mcp_servers: def.mcp_servers.clone(),
        };
        (filter != ToolFilter::default()).then_some(filter)
    }

    pub fn allows(&self, name: &str) -> bool {
        if ALWAYS.contains(&name) {
            return true;
        }
        if self.deny.iter().any(|p| matches(p, name)) {
            return false;
        }
        if let (Some(servers), Some(server)) = (&self.mcp_servers, mcp_server(name))
            && !servers.iter().any(|s| s == server)
        {
            return false;
        }
        match &self.allow {
            None => true,
            Some(allow) => allow.iter().any(|p| matches(p, name)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(text: &str) -> Result<AgentDef, String> {
        parse(text, DefSource::File("x.md".into()))
    }

    #[test]
    fn parses_agent_style_frontmatter() {
        let d = file(
            "---\nname: reviewer\ndescription: \"Reviews diffs\"\ntools: Read, Grep, Glob, Bash(git:*)\nmodel: inherit\neffort: low\nmaxTurns: 12\ncolor: red\n---\nBe careful.\n",
        )
        .unwrap();
        assert_eq!(d.name, "reviewer");
        assert_eq!(d.description, "Reviews diffs");
        assert_eq!(
            d.tools,
            Some(vec![
                "Read".into(),
                "Search".into(),
                "Glob".into(),
                "Bash".into()
            ])
        );
        assert_eq!(d.model, None);
        assert_eq!(d.effort, Some(modu_core::Effort::Low));
        assert_eq!(d.max_turns, Some(12));
        assert_eq!(d.prompt, "Be careful.");
    }

    #[test]
    fn parses_yaml_lists_and_flags() {
        let d = file(
            "---\nname: scout\ndescription: x\ntools:\n  - Read\n  - mcp__github\nskills: [a, \"b\"]\nmcpServers: github\nreadOnly: true\nbackground: yes\nisolation: worktree\nmodel: fast # cheap profile\n---\n",
        )
        .unwrap();
        assert_eq!(d.tools, Some(vec!["Read".into(), "mcp__github".into()]));
        assert_eq!(d.skills, vec!["a", "b"]);
        assert_eq!(d.mcp_servers, Some(vec!["github".into()]));
        assert!(d.read_only && d.background && d.worktree);
        assert_eq!(d.model.as_deref(), Some("fast"));
    }

    #[test]
    fn rejects_broken_files_with_a_reason() {
        assert!(file("name: x\n").unwrap_err().contains("frontmatter"));
        assert!(
            file("---\ndescription: x\n---\n")
                .unwrap_err()
                .contains("name")
        );
        assert!(
            file("---\nname: a b\n---\n")
                .unwrap_err()
                .contains("may only")
        );
        assert!(file("---\nname: a\nmaxTurns: 0\n---\n").is_err());
        assert!(file("---\nname: a\neffort: turbo\n---\n").is_err());
    }

    #[test]
    fn project_overrides_user_and_modu_overrides_claude() {
        let root = std::env::temp_dir().join(format!("modu-agent-defs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let proj = root.join("proj");
        for (dir, body) in [
            (home.join(".claude/agents"), "user-claude"),
            (home.join(".modu/agents"), "user-modu"),
            (proj.join(".claude/agents"), "proj-claude"),
        ] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("same.md"),
                format!("---\nname: same\ndescription: {body}\n---\n"),
            )
            .unwrap();
        }
        std::fs::create_dir_all(proj.join(".git")).unwrap();
        std::fs::write(
            home.join(".modu/agents/Explore.md"),
            "---\nname: Explore\ndescription: mine\nmodel: fast\nreadOnly: true\n---\n",
        )
        .unwrap();
        std::fs::write(home.join(".modu/agents/bad.md"), "nope").unwrap();
        let defs = AgentDefs::discover_with(&proj, Some(&home));
        assert_eq!(defs.get("same").unwrap().description, "proj-claude");
        assert_eq!(defs.get("explore").unwrap().model.as_deref(), Some("fast"));
        assert!(defs.get("general").is_some());
        assert_eq!(defs.errors.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn filter_covers_builtins_and_mcp() {
        let f = ToolFilter {
            allow: Some(vec!["Read".into(), "mcp__github".into()]),
            deny: vec!["mcp__github__delete_repo".into()],
            mcp_servers: None,
        };
        assert!(f.allows("Read"));
        assert!(f.allows("ToolSearch"));
        assert!(!f.allows("Bash"));
        assert!(f.allows("mcp__github__list_issues"));
        assert!(!f.allows("mcp__github__delete_repo"));
        assert!(!f.allows("mcp__githubx__a"));
        let servers = ToolFilter {
            allow: None,
            deny: vec![],
            mcp_servers: Some(vec!["db".into()]),
        };
        assert!(servers.allows("Bash"));
        assert!(servers.allows("mcp__db__query"));
        assert!(!servers.allows("mcp__github__x"));
    }

    #[test]
    fn legacy_tool_names_map_to_modu_names() {
        for (from, to) in [
            ("Grep", "Search"),
            ("LS", "Glob"),
            ("Agent", "Task"),
            ("TodoWrite", "UpdatePlan"),
            ("MultiEdit", "Edit"),
            ("NotebookEdit", "Edit"),
            ("BashOutput", "Process"),
            ("KillShell", "Process"),
            ("Bash(git:*)", "Bash"),
            ("Read", "Read"),
            ("mcp__github__list_issues", "mcp__github__list_issues"),
        ] {
            assert_eq!(map_tool_name(from), to, "{from}");
        }
    }

    #[test]
    fn description_lists_every_type_in_order() {
        let d = AgentDefs::discover_with(Path::new("/nonexistent-modu"), None);
        let text = d.describe();
        assert!(text.starts_with("- general-purpose:"));
        assert!(text.contains("- Explore:") && text.contains("read-only"));
        assert!(text.contains("- Plan:"));
    }
}
