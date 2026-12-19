//! User, assistant and status message rendering.

use ratatui::text::{Line, Span, Text};

use crate::ui::components::markdown;
use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;

pub(crate) fn user_text(text: &str, symbols: &Symbols, styles: Styles) -> Text<'static> {
    let mut lines = Vec::new();
    for (index, line) in text.split('\n').enumerate() {
        let prefix = if index == 0 {
            format!("{} ", symbols.prompt)
        } else {
            "  ".to_string()
        };
        lines.push(Line::from(vec![
            Span::styled(prefix, styles.user_prefix()),
            Span::styled(line.to_string(), styles.user_text()),
        ]));
    }
    Text::from(lines)
}

pub(crate) fn queued_user_text(text: &str, symbols: &Symbols, styles: Styles) -> Text<'static> {
    let mut lines = Vec::new();
    for (index, line) in text.split('\n').enumerate() {
        let prefix = if index == 0 {
            format!("{} queued ", symbols.prompt)
        } else {
            "  ".to_string()
        };
        lines.push(Line::from(vec![
            Span::styled(prefix, styles.queued_user_prefix()),
            Span::styled(line.to_string(), styles.user_text()),
        ]));
    }
    Text::from(lines)
}

pub(crate) fn assistant_text(
    text: &str,
    width: u16,
    symbols: &Symbols,
    styles: Styles,
    streaming: bool,
) -> Text<'static> {
    markdown::text(text, width, symbols, styles, streaming)
}

pub(crate) fn info_text(text: &str, styles: Styles) -> Text<'static> {
    prefixed_text("* ", text, styles.info(), styles.info())
}

pub(crate) fn error_text(text: &str, styles: Styles) -> Text<'static> {
    prefixed_text("! ", text, styles.error(), styles.error())
}

fn prefixed_text(
    prefix: &str,
    body: &str,
    body_style: ratatui::style::Style,
    prefix_style: ratatui::style::Style,
) -> Text<'static> {
    let mut lines = Vec::new();
    for (index, line) in body.split('\n').enumerate() {
        let mut spans = Vec::new();
        if index == 0 {
            spans.push(Span::styled(prefix.to_string(), prefix_style));
        } else {
            spans.push(Span::styled("  ".to_string(), body_style));
        }
        spans.push(Span::styled(line.to_string(), body_style));
        lines.push(Line::from(spans));
    }
    Text::from(lines)
}
