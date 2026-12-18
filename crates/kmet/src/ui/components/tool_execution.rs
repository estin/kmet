//! Hierarchical tool execution and output rendering.

use std::time::Duration;

use ratatui::text::{Line, Span, Text};

use crate::ui::components::tool_output;
use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;
use crate::ui::{format_duration, truncate_to_width};
use crate::{ToolEntry, ToolStatus};

pub(crate) fn text(
    tool: &ToolEntry,
    expanded: bool,
    styles: Styles,
    symbols: &Symbols,
) -> Text<'static> {
    let duration = tool.duration.unwrap_or_else(|| {
        tool.started
            .map_or(Duration::ZERO, |started| started.elapsed())
    });
    let first_line = tool.command.split('\n').next().unwrap_or_default();
    let description = if first_line.trim().is_empty() {
        tool.name.clone()
    } else {
        format!(
            "{}: {}",
            tool.name,
            truncate_to_width(first_line.trim(), 64)
        )
    };

    let mut lines = vec![Line::from(vec![
        Span::styled(format!("{} ", symbols.assistant), styles.assistant_prefix()),
        Span::styled(description, styles.primary()),
        Span::styled(format!(" · {}", format_duration(duration)), styles.muted()),
    ])];

    let command_lines: Vec<&str> = tool.command.split('\n').collect();
    let command_prefix = format!("  {} $ ", symbols.branch);
    let continuation = format!("  {}    ", symbols.continuation);
    for (index, command_line) in command_lines.iter().enumerate() {
        let prefix = if index == 0 {
            command_prefix.clone()
        } else {
            continuation.clone()
        };
        lines.push(Line::from(Span::styled(
            format!("{prefix}{command_line}"),
            styles.tool(),
        )));
    }

    let output_lines = tool_output::lines(&tool.output, expanded, &continuation, styles, symbols);
    let total_output_lines = if tool.output.is_empty() {
        0
    } else {
        tool.output.trim_end_matches(['\n', '\r']).lines().count()
    };
    lines.extend(output_lines);

    let (status_symbol, status_label, status_style) = match tool.status {
        ToolStatus::Running => (symbols.active, "running", styles.accent()),
        ToolStatus::Completed => (symbols.success, "completed", styles.success()),
        ToolStatus::Failed => (symbols.failure, "failed", styles.error()),
    };
    let collapse_hint = if expanded && total_output_lines > tool_output::COLLAPSED_LINES {
        " · ctrl+o collapse"
    } else {
        ""
    };
    lines.push(Line::from(vec![
        Span::styled(format!("  {} ", symbols.last_branch), styles.muted()),
        Span::styled(
            format!("{status_symbol} {status_label}{collapse_hint}"),
            status_style,
        ),
    ]));

    Text::from(lines)
}
