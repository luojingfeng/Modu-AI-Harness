//! Discovery of skills and project instructions.
//!
//! The `SKILL.md` format is shared with other agent tools so existing assets
//! can be reused as-is. The **locations** are modu's own first, with the
//! borrowed conventions kept behind them for compatibility:
//!
//! | location | role |
//! |---|---|
//! | `<cwd>/.modu/skills/*/SKILL.md` | project skills |
//! | `<cwd>/.claude/skills/*/SKILL.md` | project skills (compatibility) |
//! | `<cwd>/.agents/skills/*/SKILL.md` | project skills (alternate convention) |
//! | `~/.modu/skills/*/SKILL.md` | user-global skills |
//! | `~/.claude/skills/*/SKILL.md` | user-global skills (compatibility) |
//! | `MODU.md` (walk up the tree) | project instructions |
//! | `CLAUDE.md` (walk up the tree) | project instructions (compatibility) |
//! | `~/.modu/MODU.md` | global instructions |
//! | `~/.claude/CLAUDE.md` | global instructions (compatibility) |
//!
//! Order is priority: **project before global**, and within one directory
//! **modu's own name before the borrowed one**; first-in wins on a collision.
//!
//! Compatibility is a fallback, never a peer. Reading a file named after
//! another product is not free: its words go into every request, and an
//! incidental mention there becomes the agent's account of what it is.
//!
//! All of this is read once at session start and frozen into the system
//! prompt — mutating it at runtime would invalidate the whole prefix cache,
//! which is what we avoid.

use std::path::{Path, PathBuf};

use modu_core::{Skill, Skills, parse_skill};

/// Scan skill directories. Return order is priority.
pub fn discover(cwd: &Path) -> Skills {
    let global: Vec<PathBuf> = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| vec![h.join(".modu/skills"), h.join(".claude/skills")])
        .unwrap_or_default();
    discover_with(cwd, &global)
}

/// Same as [`discover`], but the global skills directories are injectable.
///
/// This extra entry point exists so tests can isolate skills already
/// installed on the machine — otherwise the result depends on how many
/// skills the developer machine has.
///
/// A **list**, not one path: a user with skills in both modu's home directory
/// and the compatibility one must not silently lose half of them the day they
/// add the first skill to the new location.
pub fn discover_with(cwd: &Path, global_skills: &[PathBuf]) -> Skills {
    let mut found: Vec<Skill> = Vec::new();

    // Near to far: skills closer to the working directory are more
    // specific; first-in wins on name collision.
    for dir in skill_search_dirs(cwd) {
        found.extend(scan_dir(&dir));
    }
    for dir in global_skills {
        found.extend(scan_dir(dir));
    }

    Skills::new(found)
}

/// Skill-directory search paths, **near to far**.
///
/// Same as `CLAUDE.md`, walk up: a repo's skill dir often lives at the
/// repo root while the working directory is a subdirectory. Stop at the
/// git root — further up is no longer this project.
fn skill_search_dirs(cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut cur = Some(cwd);
    // Fallback depth cap: without a git root, do not walk to the filesystem root.
    let mut depth = 0;
    while let Some(dir) = cur {
        // modu's own directory first: first-in wins on a name collision, so a
        // project part-way through moving its skills gets its own copy rather
        // than the one it is migrating away from.
        out.push(dir.join(".modu/skills"));
        out.push(dir.join(".claude/skills"));
        out.push(dir.join(".agents/skills"));
        if dir.join(".git").exists() || depth >= 10 {
            break;
        }
        depth += 1;
        cur = dir.parent();
    }
    out
}

/// Scan a skill directory for every `<name>/SKILL.md`.
///
/// Unreadable or unparseable files are **silently skipped**: one broken
/// skill must not prevent the whole session from starting, and a user
/// can hardly map a startup error to a single file.
fn scan_dir(dir: &Path) -> Vec<Skill> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path().join("SKILL.md");
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Some(skill) = parse_skill(&text, path) {
            out.push(skill);
        }
    }
    out
}

