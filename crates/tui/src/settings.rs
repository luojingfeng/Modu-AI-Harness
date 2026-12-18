//! Client preferences that outlive a run.
//!
//! "Client", not "display": [`UiSettings::effort`] is sent to the model, so
//! this file is no longer purely cosmetic.
//!
//! # Why not `models.json`
//!
//! That file holds API keys. A display preference belongs neither in the same
//! document nor in the same backup, and a malformed one should not be able to
//! take the credentials down with it.
//!
//! The **write discipline is deliberately the same** as `ModelStore::save`
//! (`modu-cli`): write a temp file, rename it into place, restrict to 0600. A
//! half-written config is a worse failure than a missing one — a missing file
//! falls back to defaults, while a truncated one can parse into something
//! plausible and wrong.
//!
//! Every entry point takes the path rather than deriving it, so tests never
//! touch the real one. `modu-cli`'s skills loader learned that the hard way.

use std::fs;
use std::path::{Path, PathBuf};

use modu_protocol::Effort;
use serde::{Deserialize, Serialize};

/// Which parts of a turn the transcript shows.
///
/// The mode names: `compact` is the default view (every reply
/// kept, tool calls folded into one line per run), `expanded` is what Ctrl+O
/// shows (every call with its result). `minimal` is the 0.4.13 collapsed view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TranscriptMode {
    /// Prompts and every reply; consecutive tool calls fold into one line.
    ///
    /// `collapsed` is read as this: it was the 0.4.13 default, which says the
    /// user never chose it, so they get the new default rather than the old one.
    #[default]
    #[serde(alias = "collapsed")]
    Compact,
    /// Every tool call as its own item, with its result or diff.
    #[serde(alias = "verbose")]
    Expanded,
    /// Prompt, final reply and a one-line caption per finished turn.
    Minimal,
}

impl TranscriptMode {
    /// Only the prompt, the final reply and a caption survive a finished turn.
    pub fn is_minimal(self) -> bool {
        matches!(self, TranscriptMode::Minimal)
    }

    pub fn is_expanded(self) -> bool {
        matches!(self, TranscriptMode::Expanded)
    }

    pub fn label(self) -> &'static str {
        match self {
            TranscriptMode::Compact => "compact",
            TranscriptMode::Expanded => "expanded",
            TranscriptMode::Minimal => "minimal",
        }
    }

    /// Ctrl+O: in and out of the detailed view.
    pub fn toggled(self) -> Self {
        match self {
            TranscriptMode::Expanded => TranscriptMode::Compact,
            TranscriptMode::Compact | TranscriptMode::Minimal => TranscriptMode::Expanded,
        }
    }
}

/// How transcript items are drawn, independent of which ones are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewPrefs {
    /// Result lines under each call in the detailed view before `… +N lines`.
    pub tool_output_lines: usize,
    /// Diff lines drawn under an `Edit` / `Write` in the default view.
    pub diff_lines: usize,
    /// Grey band behind the user's prompt.
    pub user_band: bool,
    /// Local time at the right edge of prompts and replies.
    pub timestamps: bool,
    /// `✻ Worked for 30s · done 3:50 PM · ↓ 1.2k tokens` after each finished turn.
    pub turn_footer: bool,
    /// The 0.4.13 rounded frame around the transcript.
    pub frame: bool,
}

impl Default for ViewPrefs {
    fn default() -> Self {
        Self {
            tool_output_lines: 3,
            diff_lines: 20,
            user_band: true,
            timestamps: false,
            // 完成时间与用时是默认信息，不再作为可选项藏起来：用户需要
            // 每轮结束后直接看到何时完成、花了多久。
            turn_footer: true,
            frame: false,
        }
    }
}

/// The `transcript` entry of `ui.json`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TranscriptConfig {
    pub mode: TranscriptMode,
    #[serde(flatten)]
    pub view: ViewPrefs,
}

