//! Component styles derived from a semantic palette.

use ratatui::style::{Modifier, Style};

use super::theme::Palette;

#[derive(Clone, Copy)]
pub(crate) struct Styles {
    palette: Palette,
}

impl Styles {
    pub(crate) const fn new(palette: Palette) -> Self {
        Self { palette }
    }

    pub(crate) fn background(self) -> Style {
        Style::new()
            .bg(self.palette.background)
            .fg(self.palette.text)
    }

    pub(crate) fn surface(self) -> Style {
        Style::new().bg(self.palette.background)
    }

    pub(crate) fn primary(self) -> Style {
        Style::new().fg(self.palette.text)
    }

    pub(crate) fn secondary(self) -> Style {
        Style::new().fg(self.palette.secondary)
    }

    pub(crate) fn muted(self) -> Style {
        Style::new().fg(self.palette.muted)
    }

    pub(crate) fn accent(self) -> Style {
        Style::new().fg(self.palette.accent)
    }

    pub(crate) fn prompt_prefix(self) -> Style {
        Style::new().fg(self.palette.accent)
    }

    pub(crate) fn prompt_inactive_prefix(self) -> Style {
        Style::new()
            .fg(self.palette.secondary)
            .add_modifier(Modifier::DIM)
    }

    pub(crate) fn prompt_placeholder(self) -> Style {
        Style::new().fg(self.palette.muted)
    }

    pub(crate) fn prompt_active_prefix(self) -> Style {
        Style::new()
            .fg(self.palette.accent)
            .bg(self.palette.prompt_background)
            .add_modifier(Modifier::BOLD)
    }

    pub(crate) fn prompt_active_text(self) -> Style {
        Style::new()
            .fg(self.palette.text)
            .bg(self.palette.prompt_background)
    }

    pub(crate) fn prompt_cursor(self) -> Style {
        Style::new()
            .fg(self.palette.background)
            .bg(self.palette.cursor)
    }

    pub(crate) fn prompt_bar_cursor(self) -> Style {
        Style::new().fg(self.palette.cursor)
    }

    pub(crate) fn user_prefix(self) -> Style {
        Style::new()
            .fg(self.palette.accent)
            .bg(self.palette.prompt_background)
    }

    pub(crate) fn user_text(self) -> Style {
        Style::new()
            .fg(self.palette.text)
            .bg(self.palette.prompt_background)
    }

    pub(crate) fn queued_user_prefix(self) -> Style {
        Style::new()
            .fg(self.palette.muted)
            .bg(self.palette.prompt_background)
    }

    pub(crate) fn selection(self) -> Style {
        Style::new()
            .fg(self.palette.background)
            .bg(self.palette.accent)
    }

    pub(crate) fn assistant_prefix(self) -> Style {
        Style::new().fg(self.palette.text)
    }

    pub(crate) fn assistant_prefix_streaming(self) -> Style {
        Style::new()
            .fg(self.palette.text)
            .add_modifier(Modifier::DIM)
    }

    pub(crate) fn assistant_text(self) -> Style {
        Style::new().fg(self.palette.text)
    }

    pub(crate) fn code_inline(self) -> Style {
        Style::new().fg(self.palette.info)
    }

    pub(crate) fn code_block(self) -> Style {
        Style::new().fg(self.palette.secondary)
    }

    pub(crate) fn markdown_heading(self, level: u8) -> Style {
        let color = match level {
            1 => self.palette.accent,
            2 => self.palette.info,
            3 => self.palette.secondary,
            _ => self.palette.text,
        };
        Style::new().fg(color).add_modifier(Modifier::BOLD)
    }

    pub(crate) fn markdown_bold(self, base: Style) -> Style {
        self.assistant_text()
            .patch(base)
            .add_modifier(Modifier::BOLD)
    }

    pub(crate) fn markdown_italic(self, base: Style) -> Style {
        self.assistant_text()
            .patch(base)
            .add_modifier(Modifier::ITALIC)
    }

    pub(crate) fn markdown_list_marker(self) -> Style {
        Style::new().fg(self.palette.accent)
    }

    pub(crate) fn markdown_table_header(self) -> Style {
        Style::new()
            .fg(self.palette.text)
            .add_modifier(Modifier::BOLD)
    }

    pub(crate) fn markdown_table_border(self) -> Style {
        Style::new().fg(self.palette.border)
    }

    pub(crate) fn markdown_code_language(self) -> Style {
        Style::new().fg(self.palette.muted)
    }

    pub(crate) fn thinking(self) -> Style {
        Style::new().fg(self.palette.muted)
    }

    pub(crate) fn tool(self) -> Style {
        Style::new().fg(self.palette.secondary)
    }

    pub(crate) fn tool_output(self) -> Style {
        Style::new().fg(self.palette.muted)
    }

    pub(crate) fn error(self) -> Style {
        Style::new().fg(self.palette.error)
    }

    pub(crate) fn info(self) -> Style {
        Style::new().fg(self.palette.info)
    }

    pub(crate) fn border(self) -> Style {
        Style::new().fg(self.palette.border)
    }

    pub(crate) fn success(self) -> Style {
        Style::new().fg(self.palette.success)
    }

    pub(crate) fn status_text(self) -> Style {
        Style::new().fg(self.palette.secondary)
    }

    pub(crate) fn picker_selected(self) -> Style {
        Style::new()
            .fg(self.palette.accent)
            .bg(self.palette.prompt_background)
            .add_modifier(Modifier::BOLD)
    }

    pub(crate) fn suggestion_selected(self) -> Style {
        Style::new()
            .fg(self.palette.background)
            .bg(self.palette.secondary)
    }
}
