//! Centered read-only modal popup component (used by `/keybindings`).

use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Padding, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::ui::styles::Styles;
use crate::ui::{to_u16, truncate_to_width};
use crate::widget::{BrowserColumn, ColumnWidth, Popup, PopupRow};

const COLUMN_GAP: usize = 2;

pub(crate) fn draw(frame: &mut Frame, area: Rect, popup: &mut Popup, styles: Styles) {
    let modal = centered_rect(area, popup.rows.len());
    if modal.width < 12 || modal.height < 6 {
        return;
    }

    frame.render_widget(Clear, modal);
    let block = Block::default()
        .borders(Borders::ALL)
        .padding(Padding::horizontal(1))
        .border_style(styles.border())
        .style(styles.background());
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let width = usize::from(inner.width);
    let total_rows = popup.rows.len();
    // Reserve header (1), column header (1), and footer (1).
    let list_rows = usize::from(inner.height).saturating_sub(3);
    popup.sync_scroll(list_rows);

    let mut lines = Vec::with_capacity(usize::from(inner.height));
    lines.push(header_line(popup, list_rows, width, styles));

    let col_widths = resolve_column_widths(&popup.columns, width);
    lines.push(columns_header_line(&popup.columns, &col_widths, styles));

    if list_rows > 0 {
        if total_rows == 0 {
            lines.push(Line::from(Span::styled(
                truncate_to_width(&popup.empty_message, width),
                styles.muted(),
            )));
            for _ in 1..list_rows {
                lines.push(Line::default());
            }
        } else {
            let end = (popup.scroll + list_rows).min(total_rows);
            for row in &popup.rows[popup.scroll..end] {
                lines.push(row_line(row, &col_widths, styles));
            }
            for _ in (end - popup.scroll)..list_rows {
                lines.push(Line::default());
            }
        }
    }

    if inner.height >= 3 {
        lines.push(footer_line(width, styles));
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn centered_rect(area: Rect, row_count: usize) -> Rect {
    let max_width = area.width.saturating_sub(4).max(1);
    let target_width = ((u32::from(area.width) * 84) / 100).clamp(48, 96);
    let width = to_u16(usize::try_from(target_width).unwrap_or(usize::MAX)).min(max_width);

    let max_height = ((u32::from(area.height) * 80) / 100).max(6);
    // 2 borders + header + column header + rows + footer
    let desired_height = row_count.saturating_add(5).max(8);
    let height = to_u16(desired_height)
        .min(to_u16(usize::try_from(max_height).unwrap_or(usize::MAX)))
        .min(area.height.saturating_sub(2).max(1));

    let x = area.x.saturating_add(area.width.saturating_sub(width) / 2);
    let y = area
        .y
        .saturating_add(area.height.saturating_sub(height) / 2);
    Rect::new(x, y, width, height)
}

fn header_line(popup: &Popup, visible_rows: usize, width: usize, styles: Styles) -> Line<'static> {
    let total = popup.rows.len();
    let range = if total == 0 || visible_rows == 0 {
        format!(" ({total})")
    } else {
        let start = popup.scroll + 1;
        let end = (popup.scroll + visible_rows).min(total);
        format!(" ({start}-{end} of {total})")
    };
    let title = format!("{}{range}", popup.title);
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

fn columns_header_line(
    columns: &[BrowserColumn],
    widths: &[usize],
    styles: Styles,
) -> Line<'static> {
    let mut spans = Vec::new();
    for (idx, (column, &col_width)) in columns.iter().zip(widths.iter()).enumerate() {
        if idx > 0 {
            spans.push(Span::raw(" ".repeat(COLUMN_GAP)));
        }
        spans.push(Span::styled(
            pad_cell(&column.title, col_width),
            styles.muted(),
        ));
    }
    Line::from(spans)
}

fn row_line(row: &PopupRow, widths: &[usize], styles: Styles) -> Line<'static> {
    let mut spans = Vec::new();
    for (idx, (cell, &col_width)) in row.cells.iter().zip(widths.iter()).enumerate() {
        if idx > 0 {
            spans.push(Span::raw(" ".repeat(COLUMN_GAP)));
        }
        let style = match idx {
            0 => styles.accent(),
            1 if row.custom => styles.info(),
            1 => styles.code_inline(),
            _ => styles.primary(),
        };
        spans.push(Span::styled(pad_cell(cell, col_width), style));
    }
    Line::from(spans)
}

fn footer_line(width: usize, styles: Styles) -> Line<'static> {
    let hint = "↑↓/jk scroll · PgUp/PgDn page · g/G top/bottom · Esc/q close · * custom";
    Line::from(Span::styled(truncate_to_width(hint, width), styles.muted()))
}

fn resolve_column_widths(columns: &[BrowserColumn], available: usize) -> Vec<usize> {
    if columns.is_empty() {
        return Vec::new();
    }
    let gaps = COLUMN_GAP.saturating_mul(columns.len().saturating_sub(1));
    let usable = available.saturating_sub(gaps);
    let mut fixed_total = 0usize;
    let mut fill_count = 0usize;
    for column in columns {
        match column.width {
            ColumnWidth::Fixed(w) => fixed_total += w,
            ColumnWidth::Fill => fill_count += 1,
        }
    }
    let remaining = usable.saturating_sub(fixed_total);
    let fill_width = remaining.checked_div(fill_count).unwrap_or(0);
    columns
        .iter()
        .map(|column| match column.width {
            ColumnWidth::Fixed(w) => w.min(usable),
            ColumnWidth::Fill => fill_width.max(8),
        })
        .collect()
}

fn pad_cell(text: &str, width: usize) -> String {
    let truncated = truncate_to_width(text, width);
    let pad = width.saturating_sub(truncated.width());
    format!("{truncated}{}", " ".repeat(pad))
}
