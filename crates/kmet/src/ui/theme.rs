//! Semantic color palettes and built-in/custom theme resolution.

use ratatui::style::Color;

use crate::settings::ThemeSettings;

/// Semantic colors used by every widget. Widgets never hold raw RGB values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Palette {
    pub background: Color,
    pub text: Color,
    pub secondary: Color,
    pub muted: Color,
    pub accent: Color,
    pub cursor: Color,
    pub prompt_background: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
    pub info: Color,
    pub border: Color,
}

impl Palette {
    pub(crate) const DARK: Self = Self {
        background: Color::Rgb(30, 30, 30),
        text: Color::Rgb(212, 212, 212),
        secondary: Color::Rgb(133, 133, 133),
        muted: Color::Rgb(96, 96, 96),
        accent: Color::Rgb(217, 130, 54),
        cursor: Color::Rgb(217, 130, 54),
        prompt_background: Color::Rgb(56, 32, 13),
        success: Color::Rgb(143, 175, 131),
        warning: Color::Rgb(214, 182, 108),
        error: Color::Rgb(212, 119, 119),
        info: Color::Rgb(130, 159, 196),
        border: Color::Rgb(70, 70, 70),
    };

    pub(crate) const MIDNIGHT: Self = Self {
        background: Color::Rgb(18, 20, 30),
        text: Color::Rgb(223, 228, 238),
        secondary: Color::Rgb(150, 158, 176),
        muted: Color::Rgb(102, 110, 126),
        accent: Color::Rgb(129, 160, 255),
        cursor: Color::Rgb(129, 160, 255),
        prompt_background: Color::Rgb(30, 37, 64),
        success: Color::Rgb(143, 175, 131),
        warning: Color::Rgb(214, 182, 108),
        error: Color::Rgb(230, 126, 126),
        info: Color::Rgb(130, 159, 196),
        border: Color::Rgb(57, 64, 83),
    };

    pub(crate) const LIGHT: Self = Self {
        background: Color::Rgb(248, 246, 242),
        text: Color::Rgb(38, 40, 45),
        secondary: Color::Rgb(111, 116, 125),
        muted: Color::Rgb(145, 148, 154),
        accent: Color::Rgb(190, 82, 38),
        cursor: Color::Rgb(190, 82, 38),
        prompt_background: Color::Rgb(242, 228, 210),
        success: Color::Rgb(70, 120, 70),
        warning: Color::Rgb(160, 120, 30),
        error: Color::Rgb(176, 48, 40),
        info: Color::Rgb(60, 105, 165),
        border: Color::Rgb(214, 208, 198),
    };
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Theme {
    pub name: String,
    pub palette: Palette,
}

impl Theme {
    pub(crate) fn dark() -> Self {
        Self {
            name: "Dark".to_string(),
            palette: Palette::DARK,
        }
    }

    pub(crate) fn midnight() -> Self {
        Self {
            name: "Midnight".to_string(),
            palette: Palette::MIDNIGHT,
        }
    }

    pub(crate) fn light() -> Self {
        Self {
            name: "Light".to_string(),
            palette: Palette::LIGHT,
        }
    }

