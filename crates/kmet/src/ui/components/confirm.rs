//! Centered confirmation modal for destructive actions.

use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Padding, Paragraph, Wrap},
};

use crate::ui::styles::Styles;

pub(crate) fn draw(frame: &mut Frame, area: Rect, title: &str, question: &str, styles: Styles) {
    let max_width = area.width.saturating_sub(4).max(1);
    let preferred_width = ((u32::from(area.width) * 60) / 100).clamp(40, 72);
    let width = u16::try_from(preferred_width)
        .unwrap_or(u16::MAX)
        .min(max_width);
    if width < 8 {
        return;
    }
    let inner_width = width.saturating_sub(4).max(1);
    let question_lines = Paragraph::new(question)
        .wrap(Wrap { trim: false })
        .line_count(inner_width);
    let inner_height = question_lines.saturating_add(4).max(5);
    let height = u16::try_from(inner_height)
        .unwrap_or(u16::MAX)
        .saturating_add(2)
        .min(area.height.saturating_sub(2).max(1));
    if height < 5 {
        return;
    }
    let modal = Rect::new(
        area.x.saturating_add(area.width.saturating_sub(width) / 2),
        area.y
            .saturating_add(area.height.saturating_sub(height) / 2),
        width,
        height,
    );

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

    let lines = vec![
        Line::from(Span::styled(title.to_string(), styles.prompt_prefix())),
        Line::default(),
        Line::from(Span::styled(question.to_string(), styles.primary())),
        Line::default(),
        Line::from(Span::styled(
            "Enter/y confirm · Esc/n cancel",
            styles.muted(),
        )),
    ];
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}
