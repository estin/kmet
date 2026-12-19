//! User, assistant and status message rendering.

use ratatui::text::{Line, Span, Text};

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
    symbols: &Symbols,
    styles: Styles,
    streaming: bool,
) -> Text<'static> {
    let mut lines = Vec::new();
    let mut started = false;
    let mut in_code = false;
    let primary_prefix_style = if streaming {
        styles.assistant_prefix_streaming()
    } else {
        styles.assistant_prefix()
    };

    for raw in text.split('\n') {
        let trimmed = raw.trim_start();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if raw.trim().is_empty() {
            if started {
                lines.push(Line::default());
            }
            continue;
        }

        let (prefix, prefix_style) = if started {
            ("  ".to_string(), styles.assistant_text())
        } else {
            (format!("{} ", symbols.assistant), primary_prefix_style)
        };
        started = true;

        if in_code {
            lines.push(Line::from(vec![
                Span::styled(prefix, prefix_style),
                Span::styled(format!("  {raw}"), styles.code_block()),
            ]));
            continue;
        }

        let indent_len = raw.len() - trimmed.len();
        let indent = &raw[..indent_len];
        if let Some((marker, rest)) = split_list_item(trimmed) {
            let mut spans = vec![
                Span::styled(prefix, prefix_style),
                Span::styled(indent.to_string(), styles.assistant_text()),
                Span::styled(marker.to_string(), styles.assistant_prefix()),
            ];
            spans.extend(inline_code_spans(
                rest,
                styles.assistant_text(),
                styles.code_inline(),
            ));
            lines.push(Line::from(spans));
        } else {
            let mut spans = vec![Span::styled(prefix, prefix_style)];
            spans.extend(inline_code_spans(
                raw,
                styles.assistant_text(),
                styles.code_inline(),
            ));
            lines.push(Line::from(spans));
        }
    }

    Text::from(lines)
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

fn split_list_item(trimmed: &str) -> Option<(&str, &str)> {
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            return Some((marker, rest));
        }
    }
    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && trimmed[digits..].starts_with(". ") {
        let marker_len = digits + 2;
        return Some((&trimmed[..marker_len], &trimmed[marker_len..]));
    }
    None
}

fn inline_code_spans(
    text: &str,
    text_style: ratatui::style::Style,
    code_style: ratatui::style::Style,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = text;
    let mut in_code = false;
    while let Some(index) = rest.find('`') {
        let (before, after) = rest.split_at(index);
        if !before.is_empty() {
            spans.push(Span::styled(
                before.to_string(),
                if in_code { code_style } else { text_style },
            ));
        }
        rest = &after[1..];
        in_code = !in_code;
    }
    if !rest.is_empty() {
        spans.push(Span::styled(
            rest.to_string(),
            if in_code { code_style } else { text_style },
        ));
    }
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), text_style));
    }
    spans
}
