//! Tool output lines with collapse and expand behavior.

use ratatui::text::{Line, Span};

use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;

pub(crate) const COLLAPSED_LINES: usize = 4;

pub(crate) fn lines(
    output: &str,
    expanded: bool,
    prefix: &str,
    styles: Styles,
    symbols: &Symbols,
) -> Vec<Line<'static>> {
    if output.is_empty() {
        return Vec::new();
    }
    let all: Vec<&str> = output.trim_end_matches(['\n', '\r']).split('\n').collect();
    let visible_len = if expanded {
        all.len()
    } else {
        all.len().min(COLLAPSED_LINES)
    };

    let mut lines: Vec<Line<'static>> = all
        .iter()
        .take(visible_len)
        .map(|line| {
            Line::from(Span::styled(
                format!("{prefix}{line}"),
                styles.tool_output(),
            ))
        })
        .collect();

    let hidden = all.len().saturating_sub(lines.len());
    if !expanded && hidden > 0 {
        lines.push(Line::from(Span::styled(
            format!(
                "{prefix}{} +{hidden} lines · ctrl+o for full",
                symbols.collapsed
            ),
            styles.tool_output(),
        )));
    } else if expanded && all.len() > COLLAPSED_LINES {
        lines.push(Line::from(Span::styled(
            format!("{prefix}{} ctrl+o collapse", symbols.collapsed),
            styles.tool_output(),
        )));
    }
    lines
}
