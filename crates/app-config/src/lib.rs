use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Failed to parse TOML configuration: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("Failed to serialize TOML configuration: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub fn hex_to_rgb(hex: &str) -> Option<[u8; 3]> {
    let clean = hex.trim().strip_prefix('#').unwrap_or(hex.trim());
    if clean.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&clean[0..2], 16).ok()?;
    let g = u8::from_str_radix(&clean[2..4], 16).ok()?;
    let b = u8::from_str_radix(&clean[4..6], 16).ok()?;
    Some([r, g, b])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RendererBackend {
    #[serde(alias = "Glow", alias = "GLOW")]
    Glow,
    #[serde(alias = "Wgpu", alias = "WGPU")]
    Wgpu,
}

impl Default for RendererBackend {
    fn default() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::Wgpu
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self::Glow
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeId {
    SackDark,
    NordSlate,
    AmberCarbon,
    CatppuccinMocha,
}

impl Default for ThemeId {
    fn default() -> Self {
        Self::SackDark
    }
}

impl ThemeId {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SackDark => "sack-dark",
            Self::NordSlate => "nord-slate",
            Self::AmberCarbon => "amber-carbon",
            Self::CatppuccinMocha => "catppuccin-mocha",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::SackDark => "Sack Dark",
            Self::NordSlate => "Nord Slate",
            Self::AmberCarbon => "Amber Carbon",
            Self::CatppuccinMocha => "Catppuccin Mocha",
        }
    }

    pub fn all() -> &'static [ThemeId] {
        &[
            Self::SackDark,
            Self::NordSlate,
            Self::AmberCarbon,
            Self::CatppuccinMocha,
        ]
    }

    pub fn palette(&self) -> ThemePalette {
        match self {
            Self::SackDark => ThemePalette {
                terminal_bg: String::from("#111315"),
                sidebar_bg: String::from("#0D0F10"),
                border_color: String::from("#1F2326"),
                text_main: String::from("#E2E8F0"),
                text_muted: String::from("#64748B"),
                accent_color: String::from("#10B981"),
                ansi_colors: [
                    String::from("#1E2227"), // 0: Black
                    String::from("#EF4444"), // 1: Red
                    String::from("#10B981"), // 2: Green
                    String::from("#F59E0B"), // 3: Yellow
                    String::from("#3B82F6"), // 4: Blue
                    String::from("#A855F7"), // 5: Magenta
                    String::from("#06B6D4"), // 6: Cyan
                    String::from("#CBD5E1"), // 7: White
                    String::from("#64748B"), // 8: BrightBlack
                    String::from("#F87171"), // 9: BrightRed
                    String::from("#34D399"), // 10: BrightGreen
                    String::from("#FBBF24"), // 11: BrightYellow
                    String::from("#60A5FA"), // 12: BrightBlue
                    String::from("#C084FC"), // 13: BrightMagenta
                    String::from("#22D3EE"), // 14: BrightCyan
                    String::from("#F8FAFC"), // 15: BrightWhite
                ],
            },
            Self::NordSlate => ThemePalette {
                terminal_bg: String::from("#1E222A"),
                sidebar_bg: String::from("#181B20"),
                border_color: String::from("#282D37"),
                text_main: String::from("#D8DEE9"),
                text_muted: String::from("#616E85"),
                accent_color: String::from("#88C0D0"),
                ansi_colors: [
                    String::from("#2E3440"), // 0: Black
                    String::from("#BF616A"), // 1: Red
                    String::from("#A3BE8C"), // 2: Green
                    String::from("#EBCB8B"), // 3: Yellow
                    String::from("#81A1C1"), // 4: Blue
                    String::from("#B48EAD"), // 5: Magenta
                    String::from("#88C0D0"), // 6: Cyan
                    String::from("#E5E9F0"), // 7: White
                    String::from("#4C566A"), // 8: BrightBlack
                    String::from("#D08770"), // 9: BrightRed
                    String::from("#8FBCBB"), // 10: BrightGreen
                    String::from("#ECEFF4"), // 11: BrightYellow
                    String::from("#5E81AC"), // 12: BrightBlue
                    String::from("#B48EAD"), // 13: BrightMagenta
                    String::from("#88C0D0"), // 14: BrightCyan
                    String::from("#ECEFF4"), // 15: BrightWhite
                ],
            },
            Self::AmberCarbon => ThemePalette {
                terminal_bg: String::from("#14120E"),
                sidebar_bg: String::from("#0F0E0B"),
                border_color: String::from("#26211A"),
                text_main: String::from("#F5D6A0"),
                text_muted: String::from("#8C7756"),
                accent_color: String::from("#F59E0B"),
                ansi_colors: [
                    String::from("#1F1C18"), // 0: Black
                    String::from("#E05342"), // 1: Red
                    String::from("#84BD68"), // 2: Green
                    String::from("#F59E0B"), // 3: Yellow
                    String::from("#D97706"), // 4: Blue
                    String::from("#B45309"), // 5: Magenta
                    String::from("#FBBF24"), // 6: Cyan
                    String::from("#FDE68A"), // 7: White
                    String::from("#78654A"), // 8: BrightBlack
                    String::from("#F87171"), // 9: BrightRed
                    String::from("#A7F3D0"), // 10: BrightGreen
                    String::from("#FCD34D"), // 11: BrightYellow
                    String::from("#FBBF24"), // 12: BrightBlue
                    String::from("#F59E0B"), // 13: BrightMagenta
                    String::from("#FDE68A"), // 14: BrightCyan
                    String::from("#FFFBEB"), // 15: BrightWhite
                ],
            },
            Self::CatppuccinMocha => ThemePalette {
                terminal_bg: String::from("#181825"),
                sidebar_bg: String::from("#11111B"),
                border_color: String::from("#313244"),
                text_main: String::from("#CDD6F4"),
                text_muted: String::from("#6C7086"),
                accent_color: String::from("#CBA6F7"),
                ansi_colors: [
                    String::from("#45475A"), // 0: Black
                    String::from("#F38BA8"), // 1: Red
                    String::from("#A6E3A1"), // 2: Green
                    String::from("#F9E2AF"), // 3: Yellow
                    String::from("#89B4FA"), // 4: Blue
                    String::from("#F5C2E7"), // 5: Magenta
                    String::from("#94E2D5"), // 6: Cyan
                    String::from("#BAC2DE"), // 7: White
                    String::from("#585B70"), // 8: BrightBlack
                    String::from("#EBA0AC"), // 9: BrightRed
                    String::from("#A6E3A1"), // 10: BrightGreen
                    String::from("#FAB387"), // 11: BrightYellow
                    String::from("#74C7EC"), // 12: BrightBlue
                    String::from("#CBA6F7"), // 13: BrightMagenta
                    String::from("#89DCEB"), // 14: BrightCyan
                    String::from("#A6ADC8"), // 15: BrightWhite
                ],
            },
        }
    }
}

