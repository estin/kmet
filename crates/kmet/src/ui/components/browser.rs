//! Generalized full-pane list browser component for slash commands.

use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

use crate::ui::layout::content_area;
use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;
use crate::ui::{to_u16, truncate_to_width};
use crate::widget::{
    Browser, BrowserColumn, BrowserItem, BrowserMode, BrowserState, ColumnWidth, WidgetTarget,
};

const COLUMN_GAP: usize = 2;
const PREFIX_WIDTH: usize = 4;

pub(crate) fn draw(
    frame: &mut Frame,
    area: Rect,
    browser: &mut Browser,
    styles: Styles,
    symbols: &Symbols,
) {
    browser.row_bounds.clear();
    let inner = content_area(area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let top_pad = u16::from(inner.height > 6);
    let content = Rect::new(
        inner.x,
        inner.y.saturating_add(top_pad),
        inner.width,
        inner.height.saturating_sub(top_pad),
    );
    if content.height == 0 {
        return;
    }

    let width = usize::from(content.width);
    let total_rows = usize::from(content.height);
    let mut lines = Vec::with_capacity(total_rows);
    lines.push(header_line(browser, width, styles));

    match &browser.state {
        BrowserState::Loading(message) => {
            lines.push(Line::from(vec![
                Span::styled(format!("{} ", symbols.active), styles.muted()),
                Span::styled(
                    truncate_to_width(message, width.saturating_sub(2)),
                    styles.muted(),
                ),
            ]));
            frame.render_widget(Paragraph::new(lines), content);
            return;
        }
        BrowserState::Error(error) => {
            lines.push(Line::from(Span::styled(
                truncate_to_width(error, width),
                styles.error(),
            )));
            frame.render_widget(Paragraph::new(lines), content);
            return;
        }
        BrowserState::Ready => {}
    }

    if total_rows >= 2 {
        lines.push(query_line(browser, width, styles));
    }

    let col_widths = resolve_column_widths(&browser.columns, width.saturating_sub(PREFIX_WIDTH));
    let show_column_headers = !col_widths.is_empty() && total_rows >= 4;
    if show_column_headers {
        lines.push(column_header_line(&browser.columns, &col_widths, styles));
    }

    let show_footer = total_rows >= 6;
    let used_top = lines.len();
    let footer_rows = usize::from(show_footer);
    let body_rows = total_rows.saturating_sub(used_top + footer_rows);

    if body_rows > 0 {
        push_body_lines(
            &mut lines,
            browser,
            &col_widths,
            body_rows,
            content.y,
            width,
            styles,
            symbols,
        );
    }

    if show_footer {
        while lines.len() < total_rows.saturating_sub(1) {
            lines.push(Line::default());
        }
        let detail = if let Some(item) = browser.hovered_item() {
            item.hover_detail
                .clone()
                .or_else(|| item.detail.clone())
                .unwrap_or_default()
        } else {
            browser
                .selected_item()
                .and_then(|item| item.detail.clone())
                .unwrap_or_default()
        };
        lines.push(Line::from(Span::styled(
            truncate_to_width(&detail, width),
            styles.muted(),
        )));
    }

    frame.render_widget(Paragraph::new(lines), content);
}

#[allow(clippy::too_many_arguments)]
fn push_body_lines(
    lines: &mut Vec<Line<'static>>,
    browser: &mut Browser,
    col_widths: &[usize],
    body_rows: usize,
    content_y: u16,
    width: usize,
    styles: Styles,
    symbols: &Symbols,
) {
    if let Some(error) = &browser.search_error {
        lines.push(Line::from(Span::styled(
            truncate_to_width(error, width),
            styles.error(),
        )));
        return;
    }
    if browser.visible_len() == 0 {
        let empty = if browser.is_showing_search_results() {
            &browser.search_empty_message
        } else {
            &browser.empty_message
        };
        lines.push(Line::from(Span::styled(
            truncate_to_width(empty, width),
            styles.muted(),
        )));
        return;
    }

    let rows_per_item = if browser.is_showing_search_results() && body_rows >= 2 {
        2
    } else {
        1
    };
    let viewport_items = (body_rows / rows_per_item).max(1);
    browser.sync_scroll(viewport_items);
    let end = (browser.scroll + viewport_items).min(browser.visible_len());
    for position in browser.scroll..end {
        if let Some(item) = browser.visible_item(position) {
            let is_selected = position == browser.selected;
            let top = content_y.saturating_add(to_u16(lines.len()));
            lines.push(item_row(
                item,
                col_widths,
                is_selected,
                width,
                styles,
                symbols,
            ));
            let mut span = 1u16;
            if rows_per_item == 2
                && let Some(subtitle) = &item.subtitle
            {
                lines.push(subtitle_row(subtitle, is_selected, width, styles));
                span = span.saturating_add(1);
            }
            browser
                .row_bounds
                .push((item.value.clone(), top, top.saturating_add(span)));
        }
    }
}

fn header_line(browser: &Browser, width: usize, styles: Styles) -> Line<'static> {
    let count = if !matches!(browser.state, BrowserState::Ready) {
        String::new()
    } else if browser.is_showing_search_results() {
        let matches = browser.visible_len();
        let noun = if matches == 1 { "match" } else { "matches" };
        format!(" ({matches} {noun})")
    } else {
        format!(" ({}/{})", browser.visible_len(), browser.items.len())
    };
    let header_title = format!("{}{count}", browser.title);
    let hint = if browser.supports_search && browser.target == WidgetTarget::Session {
        "Tab mode · ↑↓ move · Enter select · Ctrl+A archive · Esc close"
    } else if browser.supports_search {
        "Tab mode · ↑↓ move · Enter select · Esc close"
    } else {
        "↑↓ move · Enter select · Esc close"
    };
    let mut spans = vec![Span::styled(
        truncate_to_width(&header_title, width),
        styles.prompt_prefix(),
    )];
    let title_width = spans[0].content.width();
    if width > title_width + hint.width() + 2 {
        let gap = width - title_width - hint.width();
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(hint.to_string(), styles.muted()));
    }
    Line::from(spans)
}

