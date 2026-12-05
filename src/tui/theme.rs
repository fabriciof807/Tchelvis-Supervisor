use ratatui::style::Color;
use serde::Deserialize;
use std::fs;
use std::path::Path;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeName {
    #[default]
    Default,
    Kanagawa,
    Gruvbox,
    Custom,
}

impl ThemeName {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Kanagawa => "kanagawa",
            Self::Gruvbox => "gruvbox",
            Self::Custom => "custom",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Kanagawa => "Kanagawa",
            Self::Gruvbox => "Gruvbox",
            Self::Custom => "Custom",
        }
    }

    pub fn next_builtin(&self) -> Self {
        match self {
            Self::Default => Self::Kanagawa,
            Self::Kanagawa => Self::Gruvbox,
            Self::Gruvbox | Self::Custom => Self::Default,
        }
    }
}

impl FromStr for ThemeName {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "default" | "slate" | "tokyo" => Ok(Self::Default),
            "kanagawa" => Ok(Self::Kanagawa),
            "gruvbox" => Ok(Self::Gruvbox),
            "custom" => Ok(Self::Custom),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub name: ThemeName,
    pub bg: Color,
    pub surface: Color,
    pub text: Color,
    pub muted: Color,
    pub border: Color,
    pub border_focus: Color,
    pub accent: Color,
    pub accent_fg: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
    pub info: Color,
    pub selection_bg: Color,
    pub selection_fg: Color,
}

impl Default for Theme {
    fn default() -> Self {
        Self::builtin(ThemeName::Default)
    }
}

impl Theme {
    pub fn builtin(name: ThemeName) -> Self {
        match name {
            ThemeName::Default | ThemeName::Custom => Self {
                name: ThemeName::Default,
                bg: Color::Reset,
                surface: Color::Rgb(24, 28, 36),
                text: Color::Rgb(220, 224, 232),
                muted: Color::Rgb(128, 136, 152),
                border: Color::Rgb(68, 76, 92),
                border_focus: Color::Cyan,
                accent: Color::Cyan,
                accent_fg: Color::Black,
                success: Color::Green,
                warning: Color::Yellow,
                danger: Color::Red,
                info: Color::Blue,
                selection_bg: Color::Rgb(42, 60, 82),
                selection_fg: Color::White,
            },
            ThemeName::Kanagawa => Self {
                name: ThemeName::Kanagawa,
                bg: Color::Rgb(31, 31, 40),              // sumiInk1
                surface: Color::Rgb(42, 42, 55),         // sumiInk2
                text: Color::Rgb(220, 215, 186),         // fujiWhite
                muted: Color::Rgb(114, 113, 105),        // fujiGray
                border: Color::Rgb(84, 84, 109),         // sumiInk4
                border_focus: Color::Rgb(126, 156, 216), // crystalBlue
                accent: Color::Rgb(126, 156, 216),
                accent_fg: Color::Rgb(22, 22, 29),
                success: Color::Rgb(152, 187, 108), // springGreen
                warning: Color::Rgb(230, 195, 132), // carpYellow
                danger: Color::Rgb(228, 104, 118),  // waveRed
                info: Color::Rgb(127, 180, 202),    // springBlue
                selection_bg: Color::Rgb(45, 79, 103), // waveBlue2
                selection_fg: Color::Rgb(220, 215, 186),
            },
            ThemeName::Gruvbox => Self {
                name: ThemeName::Gruvbox,
                bg: Color::Rgb(29, 32, 33),             // bg0_h
                surface: Color::Rgb(40, 40, 40),        // bg0
                text: Color::Rgb(235, 219, 178),        // fg
                muted: Color::Rgb(146, 131, 116),       // gray
                border: Color::Rgb(80, 73, 69),         // bg2
                border_focus: Color::Rgb(250, 189, 47), // yellow
                accent: Color::Rgb(254, 128, 25),       // orange
                accent_fg: Color::Rgb(29, 32, 33),
                success: Color::Rgb(184, 187, 38),    // green
                warning: Color::Rgb(250, 189, 47),    // yellow
                danger: Color::Rgb(251, 73, 52),      // red
                info: Color::Rgb(131, 165, 152),      // aqua
                selection_bg: Color::Rgb(60, 56, 54), // bg1
                selection_fg: Color::Rgb(251, 241, 199),
            },
        }
    }

