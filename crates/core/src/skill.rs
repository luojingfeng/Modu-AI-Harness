//! Skill and project-instruction parse and render.
//!
//! Format: `SKILL.md` frontmatter, so existing `.claude/skills` and `CLAUDE.md`
//! can be reused as-is:
//!
//! ```text
//! ---
//! name: brainstorming
//! description: Use when requirements are ambiguous ...
//! ---
//!
//! # Body
//! ```
//!
//! # Why only name and description go in the system prompt
//!
//! Skill bodies are often thousands of words. Stuffing them all into the system
//! prompt costs three ways: **re-send every request** (tokens and latency),
//! **eat the context window**, **break prefix cache** (any body change
//! invalidates everything). So we render a catalog; the body is read on demand
//! via a tool.
//!
//! The catalog must be **deterministically sorted**: change the order and the
//! prefix is no longer byte-identical, so the cache misses entirely.

use std::path::PathBuf;

/// One skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Path to `SKILL.md`, for loading the body on demand.
    pub path: PathBuf,
}

impl Skill {
    /// Load instructions with their actual resource location, shared by tool and slash callers.
    pub fn load_instructions(&self) -> std::io::Result<String> {
        let path = std::fs::canonicalize(&self.path)?;
        let text = std::fs::read_to_string(&path)?;
        let directory = path.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "skill has no parent directory",
            )
        })?;
        Ok(format!(
            "Skill file: {}\nSkill directory: {}\n\
             Resolve this skill's relative resource paths (scripts/, references/, assets/, and ../ links) against the skill directory above, not the task working directory. Use absolute paths when reading resources or running bundled scripts.\n\
             Shell commands still run in the task working directory. Resolve task inputs and outputs there; do not change cwd to the skill directory or write task outputs into the skill installation.\n\
             Follow the skill's platform-specific runtime discovery and host preprocessing receipts. A missing PATH entry alone does not prove a runtime is unavailable.\n\n{}",
            path.display(),
            directory.display(),
            strip_frontmatter(&text).trim()
        ))
    }
}

/// Parse `SKILL.md`.
///
/// Only top-level `key: value` in the frontmatter. No YAML dependency:
/// real skill files use this minimal form, and a full YAML parser would
/// grow the dep tree for unused capability.
pub fn parse_skill(text: &str, path: PathBuf) -> Option<Skill> {
    let rest = text.strip_prefix('\u{feff}').unwrap_or(text);
    let body = rest.strip_prefix("---")?;
    let (front, _) = body.split_once("\n---")?;

    let mut name = None;
    let mut description = None;
    for line in front.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = unquote(value.trim());
        match key.trim() {
            "name" => name = Some(value.to_string()),
            "description" => description = Some(value.to_string()),
            _ => {}
        }
    }

    let name = name.filter(|n| !n.is_empty())?;
    Some(Skill {
        name,
        // Missing description: keep the skill with an empty line rather than
        // dropping a usable skill entirely
        description: description.unwrap_or_default(),
        path,
    })
}

/// Strip matching quotes at both ends.
fn unquote(s: &str) -> &str {
    for q in ['"', '\''] {
        if let Some(inner) = s.strip_prefix(q).and_then(|r| r.strip_suffix(q)) {
            return inner;
        }
    }
    s
}

/// A set of skills.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Skills {
    skills: Vec<Skill>,
}

impl Skills {
    /// Build a skill set, sorted by name, with duplicates dropped.
    ///
    /// On collision, **first wins** — the caller passes "project then user-global",
    /// so a project skill shadows the global one.
    pub fn new(skills: impl IntoIterator<Item = Skill>) -> Self {
        let mut seen = std::collections::HashSet::new();
        let mut list: Vec<Skill> = skills
            .into_iter()
            .filter(|s| seen.insert(s.name.clone()))
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        Self { skills: list }
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Skill> {
        self.skills.iter()
    }

    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| s.name == name)
    }

    /// Render the block that goes into the system prompt.
    ///
    /// Empty string means no skills — then **must** add nothing, or an empty
    /// heading would sit in the system prompt and change prefix bytes for no reason.
    pub fn render(&self) -> String {
        if self.skills.is_empty() {
            return String::new();
        }
        let mut out = String::from(
            "\nAvailable skills (use the Skill tool to read the body when needed; do not guess from the name):\n",
        );
        for s in &self.skills {
            if s.description.is_empty() {
                out.push_str(&format!("- {}\n", s.name));
            } else {
                out.push_str(&format!("- {}: {}\n", s.name, s.description));
            }
        }
        out
    }

    /// Expand `/name` into the skill body.
    ///
    /// `None` means this is not a skill invocation; the caller treats it as ordinary input.
    pub fn expand_command(&self, input: &str) -> Option<String> {
        let rest = input.strip_prefix('/')?;
        let (word, tail) = match rest.split_once(char::is_whitespace) {
            Some((w, t)) => (w, t.trim()),
            None => (rest, ""),
        };
        let skill = self.get(word)?;
        let body = skill.load_instructions().unwrap_or_else(|error| {
            format!("Failed to load skill {}: {error}", skill.path.display())
        });
        if tail.is_empty() {
            Some(body)
        } else {
            Some(format!("{body}\n\nUser extra request: {tail}"))
        }
    }
}

/// Strip frontmatter; keep the body only.
fn strip_frontmatter(text: &str) -> &str {
    let rest = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(body) = rest.strip_prefix("---") else {
        return rest;
    };
    match body.split_once("\n---") {
        Some((_, after)) => after,
        None => rest,
    }
}