    pub(crate) fn from_settings(settings: &ThemeSettings) -> Result<Self, String> {
        let base = match settings.preset.trim().to_ascii_lowercase().as_str() {
            "dark" | "" => Self::dark(),
            "midnight" => Self::midnight(),
            "light" => Self::light(),
            other => {
                return Err(format!(
                    "unknown theme preset `{other}`; expected dark, midnight, or light"
                ));
            }
        };
        let mut palette = base.palette;
        let custom = apply_overrides(&mut palette, settings)?;
        if custom {
            Ok(Self {
                name: "Custom".to_string(),
                palette,
            })
        } else {
            Ok(base)
        }
    }
}

/// Build the initial theme followed by the other built-in presets for cycling.
pub(crate) fn available_themes(settings: &ThemeSettings) -> Result<Vec<Theme>, String> {
    let configured = Theme::from_settings(settings)?;
    let mut themes = vec![configured];
    for theme in [Theme::dark(), Theme::midnight(), Theme::light()] {
        if themes.first().is_none_or(|first| first.name != theme.name) {
            themes.push(theme);
        }
    }
    Ok(themes)
}

fn apply_overrides(palette: &mut Palette, settings: &ThemeSettings) -> Result<bool, String> {
    let mut changed = false;
    changed |= override_color(
        "background",
        settings.background.as_deref(),
        &mut palette.background,
    )?;
    changed |= override_color("text", settings.text.as_deref(), &mut palette.text)?;
    changed |= override_color(
        "secondary",
        settings.secondary.as_deref(),
        &mut palette.secondary,
    )?;
    changed |= override_color("muted", settings.muted.as_deref(), &mut palette.muted)?;
    let accent_changed = override_color("accent", settings.accent.as_deref(), &mut palette.accent)?;
    if accent_changed {
        palette.cursor = palette.accent;
    }
    changed |= accent_changed;
    changed |= override_color("cursor", settings.cursor.as_deref(), &mut palette.cursor)?;
    changed |= override_color(
        "prompt_background",
        settings.prompt_background.as_deref(),
        &mut palette.prompt_background,
    )?;
    changed |= override_color("success", settings.success.as_deref(), &mut palette.success)?;
    changed |= override_color("warning", settings.warning.as_deref(), &mut palette.warning)?;
    changed |= override_color("error", settings.error.as_deref(), &mut palette.error)?;
    changed |= override_color("info", settings.info.as_deref(), &mut palette.info)?;
    changed |= override_color("border", settings.border.as_deref(), &mut palette.border)?;
    Ok(changed)
}

fn override_color(field: &str, raw: Option<&str>, target: &mut Color) -> Result<bool, String> {
    let Some(raw) = raw else {
        return Ok(false);
    };
    let Some(color) = parse_color(raw) else {
        return Err(format!("invalid theme color for `{field}`: `{raw}`"));
    };
    *target = color;
    Ok(true)
}

pub(crate) fn parse_color(raw: &str) -> Option<Color> {
    let raw = raw.trim();
    if let Some(hex) = raw.strip_prefix('#') {
        if hex.len() == 6 && hex.is_ascii() {
            let red = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let green = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let blue = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some(Color::Rgb(red, green, blue));
        }
        return None;
    }
    match raw.to_ascii_lowercase().as_str() {
        "reset" => Some(Color::Reset),
        "black" => Some(Color::Black),
        "red" => Some(Color::Red),
        "green" => Some(Color::Green),
        "yellow" => Some(Color::Yellow),
        "blue" => Some(Color::Blue),
        "magenta" => Some(Color::Magenta),
        "cyan" => Some(Color::Cyan),
        "gray" | "grey" => Some(Color::Gray),
        "darkgray" | "darkgrey" => Some(Color::DarkGray),
        "lightred" => Some(Color::LightRed),
        "lightgreen" => Some(Color::LightGreen),
        "lightyellow" => Some(Color::LightYellow),
        "lightblue" => Some(Color::LightBlue),
        "lightmagenta" => Some(Color::LightMagenta),
        "lightcyan" => Some(Color::LightCyan),
        "white" => Some(Color::White),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_dark_matches_reference_defaults() {
        let dark = Theme::dark();
        assert_eq!(dark.palette.background, Color::Rgb(30, 30, 30));
        assert_eq!(dark.palette.accent, Color::Rgb(217, 130, 54));
        assert_eq!(dark.palette.prompt_background, Color::Rgb(56, 32, 13));
    }

    #[test]
    fn built_in_light_and_midnight_exist() {
        assert_ne!(
            Theme::light().palette.background,
            Theme::dark().palette.background
        );
        assert_ne!(
            Theme::midnight().palette.background,
            Theme::dark().palette.background
        );
    }

    #[test]
    fn custom_theme_overrides_palette_colors() -> Result<(), String> {
        let settings = ThemeSettings {
            preset: "light".into(),
            accent: Some("#112233".into()),
            background: Some("black".into()),
            ..ThemeSettings::default()
        };
        let theme = Theme::from_settings(&settings)?;
        assert_eq!(theme.name, "Custom");
        assert_eq!(theme.palette.accent, Color::Rgb(0x11, 0x22, 0x33));
        assert_eq!(theme.palette.cursor, Color::Rgb(0x11, 0x22, 0x33));
        assert_eq!(theme.palette.background, Color::Black);

        let custom_cursor = ThemeSettings {
            preset: "dark".into(),
            accent: Some("#112233".into()),
            cursor: Some("#445566".into()),
            ..ThemeSettings::default()
        };
        let theme = Theme::from_settings(&custom_cursor)?;
        assert_eq!(theme.palette.accent, Color::Rgb(0x11, 0x22, 0x33));
        assert_eq!(theme.palette.cursor, Color::Rgb(0x44, 0x55, 0x66));
        Ok(())
    }

    #[test]
    fn unknown_preset_and_invalid_color_are_rejected() {
        let unknown = ThemeSettings {
            preset: "typo".into(),
            ..ThemeSettings::default()
        };
        assert!(Theme::from_settings(&unknown).is_err());

        let bad_color = ThemeSettings {
            accent: Some("not-a-color".into()),
            ..ThemeSettings::default()
        };
        assert!(Theme::from_settings(&bad_color).is_err());
    }
}
