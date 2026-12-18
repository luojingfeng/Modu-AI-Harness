//! Lightweight cross-session project memory & topic-shift similarity
//! (a memory sidecar with zero external dependencies).
//!
//! - Memories live per canonical workspace under `~/.modu/memory/<fnv1a>.jsonl` (`0600`).
//! - Recall uses bilingual-friendly word + character-bigram Jaccard/TF scoring.
//! - Recalled snippets are meant to be injected ephemerally on user turns (never
//!   mutating the frozen L0 system prompt, keeping KV prompt caches warm).
//! - [`topic_similarity_for_session`] feeds [`modu_core::Session::decide`] so
//!   `CompactionTrigger::TopicShift` actually fires on genuine topic pivots.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const MAX_RECORDS_PER_PROJECT: usize = 256;
const MAX_SNIPPET_CHARS: usize = 600;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryEntry {
    pub ts: u64,
    pub summary: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Workspace-scoped append-only JSONL memory store.
#[derive(Debug, Clone)]
pub struct MemoryStore {
    path: PathBuf,
}

impl MemoryStore {
    pub fn for_workspace(cwd: &Path) -> Option<Self> {
        let home = std::env::var_os("HOME")?;
        let canon = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let hash = modu_core::prompt::fnv1a(canon.to_string_lossy().as_bytes());
        let path = PathBuf::from(home)
            .join(".modu")
            .join("memory")
            .join(format!("{hash:016x}.jsonl"));
        Some(Self { path })
    }

    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load_all(&self) -> Vec<MemoryEntry> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| serde_json::from_str::<MemoryEntry>(line).ok())
            .collect()
    }

    /// Record a concise cross-session memory note (deduplicated against recent
    /// identical summaries and capped at [`MAX_RECORDS_PER_PROJECT`]).
    pub fn record(&self, summary: &str, tags: Vec<String>) -> std::io::Result<bool> {
        let trimmed = summary.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let clipped: String = trimmed.chars().take(MAX_SNIPPET_CHARS).collect();
        let mut entries = self.load_all();
        if entries.iter().rev().take(8).any(|e| e.summary == clipped) {
            return Ok(false);
        }
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        entries.push(MemoryEntry {
            ts,
            summary: clipped,
            tags,
        });
        if entries.len() > MAX_RECORDS_PER_PROJECT {
            let drop_n = entries.len() - MAX_RECORDS_PER_PROJECT;
            entries.drain(..drop_n);
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut buf = String::new();
        for entry in &entries {
            if let Ok(line) = serde_json::to_string(entry) {
                buf.push_str(&line);
                buf.push('\n');
            }
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        file.write_all(buf.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(true)
    }

    /// Recall up to `limit` memories relevant to `query` above `min_score`.
    pub fn recall(&self, query: &str, limit: usize, min_score: f64) -> Vec<MemoryEntry> {
        if limit == 0 || query.trim().is_empty() {
            return Vec::new();
        }
        let q_tokens = shingles(query);
        if q_tokens.is_empty() {
            return Vec::new();
        }
        let mut scored: Vec<(f64, MemoryEntry)> = self
            .load_all()
            .into_iter()
            .filter_map(|entry| {
                let mut text = entry.summary.clone();
                if !entry.tags.is_empty() {
                    text.push(' ');
                    text.push_str(&entry.tags.join(" "));
                }
                let score = jaccard_overlap(&q_tokens, &shingles(&text));
                (score >= min_score).then_some((score, entry))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.1.ts.cmp(&a.1.ts))
        });
        scored.into_iter().take(limit).map(|(_, e)| e).collect()
    }
}

/// Compute topic similarity in `[0.0, 1.0]` between the latest user message and
/// the recent prior user turns in `session`.
///
/// Returns `None` when there are fewer than 3 user turns or either side is too
/// short (e.g. "ok" / "continue") so short acknowledgements never trigger
/// spurious `TopicShift` compactions.
pub fn topic_similarity_for_session(session: &modu_core::Session) -> Option<f64> {
    let mut user_texts: Vec<String> = Vec::new();
    for turn in session.history().iter() {
        if turn.role() == modu_core::Role::User {
            let text: String = turn
                .blocks()
                .iter()
                .filter_map(|b| match b {
                    modu_core::Block::Text(t) => Some(t.as_ref()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let trimmed = text.trim();
            if !trimmed.is_empty() && !trimmed.starts_with(modu_core::GOAL_INTERNAL_PREFIX) {
                user_texts.push(trimmed.to_string());
            }
        }
    }
    if user_texts.len() < 3 {
        return None;
    }
    let current = user_texts.last()?;
    if current.chars().count() < 24 {
        return None;
    }
    let prior_start = user_texts.len().saturating_sub(5);
    let prior_end = user_texts.len() - 1;
    let prior = user_texts[prior_start..prior_end].join("\n");
    if prior.chars().count() < 24 {
        return None;
    }
    let a = shingles(&prior);
    let b = shingles(current);
    if a.is_empty() || b.is_empty() {
        return None;
    }
    Some(jaccard_overlap(&a, &b))
}

/// Bilingual-friendly token + character-bigram shingle set (works for both
/// Latin identifiers/words and CJK characters without requiring a tokenizer).
fn shingles(text: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    let lower = text.to_lowercase();
    for word in lower.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if word.chars().count() >= 2 {
            set.insert(word.to_string());
        }
    }
    let cjk: Vec<char> = lower
        .chars()
        .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
        .collect();
    for pair in cjk.windows(2) {
        let mut s = String::with_capacity(8);
        s.push(pair[0]);
        s.push(pair[1]);
        set.insert(s);
    }
    set
}

fn jaccard_overlap(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    if union == 0.0 { 0.0 } else { inter / union }
}

/// Best-effort sleep prevention while streaming (macOS `caffeinate -i -w <pid>`).
///
/// Automatically released when dropped so idle sessions never hold a power lock.
pub struct SleepGuard {
    #[cfg(target_os = "macos")]
    child: Option<std::process::Child>,
}

impl SleepGuard {
    pub fn acquire() -> Self {
        #[cfg(target_os = "macos")]
        {
            let disabled = std::env::var("MODU_PREVENT_SLEEP").is_ok_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "off"
                )
            });
            if disabled || !Path::new("/usr/bin/caffeinate").is_file() {
                return Self { child: None };
            }
            let pid = std::process::id().to_string();
            let child = std::process::Command::new("/usr/bin/caffeinate")
                .args(["-i", "-w", &pid])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok();
            Self { child }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self {}
        }
    }
}

