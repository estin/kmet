//! Tool output lines rendering.

use ratatui::text::{Line, Span};

use crate::ui::styles::Styles;

pub(crate) fn line_count(output: &str) -> usize {
    if output.is_empty() {
        return 0;
    }
    output.trim_end_matches(['\n', '\r']).split('\n').count()
}

pub(crate) fn lines(output: &str, prefix: &str, styles: Styles) -> Vec<Line<'static>> {
    if output.is_empty() {
        return Vec::new();
    }
    output
        .trim_end_matches(['\n', '\r'])
        .split('\n')
        .map(|line| {
            Line::from(Span::styled(
                format!("{prefix}{line}"),
                styles.tool_output(),
            ))
        })
        .collect()
}
