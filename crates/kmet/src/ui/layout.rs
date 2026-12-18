//! Screen regions and the shared horizontal inset.

use ratatui::layout::{Constraint, Layout, Margin, Rect};

/// Shared left/right text inset for conversation, composer and status line.
pub(crate) const HORIZONTAL_INSET: u16 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Regions {
    pub conversation: Rect,
    pub action: Option<Rect>,
    pub widget: Option<Rect>,
    pub composer: Rect,
    pub status: Rect,
}

pub(crate) fn split(
    area: Rect,
    input_lines: u16,
    widget_height: u16,
    show_action: bool,
) -> Regions {
    let composer_height = input_lines.clamp(1, 6).saturating_add(2);
    let action_height = u16::from(show_action && area.height > composer_height + 2);
    let max_widget = area
        .height
        .saturating_sub(composer_height)
        .saturating_sub(action_height)
        .saturating_sub(1)
        .saturating_sub(3);
    let widget_height = widget_height.min(max_widget);
    let [conversation, action, widget, composer, status] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(action_height),
        Constraint::Length(widget_height),
        Constraint::Length(composer_height),
        Constraint::Length(1),
    ])
    .areas(area);
    Regions {
        conversation,
        action: (action_height > 0).then_some(action),
        widget: (widget_height > 0).then_some(widget),
        composer,
        status,
    }
}

pub(crate) fn content_area(area: Rect) -> Rect {
    area.inner(Margin {
        horizontal: HORIZONTAL_INSET,
        vertical: 0,
    })
}
