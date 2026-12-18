//! Interactive filterable list picker component for slash commands.

use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::{Block, Borders, Padding, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::ui::layout::HORIZONTAL_INSET;
use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;
use crate::ui::{to_u16, truncate_to_width};
use crate::widget::{Picker, PickerItem, PickerState};

const FILTER_PREFIX: &str = "Filter: ";

pub(crate) fn draw(
    frame: &mut Frame,
    area: Rect,
    picker: &mut Picker,
    styles: Styles,
    symbols: &Symbols,
) {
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
    let mut lines = Vec::with_capacity(usize::from(inner.height));
    lines.push(header_line(picker, width, styles));

    match &picker.state {
        PickerState::Loading(message) => {
            lines.push(Line::from(vec![
                Span::styled(format!("{} ", symbols.active), styles.muted()),
                Span::styled(
                    truncate_to_width(message, width.saturating_sub(2)),
                    styles.muted(),
                ),
            ]));
            frame.render_widget(Paragraph::new(lines), inner);
            return;
        }
        PickerState::Error(error) => {
            lines.push(Line::from(Span::styled(
                truncate_to_width(error, width),
                styles.error(),
            )));
            frame.render_widget(Paragraph::new(lines), inner);
            return;
        }
        PickerState::Ready => {}
    }

    lines.push(filter_line(&picker.filter, width, styles));

    let list_rows = usize::from(inner.height).saturating_sub(2);
    if list_rows > 0 {
        if picker.filtered.is_empty() {
            lines.push(Line::from(Span::styled(
                truncate_to_width(&picker.empty_message, width),
                styles.muted(),
            )));
        } else {
            picker.sync_scroll(list_rows);
            let end = (picker.scroll + list_rows).min(picker.filtered.len());
            for (offset, &item_index) in picker.filtered[picker.scroll..end].iter().enumerate() {
                if let Some(item) = picker.items.get(item_index) {
                    let is_selected = picker.scroll + offset == picker.selected;
                    lines.push(item_line(item, is_selected, width, styles, symbols));
                }
            }
        }
    }

    frame.render_widget(Paragraph::new(lines), inner);

    if inner.height >= 2 {
        let cursor_col = FILTER_PREFIX.width().saturating_add(picker.filter.width());
        let cursor_x = inner
            .x
            .saturating_add(to_u16(cursor_col))
            .min(inner.right().saturating_sub(1));
        let cursor_y = inner.y.saturating_add(1);
        frame.set_cursor_position((cursor_x, cursor_y));
    }
}

fn header_line(picker: &Picker, width: usize, styles: Styles) -> Line<'static> {
    let count = if matches!(picker.state, PickerState::Ready) {
        format!(" ({}/{})", picker.filtered.len(), picker.items.len())
    } else {
        String::new()
    };
    let header_title = format!("{}{count}", picker.title);
    let hint = "↑↓ move · Enter select · Esc close";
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

fn filter_line(filter: &str, width: usize, styles: Styles) -> Line<'static> {
    if filter.is_empty() {
        Line::from(vec![
            Span::styled(FILTER_PREFIX.to_string(), styles.muted()),
            Span::styled("Type to filter...".to_string(), styles.prompt_placeholder()),
        ])
    } else {
        Line::from(vec![
            Span::styled(FILTER_PREFIX.to_string(), styles.muted()),
            Span::styled(
                truncate_to_width(filter, width.saturating_sub(FILTER_PREFIX.width())),
                styles.primary(),
            ),
        ])
    }
}

fn item_line(
    item: &PickerItem,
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
    let prefix_width = cursor_mark.width() + active_mark.width();
    let remaining = width.saturating_sub(prefix_width);
    let label = truncate_to_width(&item.label, remaining);
    let detail = item.detail.as_deref().and_then(|detail| {
        let sep = "  ";
        let left = remaining.saturating_sub(label.width() + sep.width());
        if left < 4 {
            None
        } else {
            Some(format!("{sep}{}", truncate_to_width(detail, left)))
        }
    });

    if is_selected {
        let mut text = format!("{cursor_mark}{active_mark}{label}");
        if let Some(detail) = detail {
            text.push_str(&detail);
        }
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
        Span::styled(label, styles.primary()),
    ];
    if let Some(detail) = detail {
        spans.push(Span::styled(detail, styles.muted()));
    }
    Line::from(spans)
}
