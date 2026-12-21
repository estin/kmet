//! Full-width inline log viewer component for `/logs`.

use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Block, Borders, Padding, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::ui::layout::HORIZONTAL_INSET;
use crate::ui::styles::Styles;
use crate::ui::truncate_to_width;
use crate::widget::LogsWidget;

pub(crate) fn draw(frame: &mut Frame, area: Rect, logs: &mut LogsWidget, styles: Styles) {
    let block = Block::default()
        .borders(Borders::TOP)
        .padding(Padding::horizontal(HORIZONTAL_INSET))
        .border_style(styles.border())
        .style(styles.background());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let width = usize::from(inner.width);
    let total_height = usize::from(inner.height);
    let show_path = total_height >= 2;
    let show_footer = total_height >= 3;
    let reserved = 1 + usize::from(show_path) + usize::from(show_footer);
    let list_rows = total_height.saturating_sub(reserved);
    logs.sync_scroll(list_rows);

    let mut lines = Vec::with_capacity(total_height);
    lines.push(header_line(logs, list_rows, width, styles));

    if show_path {
        lines.push(path_line(&logs.log_path, width, styles));
    }

    if list_rows > 0 {
        if logs.lines.is_empty() {
            lines.push(Line::from(Span::styled(
                truncate_to_width(&logs.empty_message, width),
                styles.muted(),
            )));
            for _ in 1..list_rows {
                lines.push(Line::default());
            }
        } else {
            let end = (logs.scroll + list_rows).min(logs.lines.len());
            for entry in &logs.lines[logs.scroll..end] {
                lines.push(Line::from(Span::styled(
                    truncate_to_width(entry, width),
                    line_style(entry, styles),
                )));
            }
            for _ in (end - logs.scroll)..list_rows {
                lines.push(Line::default());
            }
        }
    }

    if show_footer {
        lines.push(Line::from(Span::styled(
            truncate_to_width(&logs.footer_hint, width),
            styles.muted(),
        )));
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn header_line(
    logs: &LogsWidget,
    visible_rows: usize,
    width: usize,
    styles: Styles,
) -> Line<'static> {
    let total = logs.lines.len();
    let range = if total == 0 || visible_rows == 0 {
        format!(" ({total})")
    } else {
        let start = logs.scroll + 1;
        let end = (logs.scroll + visible_rows).min(total);
        format!(" ({start}-{end} of {total})")
    };
    let title = format!("Logs{range}");
    let badge = "Read-only";
    let mut spans = vec![Span::styled(
        truncate_to_width(&title, width),
        styles.prompt_prefix(),
    )];
    let title_width = spans[0].content.width();
    let badge_width = badge.width();
    if title_width + badge_width + 2 <= width {
        let gap = width - title_width - badge_width;
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(badge, styles.muted()));
    }
    Line::from(spans)
}

fn path_line(path: &str, width: usize, styles: Styles) -> Line<'static> {
    let prefix = "File: ";
    let prefix_width = prefix.width();
    let value = truncate_to_width(path, width.saturating_sub(prefix_width));
    Line::from(vec![
        Span::styled(prefix, styles.muted()),
        Span::styled(value, styles.code_inline()),
    ])
}

fn line_style(line: &str, styles: Styles) -> Style {
    if line.contains(" ERROR ") {
        styles.error()
    } else if line.contains(" WARN ") {
        styles.accent()
    } else if line.contains(" DEBUG ") {
        styles.muted()
    } else {
        styles.primary()
    }
}