/// Names modu looks for as project instructions, **most specific first**.
///
/// `MODU.md` is this agent's own; lowercase `modu.md` is also accepted on
/// case-sensitive filesystems. `CLAUDE.md` is kept only so a project that
/// already has one keeps working — but reading a file named after another
/// product is not harmless. The file's own words enter **every** request, so a
/// stray mention in it becomes the agent's self-description. Measured: one line
/// naming `~/.claude/skills/` was the only thing in an 11 KB system prompt that
/// made the model introduce itself as another product's agent.
const PROJECT_FILES: [&str; 3] = ["MODU.md", "modu.md", "CLAUDE.md"];

/// Collect project instruction files, ordered **far to near**.
///
/// Walking up is required: a project's instructions often live at the
/// repo root while the session working directory is a subdirectory.
/// Stop at the git root — further up is no longer this project.
pub fn project_instruction_files(cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut cur = Some(cwd);
    while let Some(dir) = cur {
        dirs.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            break;
        }
        cur = dir.parent();
    }

    // Far to near: instructions closer to the working directory are more
    // specific; emitting them last makes them override earlier ones.
    let mut out = Vec::new();
    for dir in dirs.into_iter().rev() {
        // **One file per directory, not one per name.** Reading both would let
        // a stale `CLAUDE.md` override the `MODU.md` sitting beside it, which
        // is the exact opposite of "the project's own name wins".
        if let Some(f) = PROJECT_FILES
            .iter()
            .map(|name| dir.join(name))
            .find(|f| f.is_file())
        {
            out.push(f);
        }
    }
    out
}

/// Home-level instruction documents, most specific first.
fn global_instruction_files() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    [".modu/MODU.md", ".claude/CLAUDE.md"]
        .iter()
        .map(|p| home.join(p))
        .collect()
}

/// Total byte budget for project documents.
///
/// This content enters **every** request with the system prompt, so its
/// size is a fixed per-request cost. Without a cap, a bloated CLAUDE.md
/// quietly eats the window, and the symptoms look like "cache hit rate
/// mysteriously drops" plus "the model starts forgetting" — both hard
/// to attribute to one document. Default 32KB.
pub const DEFAULT_PROJECT_DOC_MAX_BYTES: usize = 32 * 1024;

/// Read and merge project instructions. Empty directory or no files → empty string.
pub fn load_project_instructions(cwd: &Path) -> String {
    // First existing wins, for the same reason as `PROJECT_FILES`: a home-level
    // document written for modu must not be diluted by — or overridden by — the
    // compatibility one it is meant to replace.
    let global = global_instruction_files().into_iter().find(|p| p.is_file());
    load_project_instructions_with(cwd, global.as_deref(), project_doc_budget())
}