    pub fn load(configured: Option<&str>, custom_toml: Option<&Path>) -> Self {
        let base_name = configured
            .and_then(|s| ThemeName::from_str(s).ok())
            .unwrap_or(ThemeName::Default);
        let mut theme = Self::builtin(base_name);

        let Some(path) = custom_toml else {
            return theme;
        };
        let Ok(raw) = fs::read_to_string(path) else {
            return theme;
        };
        let Ok(overrides) = toml::from_str::<CustomThemeToml>(&raw) else {
            return theme;
        };

        if let Some(base) = overrides.base.as_deref() {
            if let Ok(name) = ThemeName::from_str(base) {
                theme = Self::builtin(name);
            }
        }

        let mut applied = false;
        applied |= apply_hex(&mut theme.bg, overrides.bg.as_deref());
        applied |= apply_hex(&mut theme.surface, overrides.surface.as_deref());
        applied |= apply_hex(&mut theme.text, overrides.text.as_deref());
        applied |= apply_hex(&mut theme.muted, overrides.muted.as_deref());
        applied |= apply_hex(&mut theme.border, overrides.border.as_deref());
        applied |= apply_hex(&mut theme.border_focus, overrides.border_focus.as_deref());
        applied |= apply_hex(&mut theme.accent, overrides.accent.as_deref());
        applied |= apply_hex(&mut theme.accent_fg, overrides.accent_fg.as_deref());
        applied |= apply_hex(&mut theme.success, overrides.success.as_deref());
        applied |= apply_hex(&mut theme.warning, overrides.warning.as_deref());
        applied |= apply_hex(&mut theme.danger, overrides.danger.as_deref());
        applied |= apply_hex(&mut theme.info, overrides.info.as_deref());
        applied |= apply_hex(&mut theme.selection_bg, overrides.selection_bg.as_deref());
        applied |= apply_hex(&mut theme.selection_fg, overrides.selection_fg.as_deref());

        if applied {
            theme.name = ThemeName::Custom;
        }
        theme
    }
}

#[derive(Debug, Default, Deserialize)]
struct CustomThemeToml {
    base: Option<String>,
    bg: Option<String>,
    surface: Option<String>,
    text: Option<String>,
    muted: Option<String>,
    border: Option<String>,
    border_focus: Option<String>,
    accent: Option<String>,
    accent_fg: Option<String>,
    success: Option<String>,
    warning: Option<String>,
    danger: Option<String>,
    info: Option<String>,
    selection_bg: Option<String>,
    selection_fg: Option<String>,
}

fn parse_hex_color(raw: &str) -> Option<Color> {
    let hex = raw.trim().strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(Color::Rgb(r, g, b))
}

fn apply_hex(slot: &mut Color, raw: Option<&str>) -> bool {
    if let Some(color) = raw.and_then(parse_hex_color) {
        *slot = color;
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_themes_and_cycle_work() {
        assert_eq!(ThemeName::Default.next_builtin(), ThemeName::Kanagawa);
        assert_eq!(ThemeName::Kanagawa.next_builtin(), ThemeName::Gruvbox);
        assert_eq!(ThemeName::Gruvbox.next_builtin(), ThemeName::Default);

        let k = Theme::load(Some("kanagawa"), None);
        assert_eq!(k.name, ThemeName::Kanagawa);
        let g = Theme::load(Some("gruvbox"), None);
        assert_eq!(g.name, ThemeName::Gruvbox);
        let fallback = Theme::load(Some("unknown"), None);
        assert_eq!(fallback.name, ThemeName::Default);
    }

    #[test]
    fn custom_toml_overrides_colors_and_ignores_invalid_hex() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("theme.toml");
        fs::write(
            &path,
            "base = \"gruvbox\"\naccent = \"#123456\"\nborder_focus = \"not-hex\"\n",
        )
        .unwrap();

        let loaded = Theme::load(None, Some(&path));
        assert_eq!(loaded.name, ThemeName::Custom);
        assert_eq!(loaded.accent, Color::Rgb(0x12, 0x34, 0x56));
        assert_eq!(loaded.border_focus, Color::Rgb(250, 189, 47));
    }
}
