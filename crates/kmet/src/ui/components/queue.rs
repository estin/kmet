//! Full-pane widget for inspecting and managing queued user messages.

use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};

use crate::ui::layout::content_area;
use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;
use crate::ui::{to_u16, truncate_to_width};
use crate::widget::QueueWidget;

const POS_WIDTH: usize = 4;
const META_WIDTH: usize = 13;

pub(crate) fn draw(
    frame: &mut Frame,
    area: Rect,
    queue: &mut QueueWidget,
    styles: Styles,
    symbols: &Symbols,
) {
    let inner = content_area(area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    if queue.detail_open {
        draw_detail(frame, inner, queue, styles, symbols);
        return;
    }

    let width = usize::from(inner.width);
    let total_rows = usize::from(inner.height);
    let mut lines = Vec::with_capacity(total_rows);
    let title = format!("Queued messages ({})", queue.items.len());
    lines.push(Line::from(vec![
        Span::styled(format!("{} ", symbols.active), styles.prompt_prefix()),
        Span::styled(
            truncate_to_width(&title, width.saturating_sub(2)),
            styles.primary(),
        ),
    ]));

    let show_columns = total_rows >= 3;
    if show_columns {
        let header = format!(
            "{:>width$}  {}  {}",
            "Pos",
            truncate_to_width("Preview", width.saturating_sub(POS_WIDTH + META_WIDTH + 4)),
            "Details",
            width = POS_WIDTH.saturating_sub(1)
        );
        lines.push(Line::from(Span::styled(
            truncate_to_width(&header, width),
            styles.muted(),
        )));
    }

    let show_hint = total_rows >= 4;
    let used_top = lines.len();
    let footer_rows = usize::from(show_hint);
    let list_rows = total_rows.saturating_sub(used_top + footer_rows);
    if list_rows > 0 {
        queue.sync_scroll(list_rows);
        let preview_width = width.saturating_sub(POS_WIDTH + META_WIDTH + 4);
        for (index, item) in queue
            .items
            .iter()
            .enumerate()
            .skip(queue.scroll)
            .take(list_rows)
        {
            let selected = index == queue.selected;
            let position = format!(
                "{:>width$}  ",
                item.position,
                width = POS_WIDTH.saturating_sub(1)
            );
            let preview = format!("{}  ", truncate_to_width(&item.preview, preview_width));
            let meta = truncate_to_width(&item.meta, META_WIDTH);
            let row_text = truncate_to_width(&format!("{position}{preview}{meta}"), width);
            if selected {
                lines.push(Line::from(Span::styled(row_text, styles.picker_selected())));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(position, styles.status_text()),
                    Span::styled(preview, styles.primary()),
                    Span::styled(meta, styles.muted()),
                ]));
            }
        }
    }

    if show_hint {
        while lines.len() < total_rows.saturating_sub(1) {
            lines.push(Line::default());
        }
        let hint = "↑↓ move · Enter detail · d/Del remove · Ctrl+X clear · Esc close";
        lines.push(Line::from(Span::styled(
            truncate_to_width(hint, width),
            styles.muted(),
        )));
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_detail(
    frame: &mut Frame,
    inner: Rect,
    queue: &mut QueueWidget,
    styles: Styles,
    symbols: &Symbols,
) {
    let Some(item) = queue.selected_item() else {
        return;
    };
    let width = usize::from(inner.width);
    let total_rows = usize::from(inner.height);
    let title = format!(
        "Message #{} · queue position {} · {}",
        item.id, item.position, item.meta
    );
    let header = Line::from(vec![
        Span::styled(format!("{} ", symbols.active), styles.prompt_prefix()),
        Span::styled(
            truncate_to_width(&title, width.saturating_sub(2)),
            styles.primary(),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(header),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );

    let show_footer = total_rows >= 3;
    let footer_rows = u16::from(show_footer);
    let detail_height = inner.height.saturating_sub(1).saturating_sub(footer_rows);
    if detail_height > 0 {
        let detail_area = Rect::new(
            inner.x,
            inner.y.saturating_add(1),
            inner.width,
            detail_height,
        );
        let detail = Paragraph::new(item.detail.clone())
            .wrap(Wrap { trim: false })
            .scroll((to_u16(queue.detail_scroll), 0));
        frame.render_widget(detail, detail_area);
    }
    if show_footer {
        let hint = "↑↓/PgUp/PgDn scroll · Enter/Esc back";
        let footer = Line::from(Span::styled(truncate_to_width(hint, width), styles.muted()));
        frame.render_widget(
            Paragraph::new(footer),
            Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1),
        );
    }
}
