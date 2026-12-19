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

const END_CURSOR: &str = "▎";

fn preview_text(input: &str, prompt: &str) -> Text<'static> {
    let mut lines: Vec<String> = input.split('\n').map(str::to_string).collect();
    if let Some(first) = lines.first_mut() {
        first.insert_str(0, prompt);
    }
    Text::from(lines.into_iter().map(Line::from).collect::<Vec<_>>())
}

fn wrapped_line_count(text: Text<'static>, width: u16) -> usize {
    if width == 0 {
        return 1;
    }
    Paragraph::new(text)
        .wrap(Wrap { trim: false })
        .line_count(width)
        .max(1)
}

pub(crate) fn visual_line_count(app: &App, width: u16) -> u16 {
    if app.input.is_empty() {
        return 1;
    }
    let prompt = format!("{} ", app.symbols.prompt);
    let mut text = preview_text(&app.input, &prompt);
    if app.cursor == app.input.len()
        && let Some(hint) = app.inline_slash_hint()
        && let Some(line) = text.lines.last_mut()
    {
        line.spans.push(Span::raw(format!("{END_CURSOR}{hint}")));
    }
    crate::ui::to_u16(wrapped_line_count(text, width))
}

fn cursor_visual_row(app: &App, prompt: &str, width: u16) -> usize {
    let before = &app.input[..app.cursor];
    let text = preview_text(before, prompt);
    wrapped_line_count(text, width).saturating_sub(1)
}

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
    let prompt = format!("{} ", app.symbols.prompt);
    let cursor_visual = cursor_visual_row(app, &prompt, inner.width);
    let scroll = to_u16(cursor_visual.saturating_sub(usize::from(inner.height).saturating_sub(1)));
    let show_cursor = app.widget.is_none();
    let text = if app.input.is_empty() {
        let placeholder = "Send a message...";
        if show_cursor {
            Text::from(Line::from(vec![
                Span::styled(prompt, styles.prompt_prefix()),
                Span::styled(END_CURSOR, styles.prompt_bar_cursor()),
                Span::styled(placeholder.to_string(), styles.prompt_placeholder()),
            ]))
        } else {
            Text::from(Line::from(vec![
                Span::styled(prompt, styles.prompt_prefix()),
                Span::styled(placeholder.to_string(), styles.prompt_placeholder()),
            ]))
        }
    } else {
        let active_row = usize::from(cursor_row);
        let at_end = app.cursor == app.input.len();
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
                        styles.user_prefix()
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
                } else if at_end {
                    spans.push(Span::styled(END_CURSOR, styles.prompt_bar_cursor()));
                    if let Some(hint) = app.inline_slash_hint() {
                        spans.push(Span::styled(hint, styles.prompt_placeholder()));
                    }
                } else {
                    spans.push(Span::styled(" ".to_string(), styles.prompt_cursor()));
                }
            } else {
                spans.push(Span::styled(line.to_string(), styles.prompt_active_text()));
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
