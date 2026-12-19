//! Terminal symbols with a compact ASCII fallback.

use crate::settings::Settings;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Symbols {
    pub prompt: String,
    pub assistant: &'static str,
    pub thinking: &'static str,
    pub active: &'static str,
    pub active_filled: &'static str,
    pub idle: &'static str,
    pub branch: &'static str,
    pub last_branch: &'static str,
    pub continuation: &'static str,
    pub success: &'static str,
    pub failure: &'static str,
    pub interrupted: &'static str,
    pub collapsed: &'static str,
    pub tokens: &'static str,
    pub list_bullet: &'static str,
    pub table_vertical: &'static str,
    pub table_horizontal: &'static str,
    pub table_top_left: &'static str,
    pub table_top_join: &'static str,
    pub table_top_right: &'static str,
    pub table_mid_left: &'static str,
    pub table_mid_join: &'static str,
    pub table_mid_right: &'static str,
    pub table_bottom_left: &'static str,
    pub table_bottom_join: &'static str,
    pub table_bottom_right: &'static str,
}

impl Symbols {
    pub(crate) fn from_settings(settings: &Settings) -> Self {
        let ascii = settings.ascii_symbols.unwrap_or_else(|| {
            std::env::var("TERM").is_ok_and(|term| term.eq_ignore_ascii_case("linux"))
        });
        if ascii {
            Self::ascii(settings.prompt_symbol.clone())
        } else {
            Self::unicode(settings.prompt_symbol.clone())
        }
    }

    pub(crate) fn unicode(prompt: String) -> Self {
        Self {
            prompt,
            assistant: "●",
            thinking: "✻",
            active: "◇",
            active_filled: "◆",
            idle: "·",
            branch: "├─",
            last_branch: "└─",
            continuation: "│",
            success: "✓",
            failure: "✗",
            interrupted: "■",
            collapsed: "…",
            tokens: "↓",
            list_bullet: "•",
            table_vertical: "│",
            table_horizontal: "─",
            table_top_left: "┌",
            table_top_join: "┬",
            table_top_right: "┐",
            table_mid_left: "├",
            table_mid_join: "┼",
            table_mid_right: "┤",
            table_bottom_left: "└",
            table_bottom_join: "┴",
            table_bottom_right: "┘",
        }
    }

    pub(crate) fn ascii(prompt: String) -> Self {
        Self {
            prompt,
            assistant: "*",
            thinking: "*",
            active: ">",
            active_filled: "*",
            idle: ".",
            branch: "|-",
            last_branch: "\\-",
            continuation: "|",
            success: "+",
            failure: "x",
            interrupted: "!",
            collapsed: "...",
            tokens: "v",
            list_bullet: "-",
            table_vertical: "|",
            table_horizontal: "-",
            table_top_left: "+",
            table_top_join: "+",
            table_top_right: "+",
            table_mid_left: "+",
            table_mid_join: "+",
            table_mid_right: "+",
            table_bottom_left: "+",
            table_bottom_join: "+",
            table_bottom_right: "+",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_and_ascii_fallbacks_have_the_expected_symbols() {
        let unicode = Symbols::unicode("❯".into());
        assert_eq!(unicode.assistant, "●");
        assert_eq!(unicode.active, "◇");
        assert_eq!(unicode.last_branch, "└─");

        let ascii = Symbols::ascii(">".into());
        assert_eq!(ascii.assistant, "*");
        assert_eq!(ascii.last_branch, "\\-");
        assert_eq!(unicode.list_bullet, "•");
        assert_eq!(ascii.list_bullet, "-");
        assert_eq!(unicode.table_vertical, "│");
        assert_eq!(ascii.table_top_left, "+");
    }
}
