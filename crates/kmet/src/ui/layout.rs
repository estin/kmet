//! Screen regions and the shared horizontal inset.

use ratatui::layout::{Constraint, Layout, Margin, Rect};

/// Shared left/right text inset for conversation, composer and status line.
pub(crate) const HORIZONTAL_INSET: u16 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Regions {
    pub conversation: Rect,
    pub composer: Rect,
    pub status: Rect,
}

pub(crate) fn split(area: Rect, input_lines: u16) -> Regions {
    let composer_height = input_lines.clamp(1, 6).saturating_add(2);
    let [conversation, composer, status] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(composer_height),
        Constraint::Length(1),
    ])
    .areas(area);
    Regions {
        conversation,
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
