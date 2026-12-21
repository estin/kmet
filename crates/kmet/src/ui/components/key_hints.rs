//! Bottom-right popup that lists next strokes for an active keybinding chain.

use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Padding, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::keybindings::KeyHints;
use crate::ui::styles::Styles;
use crate::ui::{to_u16, truncate_to_width};

const MIN_WIDTH: u16 = 18;
const MAX_WIDTH: u16 = 56;
const MAX_ROWS: usize = 8;

pub(crate) fn draw(frame: &mut Frame, area: Rect, hints: &KeyHints, styles: Styles) {
    let total = hints.entries.len();
    if total == 0 || area.width < MIN_WIDTH || area.height < 4 {
        return;
    }
    let max_rows = usize::from(area.height.saturating_sub(3));
    if max_rows == 0 {
        return;
    }
    let visible_rows = total.min(MAX_ROWS).min(max_rows);
    let more = total > visible_rows;

    let header = format!("Next keys: {}", hints.prefix);
    let mut desired = header.width();
    for entry in &hints.entries[..visible_rows] {
        let row_width = entry.key.width().min(12)
            + 2
            + entry.command.width()
            + 2
            + entry.description.width().min(28);
        desired = desired.max(row_width);
    }
    let more_label = format!("+{} more", total.saturating_sub(visible_rows));
    if more {
        desired = desired.max(more_label.width());
    }
    let width = to_u16(desired.saturating_add(4))
        .clamp(MIN_WIDTH, MAX_WIDTH)
        .min(area.width);
    let line_count = 1usize
        .saturating_add(visible_rows)
        .saturating_add(usize::from(more));
    let height = to_u16(line_count.saturating_add(2)).min(area.height);
    if height < 3 {
        return;
    }
    let popup = Rect::new(
        area.x.saturating_add(area.width.saturating_sub(width)),
        area.y.saturating_add(area.height.saturating_sub(height)),
        width,
        height,
    );

    let secondary = styles.secondary();
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .padding(Padding::horizontal(1))
        .border_style(secondary)
        .style(styles.surface().patch(secondary));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let inner_width = usize::from(inner.width);
    let key_width = hints
        .entries
        .iter()
        .take(visible_rows)
        .map(|entry| entry.key.width())
        .max()
        .unwrap_or(0)
        .min(inner_width.saturating_sub(4))
        .min(12);
    let mut lines = Vec::with_capacity(usize::from(inner.height));
    lines.push(Line::from(Span::styled(
        truncate_to_width(&header, inner_width),
        secondary,
    )));
    for entry in hints.entries.iter().take(visible_rows) {
        let key = pad_cell(&entry.key, key_width);
        let remaining = inner_width.saturating_sub(key.width().saturating_add(2));
        let command = truncate_to_width(&entry.command, remaining);
        if command.is_empty() {
            lines.push(Line::from(Span::styled(key, secondary)));
            continue;
        }
        let mut spans = vec![
            Span::styled(key, secondary),
            Span::styled("  ", secondary),
            Span::styled(command.clone(), secondary),
        ];
        let used = spans.iter().map(|span| span.content.width()).sum::<usize>();
        let remaining = inner_width.saturating_sub(used);
        if remaining >= 4 && !entry.description.is_empty() {
            let description = truncate_to_width(&entry.description, remaining - 2);
            if !description.is_empty() {
                spans.push(Span::styled("  ", secondary));
                spans.push(Span::styled(description, secondary));
            }
        }
        lines.push(Line::from(spans));
    }
    if more {
        lines.push(Line::from(Span::styled(
            truncate_to_width(&more_label, inner_width),
            secondary,
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn pad_cell(text: &str, width: usize) -> String {
    let mut truncated = truncate_to_width(text, width);
    let used = truncated.width();
    if used < width {
        truncated.push_str(&" ".repeat(width - used));
    }
    truncated
}