fn query_line(browser: &Browser, width: usize, styles: Styles) -> Line<'static> {
    let (prefix, prefix_style, placeholder) = if browser.supports_search {
        match browser.mode {
            BrowserMode::Filter => ("[Filter] ", styles.prompt_prefix(), "Type to filter..."),
            BrowserMode::Search => (
                "[Content] ",
                styles.prompt_prefix(),
                "Type to search content...",
            ),
        }
    } else {
        ("Filter: ", styles.muted(), "Type to filter...")
    };

    let available = width.saturating_sub(prefix.width());
    let mut spans = vec![Span::styled(prefix.to_string(), prefix_style)];
    if browser.query.is_empty() {
        let mut chars = placeholder.chars();
        if let Some(first) = chars.next()
            && available > 0
        {
            spans.push(Span::styled(first.to_string(), styles.prompt_cursor()));
            let rest: String = chars.collect();
            if available > 1 {
                spans.push(Span::styled(
                    truncate_to_width(&rest, available.saturating_sub(1)),
                    styles.prompt_placeholder(),
                ));
            }
        }
    } else {
        let query_width = available.saturating_sub(1);
        let visible_query = truncate_to_width(&browser.query, query_width);
        spans.push(Span::styled(visible_query, styles.primary()));
        if available > 0 {
            spans.push(Span::styled(" ".to_string(), styles.prompt_cursor()));
        }
    }
    Line::from(spans)
}

