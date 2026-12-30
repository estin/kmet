//! Render the active learning dialog.

use ratatui::{
    Frame,
    layout::Rect,
    text::Line,
    widgets::{Block, Clear, Padding, Paragraph, Wrap},
};

use crate::{dialog::Dialog, ui::styles::Styles};

pub(crate) fn draw(frame: &mut Frame, dialog: &mut Dialog, styles: Styles) {
    let area = frame.area();
    let width = area.width.saturating_sub(2).min(76);
    let (title, text, options) = dialog.content();
    let wrap = Wrap { trim: false };
    let body = Paragraph::new(text.to_owned())
        .style(styles.primary())
        .wrap(wrap);
    let inner_width = width.saturating_sub(4);
    if inner_width < 4 || area.height < 8 {
        return;
    }
    let text_height = u16::try_from(body.line_count(inner_width)).unwrap_or(u16::MAX);
    let height = text_height
        .saturating_add(u16::try_from(options.len()).unwrap_or_default() + 5)
        .min(area.height.saturating_sub(2));
    let modal = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, modal);
    let block = Block::bordered()
        .title(title)
        .padding(Padding::horizontal(1))
        .border_style(styles.border())
        .style(styles.background());
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    let list_height = u16::try_from(options.len())
        .unwrap_or_default()
        .min(inner.height - 2);
    let body_height = inner.height - list_height - 1;
    let selected = dialog.selected();
    let first = selected
        .saturating_add(1)
        .saturating_sub(usize::from(list_height));
    for (row, (index, option)) in options
        .into_iter()
        .enumerate()
        .skip(first)
        .take(usize::from(list_height))
        .enumerate()
    {
        let (prefix, style) = if index == selected {
            ("> ", styles.selection())
        } else {
            ("  ", styles.primary())
        };
        frame.render_widget(
            Paragraph::new(format!("{prefix}{option}")).style(style),
            Rect::new(
                inner.x,
                inner.y + body_height + u16::try_from(row).unwrap_or_default(),
                inner.width,
                1,
            ),
        );
    }
    let hint = if list_height == 0 {
        "Enter reveal | Esc cancel | PgUp/PgDn scroll"
    } else {
        "Up/Down move | Enter select | Esc cancel | PgUp/PgDn scroll"
    };
    frame.render_widget(
        Paragraph::new(Line::styled(hint, styles.muted())),
        Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
    );
    let scroll = dialog.scroll(text_height.saturating_sub(body_height));
    frame.render_widget(
        body.scroll((scroll, 0)),
        Rect::new(inner.x, inner.y, inner.width, body_height),
    );
}
