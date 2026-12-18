//! Full-width prompt composer with an active-line highlight and themed cursor.

use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span, Text},
    widgets::{Block, Borders, Padding, Paragraph, Wrap},
};

use crate::App;
use crate::ui::layout::HORIZONTAL_INSET;
use crate::ui::styles::Styles;
use crate::ui::to_u16;

pub(crate) fn draw(frame: &mut Frame, area: Rect, app: &App, styles: Styles) {
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .padding(Padding::horizontal(HORIZONTAL_INSET))
        .border_style(styles.border())
        .style(styles.background());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let before_cursor = &app.input[..app.cursor];
    let cursor_row = to_u16(before_cursor.chars().filter(|&ch| ch == '\n').count());
    let scroll = cursor_row.saturating_sub(inner.height.saturating_sub(1));
    let show_cursor = app.widget.is_none();

    let prompt = format!("{} ", app.symbols.prompt);
    let text = if app.input.is_empty() {
        let placeholder = "Send a message...";
        if show_cursor {
            let first_end = placeholder.chars().next().map_or(0, char::len_utf8);
            let (first, rest) = placeholder.split_at(first_end);
            Text::from(Line::from(vec![
                Span::styled(prompt, styles.prompt_prefix()),
                Span::styled(first.to_string(), styles.prompt_cursor()),
                Span::styled(rest.to_string(), styles.prompt_placeholder()),
            ]))
        } else {
            Text::from(Line::from(vec![
                Span::styled(prompt, styles.prompt_prefix()),
                Span::styled(placeholder.to_string(), styles.prompt_placeholder()),
            ]))
        }
    } else {
        let active_row = usize::from(cursor_row);
        let cursor_line_start = before_cursor.rfind('\n').map_or(0, |index| index + 1);
        let cursor_byte = app.cursor - cursor_line_start;
        let mut lines = Vec::new();
        for (index, line) in app.input.split('\n').enumerate() {
            let active = index == active_row;
            let mut spans = Vec::new();
            if index == 0 {
                spans.push(Span::styled(
                    prompt.clone(),
                    if active {
                        styles.prompt_active_prefix()
                    } else {
                        styles.prompt_prefix()
                    },
                ));
            }
            if active && show_cursor {
                let before = &line[..cursor_byte];
                let after_cursor = &line[cursor_byte..];
                if !before.is_empty() {
                    spans.push(Span::styled(
                        before.to_string(),
                        styles.prompt_active_text(),
                    ));
                }
                if let Some(ch) = after_cursor.chars().next() {
                    spans.push(Span::styled(ch.to_string(), styles.prompt_cursor()));
                    let rest = &after_cursor[ch.len_utf8()..];
                    if !rest.is_empty() {
                        spans.push(Span::styled(rest.to_string(), styles.prompt_active_text()));
                    }
                } else if let Some(hint) = app.inline_slash_hint() {
                    let first_end = hint.chars().next().map_or(0, char::len_utf8);
                    let (first, rest) = hint.split_at(first_end);
                    spans.push(Span::styled(first.to_string(), styles.prompt_cursor()));
                    if !rest.is_empty() {
                        spans.push(Span::styled(rest.to_string(), styles.prompt_placeholder()));
                    }
                } else {
                    spans.push(Span::styled(" ".to_string(), styles.prompt_cursor()));
                }
            } else if active {
                spans.push(Span::styled(line.to_string(), styles.prompt_active_text()));
            } else {
                spans.push(Span::styled(line.to_string(), styles.prompt_text()));
            }
            lines.push(Line::from(spans));
        }
        Text::from(lines)
    };

    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        inner,
    );
}
