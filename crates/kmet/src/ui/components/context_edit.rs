//! Collapsible context edit/compaction notice rendering.

use ratatui::text::{Line, Span, Text};

use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;

pub(crate) fn text(
    summary: &str,
    details: &[String],
    expanded: bool,
    styles: Styles,
    symbols: &Symbols,
) -> Text<'static> {
    let mut header_spans = vec![Span::styled(
        format!("{} {summary}", symbols.active),
        styles.info(),
    )];
    if !details.is_empty() {
        let action = if expanded {
            "ctrl+o collapse"
        } else {
            "ctrl+o expand"
        };
        header_spans.push(Span::styled(format!(" ({action})"), styles.muted()));
    }

    let mut lines = vec![Line::from(header_spans)];
    if expanded {
        for detail in details {
            lines.push(Line::from(Span::styled(
                format!("  {detail}"),
                styles.muted(),
            )));
        }
    }
    Text::from(lines)
}
