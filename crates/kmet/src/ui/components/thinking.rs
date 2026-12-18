//! Collapsible thinking summary rendering.

use std::time::Duration;

use ratatui::text::{Line, Span, Text};

use crate::ui::format_duration;
use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;

pub(crate) fn text(
    summary: &str,
    duration: Option<Duration>,
    expanded: bool,
    styles: Styles,
    symbols: &Symbols,
) -> Text<'static> {
    let duration_text = duration.map_or_else(String::new, |duration| {
        format!(" for {}", format_duration(duration))
    });
    let action = if expanded {
        "ctrl+o collapse"
    } else {
        "ctrl+o expand"
    };
    let header = format!("{} Thought{duration_text} ({action})", symbols.thinking);

    let mut lines = vec![Line::from(Span::styled(header, styles.thinking()))];
    if expanded {
        for line in summary.lines() {
            lines.push(Line::from(Span::styled(
                format!("  {line}"),
                styles.thinking(),
            )));
        }
    }
    Text::from(lines)
}