fn default_text_main() -> String {
    String::from("#E2E8F0")
}

fn default_text_muted() -> String {
    String::from("#64748B")
}

fn default_accent_color() -> String {
    String::from("#10B981")
}

fn default_ansi_colors() -> [String; 16] {
    ThemeId::SackDark.palette().ansi_colors
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThemePalette {
    pub terminal_bg: String,
    pub sidebar_bg: String,
    pub border_color: String,
    #[serde(default = "default_text_main")]
    pub text_main: String,
    #[serde(default = "default_text_muted")]
    pub text_muted: String,
    #[serde(default = "default_accent_color")]
    pub accent_color: String,
    #[serde(default = "default_ansi_colors")]
    pub ansi_colors: [String; 16],
}

impl Default for ThemePalette {
    fn default() -> Self {
        ThemeId::SackDark.palette()
    }
}

impl ThemePalette {
    pub fn terminal_bg_rgb(&self) -> [u8; 3] {
        hex_to_rgb(&self.terminal_bg).unwrap_or([0x11, 0x13, 0x15])
    }

    pub fn sidebar_bg_rgb(&self) -> [u8; 3] {
        hex_to_rgb(&self.sidebar_bg).unwrap_or([0x0D, 0x0F, 0x10])
    }

    pub fn border_color_rgb(&self) -> [u8; 3] {
        hex_to_rgb(&self.border_color).unwrap_or([0x1F, 0x23, 0x26])
    }

    pub fn text_main_rgb(&self) -> [u8; 3] {
        hex_to_rgb(&self.text_main).unwrap_or([0xE2, 0xE8, 0xF0])
    }

    pub fn text_muted_rgb(&self) -> [u8; 3] {
        hex_to_rgb(&self.text_muted).unwrap_or([0x64, 0x74, 0x8B])
    }

    pub fn accent_color_rgb(&self) -> [u8; 3] {
        hex_to_rgb(&self.accent_color).unwrap_or([0x10, 0xB9, 0x81])
    }

    pub fn ansi_rgb(&self, idx: usize) -> [u8; 3] {
        if idx < self.ansi_colors.len() {
            hex_to_rgb(&self.ansi_colors[idx]).unwrap_or([0xCB, 0xD5, 0xE1])
        } else {
            [0xCB, 0xD5, 0xE1]
        }
    }
}

pub const MIN_FONT_SIZE: f32 = 8.0;
pub const MAX_FONT_SIZE: f32 = 28.0;
pub const DEFAULT_FONT_SIZE: f32 = 13.0;
pub const FONT_SIZE_STEP: f32 = 1.0;

pub const MIN_SIDEBAR_WIDTH: f32 = 170.0;
pub const MAX_SIDEBAR_WIDTH: f32 = 460.0;
pub const DEFAULT_SIDEBAR_WIDTH: f32 = 240.0;

pub const MIN_GIT_PANEL_HEIGHT: f32 = 90.0;
pub const MAX_GIT_PANEL_HEIGHT: f32 = 320.0;
pub const DEFAULT_GIT_PANEL_HEIGHT: f32 = 120.0;

fn default_sidebar_width() -> f32 {
    DEFAULT_SIDEBAR_WIDTH
}

fn default_git_panel_height() -> f32 {
    DEFAULT_GIT_PANEL_HEIGHT
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppConfig {
    #[serde(default)]
    pub renderer: RendererBackend,
    #[serde(default)]
    pub theme_id: ThemeId,
    #[serde(default)]
    pub theme: ThemePalette,
    pub font_family: String,
    pub font_size: f32,
    pub default_shell: String,
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: f32,
    #[serde(default = "default_git_panel_height")]
    pub git_panel_height: f32,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            renderer: RendererBackend::default(),
            theme_id: ThemeId::SackDark,
            theme: ThemePalette::default(),
            font_family: String::from("JetBrains Mono"),
            font_size: 13.0,
            default_shell: Self::detect_default_shell(),
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            git_panel_height: DEFAULT_GIT_PANEL_HEIGHT,
        }
    }
}

