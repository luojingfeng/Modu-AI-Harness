use serde::{Deserialize, Serialize};
use std::{fs, io, path::PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    Light,
    Dark,
    #[default]
    System,
}

impl Appearance {
    pub fn next(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Light => "浅色",
            Self::Dark => "深色",
            Self::System => "跟随系统",
        }
    }

    pub fn is_dark(self, system_dark: bool) -> bool {
        match self {
            Self::Light => false,
            Self::Dark => true,
            Self::System => system_dark,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendShortcut {
    Enter,
    #[default]
    ModifiedEnter,
}

impl SendShortcut {
    pub fn should_send(self, secondary: bool, shift: bool) -> bool {
        !shift && secondary == (self == Self::ModifiedEnter)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Enter => "Enter 发送",
            Self::ModifiedEnter if cfg!(target_os = "macos") => "⌘+Enter 发送",
            Self::ModifiedEnter => "Ctrl+Enter 发送",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::Enter => "Enter 发送 · Shift+Enter 换行",
            Self::ModifiedEnter if cfg!(target_os = "macos") => "⌘+Enter 发送 · Enter 换行",
            Self::ModifiedEnter => "Ctrl+Enter 发送 · Enter 换行",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub removed_history: std::collections::BTreeSet<String>,
    pub removed_projects: std::collections::BTreeSet<String>,
    /// Builtin presets hidden in this app. Saved profiles are never listed here.
    #[serde(default)]
    pub hidden_models: std::collections::BTreeSet<String>,
    /// Display names chosen in the sidebar, keyed by harness history id.
    #[serde(default)]
    pub session_titles: std::collections::BTreeMap<String, String>,
    pub appearance: Appearance,
    pub reduce_motion: bool,
    pub send_shortcut: SendShortcut,
    pub workspace: Option<String>,
    #[serde(default = "default_font_size")]
    pub font_size: u8,
    #[serde(default = "default_code_size")]
    pub code_font_size: u8,
    pub background: Background,
    #[serde(default = "default_effort")]
    pub effort: String,
    /// Left sidebar width in logical pixels. Dragging the divider writes this.
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: f32,
}

pub const SIDEBAR_WIDTH_DEFAULT: f32 = 248.;
pub const SIDEBAR_WIDTH_MIN: f32 = 200.;
pub const SIDEBAR_WIDTH_MAX: f32 = 420.;
/// Main column keeps at least this much width while the divider is dragged.
const SIDEBAR_MAIN_RESERVE: f32 = 480.;

/// Pointer x is the sidebar width: the sidebar starts at the window's left edge.
/// The result stays inside 200–420 and leaves the main column its reserve.
pub fn clamped_sidebar_width(pointer_x: f32, viewport_width: f32) -> f32 {
    let room = if viewport_width.is_finite() {
        viewport_width - SIDEBAR_MAIN_RESERVE
    } else {
        SIDEBAR_WIDTH_MAX
    };
    let max = room.clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX);
    let pointer_x = if pointer_x.is_finite() {
        pointer_x
    } else {
        SIDEBAR_WIDTH_DEFAULT
    };
    pointer_x.clamp(SIDEBAR_WIDTH_MIN, max)
}

fn default_font_size() -> u8 {
    14
}
fn default_code_size() -> u8 {
    13
}
fn default_effort() -> String {
    "high".into()
}
fn default_sidebar_width() -> f32 {
    SIDEBAR_WIDTH_DEFAULT
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            removed_history: Default::default(),
            removed_projects: Default::default(),
            hidden_models: Default::default(),
            session_titles: Default::default(),
            appearance: Appearance::default(),
            reduce_motion: false,
            send_shortcut: SendShortcut::default(),
            workspace: None,
            font_size: 14,
            code_font_size: 13,
            background: Background::default(),
            effort: default_effort(),
            sidebar_width: default_sidebar_width(),
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Background {
    #[default]
    Neutral,
    Slate,
    Warm,
    Contrast,
}

impl Background {
    pub const ALL: [Self; 4] = [Self::Neutral, Self::Slate, Self::Warm, Self::Contrast];
    pub fn label(self) -> &'static str {
        match self {
            Self::Neutral => "经典灰",
            Self::Slate => "冷灰蓝",
            Self::Warm => "暖纸色",
            Self::Contrast => "高对比",
        }
    }
    pub fn colors(self, dark: bool) -> (u32, u32, u32) {
        let palette = self.palette(dark);
        (palette.canvas, palette.sidebar, palette.surface)
    }

    /// One luminance ladder for every page. `signal` is the only chromatic accent.
    pub fn palette(self, dark: bool) -> Palette {
        let signal = if dark { 0x7170ff } else { 0x5e6ad2 };
        let signal_hover = if dark { 0x828fff } else { 0x6e74e0 };
        let (
            canvas,
            sidebar,
            surface,
            elevated,
            hairline,
            ink,
            muted_ink,
            selected,
            primary,
            primary_ink,
            primary_hover,
            primary_active,
        ) = match (self, dark) {
            (Self::Neutral, true) => (
                0x0c0c0e, 0x141416, 0x1b1b1e, 0x222226, 0x303036, 0xf4f4f5, 0x8d8d96, 0x26262e,
                0xe8e8ec, 0x0c0c0e, 0xf5f5f7, 0xd4d4da,
            ),
            (Self::Neutral, false) => (
                0xf6f6f7, 0xeeeeef, 0xfbfbfb, 0xffffff, 0xe4e4e7, 0x18181b, 0x61616a, 0xe8e8ef,
                0x18181b, 0xf7f7f8, 0x2a2a30, 0x101014,
            ),
            (Self::Slate, true) => (
                0x0b0d12, 0x12151c, 0x181c25, 0x1e232e, 0x2c3342, 0xf3f5f8, 0x8b93a3, 0x22283a,
                0xe6e8ee, 0x0b0d12, 0xf4f5f8, 0xd4d7e0,
            ),
            (Self::Slate, false) => (
                0xf4f6f9, 0xe6ebf2, 0xfbfcfd, 0xffffff, 0xdfe4ec, 0x1b1e26, 0x5c6573, 0xe4e7f8,
                0x1b1e26, 0xf7f8fa, 0x2a2e38, 0x101218,
            ),
            (Self::Warm, true) => (
                0x110f0d, 0x191714, 0x211e1a, 0x29251f, 0x3a342c, 0xf6f3ee, 0xa3988c, 0x2c261e,
                0xefe8df, 0x110f0d, 0xf8f4ee, 0xddd4c8,
            ),
            (Self::Warm, false) => (
                0xf7f4f0, 0xefebe6, 0xfbf9f6, 0xfffdfa, 0xe6e0d8, 0x211c17, 0x6e675f, 0xe9e3da,
                0x211c17, 0xfbf8f4, 0x332c25, 0x16130f,
            ),
            (Self::Contrast, true) => (
                0x000000, 0x0c0c0c, 0x161616, 0x202020, 0x333333, 0xffffff, 0xa3a3a3, 0x1a1a1a,
                0xf2f2f2, 0x000000, 0xffffff, 0xd6d6d6,
            ),
            (Self::Contrast, false) => (
                0xf4f4f4, 0xe8e8e8, 0xfafafa, 0xffffff, 0xd0d0d0, 0x0a0a0a, 0x525252, 0xe0e0e0,
                0x0a0a0a, 0xf7f7f7, 0x242424, 0x000000,
            ),
        };
        Palette {
            canvas,
            sidebar,
            surface,
            elevated,
            hairline,
            ink,
            muted_ink,
            selected,
            signal,
            signal_hover,
            primary,
            primary_ink,
            primary_hover,
            primary_active,
        }
    }
}

/// Surfaces step by luminance. Primary actions invert the canvas; `signal` is reserved
/// for focus, selection marks, and links.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub canvas: u32,
    pub sidebar: u32,
    pub surface: u32,
    pub elevated: u32,
    pub hairline: u32,
    pub ink: u32,
    pub muted_ink: u32,
    pub selected: u32,
    pub signal: u32,
    pub signal_hover: u32,
    pub primary: u32,
    pub primary_ink: u32,
    pub primary_hover: u32,
    pub primary_active: u32,
}

impl Preferences {
    pub fn normalize(&mut self) {
        self.font_size = self.font_size.clamp(12, 22);
        self.code_font_size = self.code_font_size.clamp(11, 20);
        self.effort = modu_protocol::Effort::parse(&self.effort)
            .map(|effort| effort.as_str().to_owned())
            .unwrap_or_else(default_effort);
        if !self.sidebar_width.is_finite() {
            self.sidebar_width = SIDEBAR_WIDTH_DEFAULT;
        }
        self.sidebar_width = self
            .sidebar_width
            .clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX);
    }
    pub fn path() -> Option<PathBuf> {
        directories::ProjectDirs::from("com", "jflquant", "Modu")
            .map(|p| p.config_dir().join("desktop.json"))
    }

    pub fn load() -> Self {
        let mut preferences: Self = Self::path()
            .and_then(|p| fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        preferences.normalize();
        preferences
    }

    pub fn save(&self) -> io::Result<()> {
        let path = Self::path().ok_or_else(|| io::Error::other("找不到配置目录"))?;
        fs::create_dir_all(path.parent().unwrap())?;
        // 仅保存界面偏好，不含凭据、项目内容或对话。
        fs::write(path, serde_json::to_vec_pretty(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_shortcut_defaults_round_trips_and_preserves_shift_newlines() {
        let legacy: Preferences = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.send_shortcut, SendShortcut::ModifiedEnter);
        assert!(!legacy.send_shortcut.should_send(false, false));
        assert!(legacy.send_shortcut.should_send(true, false));
        for mode in [SendShortcut::Enter, SendShortcut::ModifiedEnter] {
            let p = Preferences {
                send_shortcut: mode,
                ..Default::default()
            };
            let restored: Preferences =
                serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
            assert_eq!(restored.send_shortcut, mode);
            assert!(!mode.should_send(false, true));
            assert!(!mode.should_send(true, true));
        }
        assert!(SendShortcut::Enter.should_send(false, false));
        assert!(!SendShortcut::Enter.should_send(true, false));
        assert_eq!(SendShortcut::Enter.hint(), "Enter 发送 · Shift+Enter 换行");
    }

    #[test]
    fn removed_records_survive_reload_and_can_be_restored_without_file_operations() {
        let mut p = Preferences::default();
        p.removed_history.insert("log-1".into());
        p.removed_projects.insert("/project".into());
        let mut restored: Preferences =
            serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
        assert!(restored.removed_history.contains("log-1"));
        assert!(restored.removed_projects.remove("/project"));
        assert!(restored.removed_history.remove("log-1"));
        let legacy: Preferences = serde_json::from_str("{}").unwrap();
        assert!(legacy.removed_history.is_empty() && legacy.removed_projects.is_empty());
        assert!(legacy.hidden_models.is_empty());
    }

    #[test]
    fn old_preferences_gain_readable_defaults_and_values_are_bounded() {
        let mut p: Preferences = serde_json::from_str("{\"appearance\":\"dark\"}").unwrap();
        assert_eq!(p.font_size, 14);
        assert_eq!(p.code_font_size, 13);
        assert_eq!(p.effort, "high");
        assert_eq!(p.sidebar_width, SIDEBAR_WIDTH_DEFAULT);
        p.sidebar_width = f32::NAN;
        p.normalize();
        assert_eq!(p.sidebar_width, SIDEBAR_WIDTH_DEFAULT);
        p.sidebar_width = 12.;
        p.normalize();
        assert_eq!(p.sidebar_width, SIDEBAR_WIDTH_MIN);
        p.sidebar_width = 900.;
        p.normalize();
        assert_eq!(p.sidebar_width, SIDEBAR_WIDTH_MAX);
        assert_eq!(clamped_sidebar_width(330., 1380.), 330.);
        assert_eq!(clamped_sidebar_width(12., 1380.), SIDEBAR_WIDTH_MIN);
        assert_eq!(clamped_sidebar_width(900., 1380.), SIDEBAR_WIDTH_MAX);
        assert_eq!(
            clamped_sidebar_width(f32::NAN, 1380.),
            SIDEBAR_WIDTH_DEFAULT
        );
        // A narrow window keeps the main column's reserve, so the sidebar stops at 200.
        assert_eq!(clamped_sidebar_width(400., 600.), SIDEBAR_WIDTH_MIN);
        // 800 - 480 = 320, which is inside the sidebar's own range.
        assert_eq!(clamped_sidebar_width(400., 800.), 320.);
        p.font_size = 255;
        p.code_font_size = 0;
        p.effort = "invalid".into();
        p.normalize();
        assert_eq!(p.font_size, 22);
        assert_eq!(p.code_font_size, 11);
        assert_eq!(p.effort, "high");
        p.effort = " X-HIGH ".into();
        p.normalize();
        assert_eq!(p.effort, "xhigh");
    }

    #[test]
    fn explicit_theme_overrides_system_and_round_trips() {
        assert!(!Appearance::Light.is_dark(true));
        assert!(Appearance::Dark.is_dark(false));
        assert!(Appearance::System.is_dark(true));
        assert!(!Appearance::System.is_dark(false));
        let value = Preferences {
            appearance: Appearance::Dark,
            ..Default::default()
        };
        let restored: Preferences =
            serde_json::from_str(&serde_json::to_string(&value).unwrap()).unwrap();
        assert_eq!(restored.appearance, Appearance::Dark);
    }

    #[test]
    fn palettes_step_by_luminance_and_share_one_signal() {
        for background in Background::ALL {
            let dark = background.palette(true);
            let light = background.palette(false);
            assert!(dark.canvas < dark.sidebar);
            assert!(dark.sidebar < dark.surface);
            assert!(dark.surface < dark.elevated);
            assert!(light.sidebar < light.canvas);
            assert!(light.canvas < light.surface);
            assert!(light.surface < light.elevated);
            assert_eq!(dark.signal, 0x7170ff);
            assert_eq!(light.signal, 0x5e6ad2);
            assert_ne!(dark.ink, dark.muted_ink);
            assert_eq!(
                background.colors(true),
                (dark.canvas, dark.sidebar, dark.surface)
            );
        }
    }
}