fn resolve_column_widths(columns: &[BrowserColumn], available: usize) -> Vec<usize> {
    if columns.is_empty() || available == 0 {
        return Vec::new();
    }

    let min_fill = 12usize;
    let mut included = 0usize;
    let mut fixed_total = 0usize;
    let mut fill_count = 0usize;

    for (index, column) in columns.iter().enumerate() {
        let gap = if index == 0 { 0 } else { COLUMN_GAP };
        let needed = match column.width {
            ColumnWidth::Fixed(width) => width,
            ColumnWidth::Fill => min_fill,
        };
        let next_min = fixed_total + fill_count * min_fill + gap + needed;
        if index > 0 && next_min > available {
            break;
        }
        included += 1;
        match column.width {
            ColumnWidth::Fixed(width) => fixed_total += width,
            ColumnWidth::Fill => fill_count += 1,
        }
    }

    let gaps = included.saturating_sub(1) * COLUMN_GAP;
    let remaining_for_fill = available.saturating_sub(fixed_total + gaps);
    let fill_each = remaining_for_fill
        .checked_div(fill_count)
        .map_or(0, |each| each.max(1));
    let mut fill_extra = remaining_for_fill.checked_rem(fill_count).unwrap_or(0);

    columns
        .iter()
        .take(included)
        .map(|column| match column.width {
            ColumnWidth::Fixed(width) => width.min(available),
            ColumnWidth::Fill => {
                let extra = usize::from(fill_extra > 0);
                fill_extra = fill_extra.saturating_sub(1);
                fill_each + extra
            }
        })
        .collect()
}

fn column_header_line(
    columns: &[BrowserColumn],
    widths: &[usize],
    styles: Styles,
) -> Line<'static> {
    let mut text = " ".repeat(PREFIX_WIDTH);
    for (index, (&col_width, column)) in widths.iter().zip(columns.iter()).enumerate() {
        if index > 0 {
            text.push_str(&" ".repeat(COLUMN_GAP));
        }
        text.push_str(&pad_cell(&column.title, col_width));
    }
    Line::from(Span::styled(text, styles.muted()))
}

fn item_row(
    item: &BrowserItem,
    col_widths: &[usize],
    is_selected: bool,
    width: usize,
    styles: Styles,
    symbols: &Symbols,
) -> Line<'static> {
    let cursor_mark = if is_selected {
        format!("{} ", symbols.prompt)
    } else {
        "  ".to_string()
    };
    let active_mark = if item.active {
        format!("{} ", symbols.success)
    } else {
        "  ".to_string()
    };

    if is_selected {
        let mut text = format!("{cursor_mark}{active_mark}");
        append_cells(&mut text, &item.cells, col_widths);
        let pad = width.saturating_sub(text.width());
        if pad > 0 {
            text.push_str(&" ".repeat(pad));
        }
        return Line::from(Span::styled(text, styles.picker_selected()));
    }

    let mut spans = vec![
        Span::styled(cursor_mark, styles.muted()),
        Span::styled(
            active_mark,
            if item.active {
                styles.prompt_prefix()
            } else {
                styles.muted()
            },
        ),
    ];

    for (index, &col_width) in col_widths.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" ".repeat(COLUMN_GAP)));
        }
        let cell = item.cells.get(index).map_or("", String::as_str);
        let style = if index == 0 {
            styles.status_text()
        } else {
            styles.muted()
        };
        spans.push(Span::styled(pad_cell(cell, col_width), style));
    }
    Line::from(spans)
}

fn subtitle_row(subtitle: &str, is_selected: bool, width: usize, styles: Styles) -> Line<'static> {
    let indent = " ".repeat(PREFIX_WIDTH);
    let body = truncate_to_width(subtitle, width.saturating_sub(PREFIX_WIDTH));
    let mut text = format!("{indent}{body}");
    if is_selected {
        let pad = width.saturating_sub(text.width());
        if pad > 0 {
            text.push_str(&" ".repeat(pad));
        }
        return Line::from(Span::styled(text, styles.prompt_active_text()));
    }
    Line::from(Span::styled(text, styles.muted()))
}

fn append_cells(out: &mut String, cells: &[String], col_widths: &[usize]) {
    for (index, &col_width) in col_widths.iter().enumerate() {
        if index > 0 {
            out.push_str(&" ".repeat(COLUMN_GAP));
        }
        let cell = cells.get(index).map_or("", String::as_str);
        out.push_str(&pad_cell(cell, col_width));
    }
}

fn pad_cell(text: &str, width: usize) -> String {
    let truncated = truncate_to_width(text, width);
    let pad = width.saturating_sub(truncated.width());
    if pad == 0 {
        truncated
    } else {
        format!("{truncated}{}", " ".repeat(pad))
    }
}
