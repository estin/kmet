//! Interactive filterable list picker component for slash commands.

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
use crate::ui::symbols::Symbols;
use crate::ui::{to_u16, truncate_to_width};
use crate::widget::{EffortSlider, Picker, PickerItem, PickerState};

const FILTER_PREFIX: &str = "Filter: ";

pub(crate) fn draw(
    frame: &mut Frame,
    area: Rect,
    picker: &mut Picker,
    styles: Styles,
    symbols: &Symbols,
) {
    if picker.target == crate::widget::WidgetTarget::PromptCompletion {
        draw_prompt_completion(frame, area, picker, styles);
        return;
    }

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

    let slider_rows = usize::from(picker.effort.is_some());
    let list_rows = usize::from(inner.height).saturating_sub(2 + slider_rows);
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
        while lines.len() < 2 + list_rows {
            lines.push(Line::default());
        }
    }
    if let Some(slider) = &picker.effort
        && lines.len() < usize::from(inner.height)
    {
        lines.push(effort_line(slider, width, styles));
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

fn draw_prompt_completion(frame: &mut Frame, area: Rect, picker: &mut Picker, styles: Styles) {
    let outer_shift = picker.prompt_indent.saturating_sub(1).min(area.width);
    let available = area.width.saturating_sub(outer_shift);
    if available < 2 || area.height < 2 {
        return;
    }
    let content_width = match &picker.state {
        PickerState::Ready => picker
            .filtered
            .iter()
            .filter_map(|index| picker.items.get(*index))
            .map(|item| item.label.width())
            .max()
            .unwrap_or(0)
            .max(1),
        PickerState::Loading(message) => message.width().max(1),
        PickerState::Error(error) => error.width().max(1),
    };
    let width = to_u16(
        usize::from(available)
            .min(content_width.saturating_add(2))
            .max(2),
    );
    let area = Rect::new(
        area.x.saturating_add(outer_shift),
        area.y,
        width,
        area.height,
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(styles.border())
        .style(styles.background());
    let inner = block.inner(area);
    frame.render_widget(ratatui::widgets::Clear, area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let width = usize::from(inner.width);
    let height = usize::from(inner.height);
    let lines = match &picker.state {
        PickerState::Loading(message) => vec![Line::from(Span::styled(
            truncate_to_width(message, width),
            styles.muted(),
        ))],
        PickerState::Error(error) => vec![Line::from(Span::styled(
            truncate_to_width(error, width),
            styles.error(),
        ))],
        PickerState::Ready => {
            let rows = height.min(picker.filtered.len().max(1));
            picker.sync_scroll(rows);
            if picker.filtered.is_empty() {
                vec![Line::from(Span::styled(
                    truncate_to_width(&picker.empty_message, width),
                    styles.muted(),
                ))]
            } else {
                picker.filtered[picker.scroll..(picker.scroll + rows).min(picker.filtered.len())]
                    .iter()
                    .enumerate()
                    .filter_map(|(offset, &index)| {
                        picker.items.get(index).map(|item| {
                            prompt_item_line(
                                item,
                                picker.selection_active
                                    && picker.scroll + offset == picker.selected,
                                width,
                                styles,
                            )
                        })
                    })
                    .collect()
            }
        }
    };
    frame.render_widget(Paragraph::new(lines), inner);
}

fn prompt_item_line(
    item: &PickerItem,
    selected: bool,
    width: usize,
    styles: Styles,
) -> Line<'static> {
    let label = truncate_to_width(&item.label, width);
    Line::from(Span::styled(
        label,
        if selected {
            styles.accent()
        } else {
            styles.status_text()
        },
    ))
}

fn header_line(picker: &Picker, width: usize, styles: Styles) -> Line<'static> {
    let count = if matches!(picker.state, PickerState::Ready) {
        format!(" ({}/{})", picker.filtered.len(), picker.items.len())
    } else {
        String::new()
    };
    let header_title = format!("{}{count}", picker.title);
    let hint = if picker.effort.is_some() {
        "↑↓ choose · ←→ effort · Enter select · Esc close"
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

fn effort_line(slider: &EffortSlider, width: usize, styles: Styles) -> Line<'static> {
    let mut segments: Vec<(String, Style)> = vec![("Effort: ".to_string(), styles.muted())];
    for (index, level) in slider.levels.iter().enumerate() {
        if index > 0 {
            segments.push((" ─ ".to_string(), styles.muted()));
        }
        if index == slider.selected {
            segments.push((format!("[{}]", level.as_str()), styles.accent()));
        } else {
            segments.push((level.as_str().to_string(), styles.muted()));
        }
    }
    segments.push(("  ←/→".to_string(), styles.muted()));

    let mut spans = Vec::new();
    let mut remaining = width;
    for (text, style) in segments {
        if remaining == 0 {
            break;
        }
        let text_width = text.width();
        let rendered = truncate_to_width(&text, remaining);
        let rendered_width = rendered.width();
        if !rendered.is_empty() {
            spans.push(Span::styled(rendered, style));
            remaining -= rendered_width;
        }
        if rendered_width < text_width {
            break;
        }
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
        Span::styled(label, styles.status_text()),
    ];
    if let Some(detail) = detail {
        spans.push(Span::styled(detail, styles.muted()));
    }
    Line::from(spans)
}
