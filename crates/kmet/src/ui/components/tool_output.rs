//! Tool output lines with tree branches and collapse behavior.

use ratatui::text::{Line, Span};

use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;

/// Number of output lines shown before collapsing the rest.
pub(crate) const COLLAPSED_LINES: usize = 4;

pub(crate) fn lines(
    output: &str,
    expanded: bool,
    branch_prefix: &str,
    continuation: &str,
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
        .enumerate()
        .map(|(index, line)| {
            let prefix = if index == 0 {
                branch_prefix
            } else {
                continuation
            };
            Line::from(Span::styled(
                format!("{prefix}{line}"),
                styles.tool_output(),
            ))
        })
        .collect();

    if !expanded {
        let hidden = all.len().saturating_sub(visible_len);
        if hidden > 0 {
            lines.push(Line::from(Span::styled(
                format!(
                    "{continuation}{} +{hidden} lines · ctrl+o for full",
                    symbols.collapsed
                ),
                styles.tool_output(),
            )));
        }
    } else if all.len() > COLLAPSED_LINES {
        lines.push(Line::from(Span::styled(
            format!("{continuation}{} ctrl+o collapse", symbols.collapsed),
            styles.tool_output(),
        )));
    }
    lines
}