/// Render a project-instruction file (`CLAUDE.md`).
///
/// Separate from skills because it has no frontmatter and is not invocable —
/// it is a **every-turn** background constraint. So it enters every request's
/// prefix and becomes part of the cache.
pub fn render_project_instructions(text: &str) -> String {
    let t = text.trim();
    if t.is_empty() {
        return String::new();
    }
    format!("\n# Project instructions\n\n{t}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(name: &str, desc: &str) -> Skill {
        Skill {
            name: name.into(),
            description: desc.into(),
            path: PathBuf::from(format!("/skills/{name}/SKILL.md")),
        }
    }

    #[test]
    fn parses_a_typical_skill_file() {
        let text =
            "---\nname: brainstorming\ndescription: for exploring requirements\n---\n\n# Body\n";
        let s = parse_skill(text, PathBuf::from("/x/SKILL.md")).unwrap();
        assert_eq!(s.name, "brainstorming");
        assert_eq!(s.description, "for exploring requirements");
    }

    #[test]
    fn strips_quotes_and_a_leading_bom() {
        // BOM-prefixed files are common on Windows; ignoring it makes the whole frontmatter miss
        let text = "\u{feff}---\nname: \"a\"\ndescription: 'has spaces'\n---\n";
        let s = parse_skill(text, PathBuf::from("/x")).unwrap();
        assert_eq!(s.name, "a");
        assert_eq!(s.description, "has spaces");
    }

    #[test]
    fn a_missing_description_keeps_the_skill() {
        // A catalog line with no description is better than a usable skill vanishing
        let s = parse_skill("---\nname: solo\n---\n", PathBuf::from("/x")).unwrap();
        assert_eq!(s.name, "solo");
        assert!(s.description.is_empty());
    }

    #[test]
    fn files_without_a_name_are_rejected() {
        assert!(parse_skill("no frontmatter", PathBuf::from("/x")).is_none());
        assert!(parse_skill("---\ndescription: nameless\n---\n", PathBuf::from("/x")).is_none());
        assert!(parse_skill("---\nname: \"\"\n---\n", PathBuf::from("/x")).is_none());
    }

    #[test]
    fn the_list_is_sorted_so_the_prefix_stays_stable() {
        // Change the order and system-prompt bytes change; prefix cache misses entirely
        let a = Skills::new([skill("zeta", "z"), skill("alpha", "a")]);
        let b = Skills::new([skill("alpha", "a"), skill("zeta", "z")]);
        assert_eq!(a.render(), b.render());
        assert!(a.render().find("alpha").unwrap() < a.render().find("zeta").unwrap());
    }

    #[test]
    fn a_project_skill_shadows_a_global_one_of_the_same_name() {
        // Caller passes "project then user-global"; first wins
        let s = Skills::new([
            skill("build", "project copy"),
            skill("build", "global copy"),
        ]);
        assert_eq!(s.len(), 1);
        assert_eq!(s.get("build").unwrap().description, "project copy");
    }

    #[test]
    fn an_empty_skill_set_renders_nothing_at_all() {
        // An empty heading would change prefix bytes for no reason and needlessly miss the cache
        assert_eq!(Skills::default().render(), "");
    }

    #[test]
    fn rendering_includes_name_and_description_for_each() {
        let s = Skills::new([skill("a", "do A"), skill("b", "")]);
        let r = s.render();
        assert!(r.contains("- a: do A"));
        // A skill with no description still appears in the catalog
        assert!(r.contains("- b\n"));
    }

    #[test]
    fn expand_returns_none_for_ordinary_input() {
        let s = Skills::new([skill("a", "x")]);
        assert!(s.expand_command("ordinary input").is_none());
        assert!(s.expand_command("/no-such-skill").is_none());
    }

    #[test]
    fn slash_skill_preserves_its_resource_directory_and_extra_request() {
        let root = std::env::temp_dir().join(format!("modu-slash-skill-{}", std::process::id()));
        let directory = root.join("skill resources 算量");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("SKILL.md");
        std::fs::write(
            &path,
            "---\nname: cad\n---\nRun scripts/probe.sh and read references/rules.md.",
        )
        .unwrap();
        let skills =
            Skills::new([
                parse_skill(&std::fs::read_to_string(&path).unwrap(), path.clone()).unwrap(),
            ]);
        let expanded = skills
            .expand_command("/cad calculate this drawing")
            .unwrap();
        let canonical = directory.canonicalize().unwrap();
        assert!(
            expanded.contains(&format!("Skill directory: {}", canonical.display())),
            "{expanded}"
        );
        assert!(expanded.contains(&format!(
            "Skill file: {}",
            path.canonicalize().unwrap().display()
        )));
        assert!(expanded.contains("scripts/probe.sh"));
        assert!(expanded.contains("User extra request: calculate this drawing"));
        assert!(!expanded.contains("name: cad"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn strip_frontmatter_keeps_the_body_only() {
        assert_eq!(strip_frontmatter("---\nname: a\n---\nbody\n"), "\nbody\n");
        assert_eq!(strip_frontmatter("no frontmatter"), "no frontmatter");
    }

    #[test]
    fn project_instructions_are_wrapped_but_empty_ones_vanish() {
        assert_eq!(render_project_instructions("   "), "");
        let r = render_project_instructions("# Rules\n\n1. First rule\n");
        assert!(r.contains("Project instructions"));
        assert!(r.contains("1. First rule"));
    }
}