impl AppConfig {
    pub fn detect_default_shell() -> String {
        if cfg!(target_os = "windows") {
            String::from("powershell.exe")
        } else if cfg!(target_os = "macos") {
            std::env::var("SHELL").unwrap_or_else(|_| String::from("/bin/zsh"))
        } else {
            std::env::var("SHELL").unwrap_or_else(|_| String::from("/bin/bash"))
        }
    }

    pub fn config_path() -> PathBuf {
        let local = PathBuf::from("config.toml");
        if local.exists() || PathBuf::from("Cargo.toml").exists() {
            return local;
        }

        #[cfg(windows)]
        {
            if let Some(appdata) = std::env::var_os("APPDATA") {
                let dir = PathBuf::from(appdata).join("sack-terminal");
                return dir.join("config.toml");
            }
        }

        #[cfg(not(windows))]
        {
            if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
                return PathBuf::from(xdg).join("sack-terminal").join("config.toml");
            }
            if let Some(home) = std::env::var_os("HOME") {
                return PathBuf::from(home)
                    .join(".config")
                    .join("sack-terminal")
                    .join("config.toml");
            }
        }

        local
    }

    pub fn load_or_default() -> Self {
        let path = Self::config_path();
        if path.exists() {
            if let Ok(content) = std::fs::read_to_string(&path) {
                if let Ok(cfg) = Self::from_toml_str(&content) {
                    return cfg;
                }
            }
        }
        Self::default()
    }

    pub fn save(&self) -> Result<(), ConfigError> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let toml_str = self.to_toml_string()?;
        std::fs::write(&path, toml_str)?;
        Ok(())
    }

    pub fn set_theme(&mut self, theme_id: ThemeId) -> Result<(), ConfigError> {
        self.theme_id = theme_id;
        self.theme = theme_id.palette();
        self.save()
    }

    pub fn clamp_font_size(size: f32) -> f32 {
        size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
    }

    pub fn clamp_sidebar_width(width: f32) -> f32 {
        width.clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH)
    }

    pub fn clamp_git_panel_height(height: f32) -> f32 {
        height.clamp(MIN_GIT_PANEL_HEIGHT, MAX_GIT_PANEL_HEIGHT)
    }

    pub fn set_sidebar_width(&mut self, width: f32) -> Result<(), ConfigError> {
        self.sidebar_width = Self::clamp_sidebar_width(width);
        self.save()
    }

    pub fn set_git_panel_height(&mut self, height: f32) -> Result<(), ConfigError> {
        self.git_panel_height = Self::clamp_git_panel_height(height);
        self.save()
    }

    pub fn increase_font_size(&mut self) -> bool {
        let next = Self::clamp_font_size((self.font_size + FONT_SIZE_STEP).round());
        if (next - self.font_size).abs() > f32::EPSILON {
            self.font_size = next;
            let _ = self.save();
            true
        } else {
            false
        }
    }

    pub fn decrease_font_size(&mut self) -> bool {
        let next = Self::clamp_font_size((self.font_size - FONT_SIZE_STEP).round());
        if (next - self.font_size).abs() > f32::EPSILON {
            self.font_size = next;
            let _ = self.save();
            true
        } else {
            false
        }
    }

    pub fn reset_font_size(&mut self) -> bool {
        if (self.font_size - DEFAULT_FONT_SIZE).abs() > f32::EPSILON {
            self.font_size = DEFAULT_FONT_SIZE;
            let _ = self.save();
            true
        } else {
            false
        }
    }

    pub fn adjust_font_size(&mut self, delta: f32) -> bool {
        let next = Self::clamp_font_size(self.font_size + delta);
        if (next - self.font_size).abs() > 0.05 {
            self.font_size = next;
            let _ = self.save();
            true
        } else {
            false
        }
    }

    pub fn from_toml_str(raw: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(raw)?)
    }

    pub fn to_toml_string(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_theme_palette_defaults_and_hex() {
        let palette = ThemeId::SackDark.palette();
        assert_eq!(palette.terminal_bg, "#111315");
        assert_eq!(palette.terminal_bg_rgb(), [0x11, 0x13, 0x15]);
        assert_eq!(palette.sidebar_bg_rgb(), [0x0D, 0x0F, 0x10]);
        assert_eq!(palette.border_color_rgb(), [0x1F, 0x23, 0x26]);
    }

    #[test]
    fn test_theme_serialization_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
        let mut config = AppConfig::default();
        config.theme_id = ThemeId::NordSlate;
        config.theme = ThemeId::NordSlate.palette();
        let toml_str = config.to_toml_string()?;
        let parsed = AppConfig::from_toml_str(&toml_str)?;
        assert_eq!(parsed.theme_id, ThemeId::NordSlate);
        assert_eq!(parsed.theme.terminal_bg, "#1E222A");
        Ok(())
    }

    #[test]
    fn test_all_themes_have_valid_rgb() {
        for theme in ThemeId::all() {
            let p = theme.palette();
            assert!(hex_to_rgb(&p.terminal_bg).is_some());
            assert!(hex_to_rgb(&p.sidebar_bg).is_some());
            assert!(hex_to_rgb(&p.border_color).is_some());
            assert!(hex_to_rgb(&p.text_main).is_some());
            assert!(hex_to_rgb(&p.text_muted).is_some());
            assert!(hex_to_rgb(&p.accent_color).is_some());
            for c in &p.ansi_colors {
                assert!(hex_to_rgb(c).is_some());
            }
        }
    }

    #[test]
    fn test_font_size_adjustment_and_clamping() {
        let mut config = AppConfig::default();
        assert_eq!(config.font_size, DEFAULT_FONT_SIZE);

        config.increase_font_size();
        assert_eq!(config.font_size, 14.0);

        config.decrease_font_size();
        assert_eq!(config.font_size, 13.0);

        config.adjust_font_size(20.0);
        assert_eq!(config.font_size, MAX_FONT_SIZE);

        config.adjust_font_size(-30.0);
        assert_eq!(config.font_size, MIN_FONT_SIZE);

        config.reset_font_size();
        assert_eq!(config.font_size, DEFAULT_FONT_SIZE);
    }
}