impl Drop for SleepGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_records_dedupes_and_recalls() {
        let dir = std::env::temp_dir().join(format!("modu-mem-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = MemoryStore::at(dir.join("proj.jsonl"));
        assert!(
            store
                .record(
                    "Always use pnpm instead of npm in this monorepo",
                    vec!["tooling".into()]
                )
                .unwrap()
        );
        assert!(
            !store
                .record(
                    "Always use pnpm instead of npm in this monorepo",
                    vec!["tooling".into()]
                )
                .unwrap()
        );
        assert!(
            store
                .record(
                    "PostgreSQL migrations live under db/migrations",
                    vec!["db".into()]
                )
                .unwrap()
        );

        let hits = store.recall("add dependency with pnpm in monorepo", 3, 0.05);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].summary.contains("pnpm"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn topic_similarity_distinguishes_same_vs_shifted_topic() {
        let mut s = modu_core::Session::new(200_000);
        s.push(modu_core::Turn::user(
            "Implement PostgreSQL migration runner for database schema tables",
        ));
        s.push(modu_core::Turn::user(
            "Check PostgreSQL database schema migration rollback safety",
        ));
        s.push(modu_core::Turn::user(
            "Update CSS flexbox grid animations for landing page hero banner",
        ));
        let sim = topic_similarity_for_session(&s).unwrap();
        assert!(sim < 0.2, "shifted topic should score low, got {sim}");
    }
}