/// Accepts the 0.4.13 shape (`"transcript": "collapsed"`) and the object.
impl<'de> Deserialize<'de> for TranscriptConfig {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Full {
            #[serde(default)]
            mode: TranscriptMode,
            #[serde(flatten)]
            view: ViewPrefs,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Mode(TranscriptMode),
            Full(Full),
        }
        Ok(match Raw::deserialize(d)? {
            Raw::Mode(mode) => TranscriptConfig {
                mode,
                view: ViewPrefs::default(),
            },
            Raw::Full(f) => TranscriptConfig {
                mode: f.mode,
                view: f.view,
            },
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSettings {
    #[serde(default)]
    pub transcript: TranscriptConfig,
    /// The effort level the next session should be opened at, by name.
    ///
    /// Stored even though it reaches the *model*, not just the screen: it is
    /// still the client's preference for what to ask for, and re-picking it on
    /// every launch would make the setting feel temporary.
    ///
    /// A **name**, not the enum: the ladder lives in `modu-core`, whose
    /// manifest has no serde, so this is the same name-on-the-boundary shape
    /// the wire uses. It also fails better — a typo here leaves one field at
    /// its default instead of making the whole document undeserialisable and
    /// taking the transcript preference down with it.
    #[serde(default = "default_effort")]
    pub effort: String,
    /// 子代理配额偏好：`None` = 没设置过，用后端自己的默认值。
    ///
    /// 存 `Option` 而不是存一个具体数字：**"没设置过"和"设置成默认值"是两件事**，
    /// 后者会在后端换了默认值之后把它钉死在旧数上。
    #[serde(default, rename = "swarm_children_per_parent")]
    pub swarm_concurrency: Option<u32>,
    #[serde(skip)]
    pub swarm_total: Option<u32>,
    #[serde(default)]
    pub swarm_depth: Option<u32>,
    #[serde(default)]
    pub swarm_root_limit: Option<u32>,
    /// `/autocompact` 的那一档，存成字符串：`""` = 没设置过（用后端的默认值），
    /// `off`、`auto`、或一个 token 数（`500k`）。
    ///
    /// 存名字而不是枚举，理由与 [`UiSettings::effort`] 相同：枚举里带 `u64`，而这份
    /// 文件是手写的——一个拼错的后缀只该让这一个字段回默认，不该让整份文档读不进来。
    #[serde(default)]
    pub auto_compact: String,
    /// Selected built-in TUI colour palette (`night`, `tokyo-night`, `catppuccin`, `nord`, `daylight`).
    #[serde(default)]
    pub theme: String,
}

fn default_effort() -> String {
    Effort::default().as_str().to_string()
}

impl UiSettings {
    /// The stored level, falling back to the default if it is not one we know.
    pub fn effort_level(&self) -> modu_protocol::Effort {
        modu_protocol::Effort::parse(&self.effort).unwrap_or_default()
    }

    /// 存下的自动压缩上限。`None` = 没设置过。
    pub fn auto_compact_limit(&self) -> Option<modu_protocol::AutoCompactLimit> {
        use modu_protocol::AutoCompactLimit;
        match self.auto_compact.trim().to_ascii_lowercase().as_str() {
            "" => None,
            "off" => Some(AutoCompactLimit::Off),
            "auto" => Some(AutoCompactLimit::Auto),
            value => crate::pane::parse_tokens(value).map(AutoCompactLimit::Tokens),
        }
    }

    /// 反过来：把上限写成那个字符串（空串表示没设置过）。
    pub fn auto_compact_field(limit: Option<modu_protocol::AutoCompactLimit>) -> String {
        use modu_protocol::AutoCompactLimit;
        match limit {
            None => String::new(),
            Some(AutoCompactLimit::Off) => "off".to_string(),
            Some(AutoCompactLimit::Auto) => "auto".to_string(),
            Some(AutoCompactLimit::Tokens(n)) => format!("{n}"),
        }
    }
}

impl UiSettings {
    /// `~/.modu/ui.json`, or `None` when there is no home directory.
    pub fn default_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        Some(PathBuf::from(home).join(".modu").join("ui.json"))
    }

    /// Read settings, falling back to defaults.
    ///
    /// A missing or unreadable file is **not** an error: the user has never
    /// configured anything, or the file is theirs to delete. Refusing to start
    /// the TUI over a display preference would be the wrong trade.
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Write settings atomically.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        fs::rename(&tmp, path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path under the system temp dir, unique per test.
    fn scratch(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("modu-ui-{}-{tag}", std::process::id()))
    }

    #[test]
    fn the_default_is_the_compact_view() {
        // Stated as a test because it is the product decision: a fresh install
        // keeps replies and folds tool calls.
        assert_eq!(
            UiSettings::default().transcript.mode,
            TranscriptMode::Compact
        );
        let v = ViewPrefs::default();
        assert!(v.user_band && !v.timestamps && v.turn_footer && !v.frame);
        assert_eq!((v.tool_output_lines, v.diff_lines), (3, 20));
    }

    #[test]
    fn auto_compact_is_stored_as_a_name_and_survives_a_typo() {
        // `""` = 没设置过；三档各存一个字符串，读回来还是同一档。
        assert_eq!(UiSettings::default().auto_compact_limit(), None);
        for (field, limit, written) in [
            ("off", modu_protocol::AutoCompactLimit::Off, "off"),
            ("auto", modu_protocol::AutoCompactLimit::Auto, "auto"),
            (
                "500K",
                modu_protocol::AutoCompactLimit::Tokens(500_000),
                "500000",
            ),
            (
                "1,500,000",
                modu_protocol::AutoCompactLimit::Tokens(1_500_000),
                "1500000",
            ),
        ] {
            let settings = UiSettings {
                auto_compact: field.into(),
                ..Default::default()
            };
            assert_eq!(settings.auto_compact_limit(), Some(limit), "{field}");
            // 写回文件时统一成裸数字：这只是一种写法，读回来仍是同一档。
            assert_eq!(
                UiSettings::auto_compact_field(Some(limit)),
                written,
                "{field}"
            );
        }
        assert_eq!(UiSettings::auto_compact_field(None), "");
        // 拼错只让这一个字段回默认（`None`），不连累别的偏好。
        let broken = UiSettings {
            auto_compact: "500 bananas".into(),
            effort: "high".into(),
            ..Default::default()
        };
        assert_eq!(broken.auto_compact_limit(), None);
        assert_eq!(broken.effort_level(), modu_protocol::Effort::High);
    }

    #[test]
    fn a_json_file_without_auto_compact_still_loads() {
        // 老文件里没有这个键：不许因此整份读不进来（那会把 effort 一起丢掉）。
        let dir = scratch("no-auto-compact");
        fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("ui.json");
        fs::write(&path, r#"{"transcript":"minimal","effort":"max"}"#).expect("write");
        let s = UiSettings::load(&path);
        assert_eq!(s.auto_compact_limit(), None);
        assert_eq!(s.transcript.mode, TranscriptMode::Minimal);
        assert_eq!(s.effort_level(), modu_protocol::Effort::Max);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_0_4_13_values_still_load() {
        let dir = scratch("legacy");
        fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("ui.json");
        for (raw, want) in [
            ("collapsed", TranscriptMode::Compact),
            ("verbose", TranscriptMode::Expanded),
            ("minimal", TranscriptMode::Minimal),
        ] {
            fs::write(
                &path,
                format!(r#"{{"transcript":"{raw}","effort":"high"}}"#),
            )
            .expect("write");
            let s = UiSettings::load(&path);
            assert_eq!(s.transcript.mode, want, "{raw}");
            assert_eq!(s.transcript.view, ViewPrefs::default());
            assert_eq!(s.effort, "high", "the rest of the file survives");
        }
        // A partial object keeps defaults for what it leaves out.
        fs::write(
            &path,
            r#"{"transcript":{"mode":"expanded","timestamps":true}}"#,
        )
        .expect("write");
        let s = UiSettings::load(&path);
        assert_eq!(s.transcript.mode, TranscriptMode::Expanded);
        assert!(s.transcript.view.timestamps);
        assert!(s.transcript.view.user_band);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn settings_round_trip() {
        let dir = scratch("roundtrip");
        let path = dir.join("ui.json");
        let s = UiSettings {
            transcript: TranscriptConfig {
                mode: TranscriptMode::Expanded,
                view: ViewPrefs {
                    timestamps: true,
                    diff_lines: 40,
                    ..ViewPrefs::default()
                },
            },
            ..Default::default()
        };
        s.save(&path).expect("save");

        assert_eq!(UiSettings::load(&path).transcript, s.transcript);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_file_is_the_default_not_an_error() {
        let path = scratch("missing").join("ui.json");
        assert_eq!(UiSettings::load(&path), UiSettings::default());
    }

    #[test]
    fn a_corrupt_file_falls_back_instead_of_failing_to_start() {
        let dir = scratch("corrupt");
        fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("ui.json");
        fs::write(&path, "{ this is not json").expect("write");
        assert_eq!(UiSettings::load(&path), UiSettings::default());

        // A valid document with an unknown value must not be trusted either:
        // it would otherwise select a view mode that does not exist.
        fs::write(&path, r#"{"transcript":"sideways"}"#).expect("write");
        assert_eq!(UiSettings::load(&path), UiSettings::default());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn saving_is_atomic_and_leaves_no_temp_file() {
        // The rename is what makes a crash mid-write survivable; a leftover
        // `.tmp` would mean the rename never happened.
        let dir = scratch("atomic");
        let path = dir.join("ui.json");
        UiSettings::default().save(&path).expect("save");
        assert!(path.exists());
        assert!(!path.with_extension("json.tmp").exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private() {
        // It lives next to the credentials and follows the same rule, so a
        // future field cannot leak by default.
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("mode");
        let path = dir.join("ui.json");
        UiSettings::default().save(&path).expect("save");
        let mode = fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ctrl_o_flips_in_and_out_of_the_detailed_view() {
        assert_eq!(TranscriptMode::Compact.toggled(), TranscriptMode::Expanded);
        assert_eq!(TranscriptMode::Expanded.toggled(), TranscriptMode::Compact);
        assert_eq!(TranscriptMode::Minimal.toggled(), TranscriptMode::Expanded);
    }
}