/// Budget from the environment. `0` means **inject nothing** — a long
/// task that needs a minimal prefix can turn it off in one shot without
/// deleting files in the workspace.
fn project_doc_budget() -> usize {
    std::env::var("MODU_PROJECT_DOC_BYTES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_PROJECT_DOC_MAX_BYTES)
}

/// Same as [`load_project_instructions`], but the global doc path and
/// budget are injectable.
///
/// Both knobs exist so this is testable: the global doc comes from
/// `$HOME`, which is **process-global**; without injection, tests would
/// read the real `~/.claude/CLAUDE.md` on the machine running them —
/// "passes here, fails on another box". Same reason as [`discover_with`].
pub fn load_project_instructions_with(
    cwd: &Path,
    global_doc: Option<&Path>,
    max_bytes: usize,
) -> String {
    if max_bytes == 0 {
        return String::new();
    }

    let mut parts: Vec<String> = Vec::new();
    if let Some(global) = global_doc
        && let Ok(text) = read_capped(global, max_bytes)
    {
        parts.push(text);
    }
    for path in project_instruction_files(cwd) {
        if let Ok(text) = read_capped(&path, max_bytes) {
            parts.push(text);
        }
    }

    // Over budget: drop **from the front**. Instructions closer to the
    // working directory are more specific and are what the current task
    // actually needs; dropping the most generic global instruction is
    // more reasonable than dropping project rules.
    let mut total: usize = parts.iter().map(String::len).sum();
    let mut dropped = 0usize;
    while total > max_bytes && parts.len() > 1 {
        total -= parts.remove(0).len();
        dropped += 1;
    }

    let mut joined = parts.join("\n\n");
    if dropped > 0 {
        // Truncation must be **said**. Silently dropping instructions
        // makes "the model never saw a rule" completely invisible — and
        // that rule may be why something was violated, sending debug
        // all the way to "maybe the model is weak".
        joined = format!(
            "(project instructions exceeded the {max_bytes}-byte budget; dropped the most generic {dropped} document(s). \
             raise MODU_PROJECT_DOC_BYTES to load all of them; set it to 0 to disable entirely.)\n\n{joined}"
        );
    }
    modu_core::render_project_instructions(&joined)
}

/// Read a file, at most `limit` bytes.
///
/// **Not read-all-then-truncate**: a CLAUDE.md accidentally tens of MB
/// would eat tens of MB of RAM at startup, which is exactly what this
/// budget exists to prevent. Mid-read truncation may split a UTF-8
/// sequence; lossy conversion covers that — not worth failing the whole
/// session for a scrap of garbled text.
fn read_capped(path: &Path, limit: usize) -> std::io::Result<String> {
    use std::io::Read as _;
    let f = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    f.take(limit as u64).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Read instructions and resource context (frontmatter stripped).
pub fn load_skill_body(skill: &Skill) -> std::io::Result<String> {
    skill.load_instructions()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("modu-skills-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        let _ = std::fs::create_dir_all(&p);
        p
    }

    fn write_skill(root: &Path, dir: &str, name: &str, desc: &str) {
        let d = root.join(dir).join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {desc}\n---\n\n正文 {name}\n"),
        )
        .unwrap();
    }

    #[test]
    fn discovers_both_project_conventions() {
        let root = tmp("discover");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        write_skill(&root, ".claude/skills", "alpha", "A");
        write_skill(&root, ".agents/skills", "beta", "B");
        let s = discover_with(&root, &[]);
        assert!(s.get("alpha").is_some());
        assert!(s.get("beta").is_some());
    }

    #[test]
    fn modus_own_names_come_first_and_the_borrowed_ones_still_work() {
        // Two halves, and the second is why this is a test rather than a
        // preference: modu must prefer its own names, **and** must not break
        // the setups that predate them. Dropping compatibility outright would
        // take every installed skill with it.
        let root = tmp("precedence");
        std::fs::create_dir_all(root.join(".git")).unwrap();

        // Skills: same name in both directories → modu's copy wins.
        write_skill(&root, ".modu/skills", "shared", "modu 的");
        write_skill(&root, ".claude/skills", "shared", "别人的");
        write_skill(&root, ".claude/skills", "legacy-only", "只有旧的这里有");
        let s = discover_with(&root, &[]);
        assert_eq!(s.get("shared").unwrap().description, "modu 的");
        assert!(s.get("legacy-only").is_some(), "兼容目录必须继续被扫描");

        // Instructions: one file per directory, modu's name wins.
        std::fs::write(root.join("MODU.md"), "modu 的指令").unwrap();
        std::fs::write(root.join("CLAUDE.md"), "别人的指令").unwrap();
        let files = project_instruction_files(&root);
        assert_eq!(
            files,
            vec![root.join("MODU.md")],
            "同一目录里只读一个，且必须是 modu 自己那个"
        );

        // …and with only the borrowed name present, it is still read.
        std::fs::remove_file(root.join("MODU.md")).unwrap();
        assert_eq!(
            project_instruction_files(&root),
            vec![root.join("CLAUDE.md")]
        );
    }

    #[test]
    fn a_broken_skill_file_does_not_break_discovery() {
        // One broken file must not prevent the whole session from starting.
        let root = tmp("broken");
        write_skill(&root, ".claude/skills", "good", "ok");
        let bad = root.join(".claude/skills/bad");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("SKILL.md"), "没有 frontmatter").unwrap();

        let s = discover_with(&root, &[]);
        assert_eq!(s.len(), 1);
        assert!(s.get("good").is_some());
    }

    #[test]
    fn lowercase_modu_project_file_precedes_legacy_claude_file() {
        assert!(
            PROJECT_FILES.contains(&"modu.md"),
            "case-sensitive filesystems need the exact lowercase name"
        );
        let root = tmp("lowercase_modu_instructions");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("modu.md"), "Modu 项目指令").unwrap();
        std::fs::write(root.join("CLAUDE.md"), "旧兼容指令").unwrap();
        let files = project_instruction_files(&root);
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), "Modu 项目指令");
    }

    #[test]
    fn skills_are_found_in_an_ancestor_repository() {
        // This project's .agents/skills lives at the repo root, while the
        // working directory is a subdirectory.
        let root = tmp("ancestor");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        write_skill(&root, ".agents/skills", "far", "在仓库根");
        let deep = root.join("sub/project");
        std::fs::create_dir_all(&deep).unwrap();

        let s = discover_with(&deep, &[]);
        assert!(
            s.get("far").is_some(),
            "must find skills under the repo root"
        );
    }

    #[test]
    fn a_nearer_skill_shadows_one_further_up() {
        let root = tmp("shadow");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        write_skill(&root, ".agents/skills", "dup", "仓库根版");
        let inner = root.join("sub");
        write_skill(&inner, ".claude/skills", "dup", "子目录版");

        let s = discover_with(&inner, &[]);
        assert_eq!(s.len(), 1);
        assert_eq!(s.get("dup").unwrap().description, "子目录版");
    }

    #[test]
    fn the_upward_search_does_not_cross_the_repository_root() {
        let outer = tmp("cross");
        write_skill(&outer, ".agents/skills", "outside", "别人的项目");
        let repo = outer.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();

        assert!(discover_with(&repo, &[]).get("outside").is_none());
    }

    #[test]
    fn global_skills_are_lower_priority_than_project_ones() {
        let root = tmp("priority");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let global = tmp("priority-global");
        write_skill(&root, ".claude/skills", "dup", "项目版");
        write_skill(&global, "", "dup", "全局版");
        let s = discover_with(&root, std::slice::from_ref(&global));
        assert_eq!(s.len(), 1);
        assert_eq!(s.get("dup").unwrap().description, "项目版");
    }

    #[test]
    fn a_missing_skills_directory_is_not_an_error() {
        let root = tmp("missing");
        assert!(discover_with(&root, &[]).is_empty());
    }

    #[test]
    fn project_instructions_are_found_in_an_ancestor_directory() {
        // This project's CLAUDE.md lives at the repo root, while the
        // working directory is often a subdirectory — not walking up
        // would mean no project instructions.
        let root = tmp("walk");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("CLAUDE.md"), "根指令").unwrap();
        let deep = root.join("a/b/c");
        std::fs::create_dir_all(&deep).unwrap();

        let files = project_instruction_files(&deep);
        assert_eq!(files, vec![root.join("CLAUDE.md")]);
    }

    #[test]
    fn the_search_stops_at_the_repository_root() {
        // Crossing the git root would pull in unrelated projects' instructions.
        let outer = tmp("outer");
        std::fs::write(outer.join("CLAUDE.md"), "无关项目的指令").unwrap();
        let repo = outer.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join("CLAUDE.md"), "本项目的指令").unwrap();
        let deep = repo.join("src");
        std::fs::create_dir_all(&deep).unwrap();

        let files = project_instruction_files(&deep);
        assert_eq!(files, vec![repo.join("CLAUDE.md")]);
    }

    #[test]
    fn nested_instructions_are_ordered_far_to_near() {
        let root = tmp("nested");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("CLAUDE.md"), "外层").unwrap();
        let inner = root.join("sub");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join("CLAUDE.md"), "内层").unwrap();

        let files = project_instruction_files(&inner);
        assert_eq!(files, vec![root.join("CLAUDE.md"), inner.join("CLAUDE.md")]);
    }

    #[test]
    fn loading_a_skill_body_drops_the_frontmatter() {
        let root = tmp("body");
        write_skill(&root, ".claude/skills", "alpha", "A");
        let s = discover_with(&root, &[]);
        let body = load_skill_body(s.get("alpha").unwrap()).unwrap();
        assert!(body.contains("正文 alpha"));
        // Frontmatter is already parsed; seeing it again in the body is noise.
        assert!(!body.contains("description:"));
    }

    // ── project-document byte budget ──

    /// Build a repo: CLAUDE.md at the root, optionally another at the global path.
    fn repo_with_docs(tag: &str, root_doc: &str, global_doc: Option<&str>) -> (PathBuf, PathBuf) {
        let root = tmp(tag);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("CLAUDE.md"), root_doc).unwrap();

        let global_dir = tmp(&format!("{tag}-global"));
        std::fs::create_dir_all(&global_dir).unwrap();
        let global = global_dir.join("CLAUDE.md");
        if let Some(text) = global_doc {
            std::fs::write(&global, text).unwrap();
        }
        (root, global)
    }

    #[test]
    fn documents_within_budget_are_injected_whole_and_silently() {
        let (root, global) = repo_with_docs("budget-ok", "项目规则", Some("全局规则"));
        let out = load_project_instructions_with(&root, Some(&global), 4096);
        assert!(out.contains("全局规则"));
        assert!(out.contains("项目规则"));
        assert!(
            !out.contains("exceeded"),
            "truncation notice must not appear within budget: {out}"
        );
    }

    #[test]
    fn zero_budget_disables_injection_entirely() {
        // A long task that needs a minimal prefix can turn this off in
        // one shot without deleting workspace files.
        let (root, global) = repo_with_docs("budget-off", "项目规则", Some("全局规则"));
        assert_eq!(load_project_instructions_with(&root, Some(&global), 0), "");
    }

    #[test]
    fn a_missing_global_document_is_not_an_error() {
        // Most machines have no ~/.claude/CLAUDE.md; that is not exceptional.
        let (root, global) = repo_with_docs("budget-noglobal", "项目规则", None);
        let out = load_project_instructions_with(&root, Some(&global), 4096);
        assert!(out.contains("项目规则"));
    }

    #[test]
    fn over_budget_drops_the_most_generic_documents_first() {
        // Instructions closer to the working directory are more specific
        // and are what the current task actually needs. Dropping the most
        // generic global instruction is more reasonable than dropping
        // project rules.
        let (root, global) =
            repo_with_docs("budget-drop", &"项".repeat(200), Some(&"全".repeat(200)));
        let out = load_project_instructions_with(&root, Some(&global), 600);

        assert!(
            out.contains(&"项".repeat(200)),
            "the most specific project rules must remain"
        );
        assert!(
            !out.contains(&"全".repeat(200)),
            "the most generic global instruction should be dropped"
        );
    }

    #[test]
    fn dropping_documents_is_announced_not_silent() {
        // Silently dropping instructions makes "the model never saw a
        // rule" completely invisible — and that rule may be why something
        // was violated, sending debug all the way to "maybe the model is weak".
        let (root, global) =
            repo_with_docs("budget-loud", &"项".repeat(200), Some(&"全".repeat(200)));
        let out = load_project_instructions_with(&root, Some(&global), 600);

        assert!(
            out.contains("exceeded the 600-byte budget"),
            "must say by how much: {out}"
        );
        assert!(
            out.contains("dropped the most generic 1 document"),
            "must say how many were dropped: {out}"
        );
        assert!(
            out.contains("MODU_PROJECT_DOC_BYTES"),
            "must say how to tune: {out}"
        );
    }

    #[test]
    fn a_single_oversized_document_is_truncated_at_read_time() {
        // A CLAUDE.md accidentally tens of MB would eat tens of MB of RAM
        // at startup, which is exactly what this budget exists to prevent
        // — so the cap must apply at **read** time, not after reading all.
        let (root, global) = repo_with_docs("budget-huge", &"x".repeat(5_000_000), None);
        let out = load_project_instructions_with(&root, Some(&global), 4096);
        assert!(
            out.len() < 8192,
            "read body must not greatly exceed the budget, got {} bytes",
            out.len()
        );
    }

    #[test]
    fn a_truncated_document_does_not_break_utf8() {
        // The cut almost always lands mid multi-byte character. Not worth
        // failing the whole session for that.
        let (root, global) = repo_with_docs("budget-utf8", &"中".repeat(5000), None);
        let out = load_project_instructions_with(&root, Some(&global), 1001);
        // Heading comes from modu_core::render_project_instructions.
        assert!(
            out.contains("Project instructions"),
            "lossy conversion must still render: {out}"
        );
    }
}
