//! Full-width prompt composer with an active-line highlight and themed cursor.

use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span, Text},
    widgets::{Block, Borders, Padding, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

use crate::App;
use crate::ui::layout::HORIZONTAL_INSET;
use crate::ui::styles::Styles;
use crate::ui::to_u16;

const END_CURSOR: &str = "▎";

fn prompt_text(app: &App) -> String {
    format!("{} ", app.symbols.prompt)
}

fn split_first_char(text: &str) -> Option<(char, &str)> {
    let first = text.chars().next()?;
    Some((first, &text[first.len_utf8()..]))
}

fn hint_spans(hint: &str, styles: Styles) -> Vec<Span<'static>> {
    let Some((first, rest)) = split_first_char(hint) else {
        return vec![Span::styled(END_CURSOR, styles.prompt_bar_cursor())];
    };
    let mut spans = vec![Span::styled(first.to_string(), styles.prompt_cursor())];
    if !rest.is_empty() {
        spans.push(Span::styled(rest.to_string(), styles.prompt_placeholder()));
    }
    spans
}

fn text_area_width(width: u16, prompt: &str) -> u16 {
    width.saturating_sub(to_u16(prompt.width()))
}

fn preview_text(input: &str) -> Text<'static> {
    let lines: Vec<Line<'static>> = input
        .split('\n')
        .map(|line| Line::from(line.to_string()))
        .collect();
    Text::from(lines)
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
    let prompt = prompt_text(app);
    let text_width = text_area_width(width, &prompt);
    let mut text = preview_text(&app.input);
    if app.cursor == app.input.len()
        && let Some(hint) = app.inline_slash_hint()
        && let Some(line) = text.lines.last_mut()
    {
        line.spans.push(Span::raw(hint));
    }
    to_u16(wrapped_line_count(text, text_width))
}

fn cursor_visual_row(app: &App, text_width: u16) -> usize {
    let before = &app.input[..app.cursor];
    let text = preview_text(before);
    wrapped_line_count(text, text_width).saturating_sub(1)
}

fn prefix_style(
    app: &App,
    cursor_row: u16,
    prompt_inactive: bool,
    styles: Styles,
) -> ratatui::style::Style {
    if prompt_inactive {
        styles.prompt_inactive_prefix()
    } else if app.input.is_empty() {
        styles.prompt_prefix()
    } else if cursor_row == 0 {
        styles.prompt_active_prefix()
    } else {
        styles.user_prefix()
    }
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

    let prompt = prompt_text(app);
    let prefix_width = to_u16(prompt.width()).min(inner.width);
    let prefix_area = Rect::new(inner.x, inner.y, prefix_width, inner.height);
    let text_area = Rect::new(
        inner.x.saturating_add(prefix_width),
        inner.y,
        inner.width.saturating_sub(prefix_width),
        inner.height,
    );

    let before_cursor = &app.input[..app.cursor];
    let cursor_row = to_u16(before_cursor.chars().filter(|&ch| ch == '\n').count());
    let cursor_visual = cursor_visual_row(app, text_area.width);
    let scroll = to_u16(cursor_visual.saturating_sub(usize::from(inner.height).saturating_sub(1)));
    let show_cursor = app.widget.is_none();
    let prompt_inactive =
        !show_cursor || app.archive_confirm.is_some() || app.queue_confirm.is_some();

    let prefix_style = prefix_style(app, cursor_row, prompt_inactive, styles);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(prompt, prefix_style))).scroll((scroll, 0)),
        prefix_area,
    );
    if text_area.width == 0 {
        return;
    }

    let text = if app.input.is_empty() {
        let placeholder = "Send a message...";
        if show_cursor {
            Text::from(Line::from(vec![
                Span::styled(END_CURSOR, styles.prompt_bar_cursor()),
                Span::styled(placeholder.to_string(), styles.prompt_placeholder()),
            ]))
        } else {
            Text::from(Line::from(Span::styled(
                placeholder.to_string(),
                styles.prompt_placeholder(),
            )))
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
                    if let Some(hint) = app.inline_slash_hint() {
                        spans.extend(hint_spans(&hint, styles));
                    } else {
                        spans.push(Span::styled(END_CURSOR, styles.prompt_bar_cursor()));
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
        text_area,
    );
}
