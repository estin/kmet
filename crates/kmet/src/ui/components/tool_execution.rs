//! Hierarchical tool execution and output rendering.

use std::time::Duration;

use ratatui::text::{Line, Span, Text};

use crate::ToolEntry;
use crate::ui::components::tool_output;
use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;
use crate::ui::{format_duration, truncate_to_width};

pub(crate) fn text(
    tool: &ToolEntry,
    expanded: bool,
    is_last: bool,
    styles: Styles,
    symbols: &Symbols,
) -> Text<'static> {
    let duration = tool.duration.unwrap_or_else(|| {
        if is_last {
            tool.started
                .map_or(Duration::ZERO, |started| started.elapsed())
        } else {
            Duration::ZERO
        }
    });
    let command_lines: Vec<&str> = if tool.command.is_empty() {
        vec![""]
    } else {
        tool.command.lines().collect()
    };
    let first_line = command_lines.first().copied().unwrap_or_default();
    let summary = tool
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|summary| !summary.is_empty());
    let description = if let Some(summary) = summary {
        let text = if expanded {
            summary.to_string()
        } else {
            truncate_to_width(summary, 72)
        };
        format!("{}: {}", tool.name, text)
    } else if first_line.trim().is_empty() {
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

    let command_prefix = format!("  {} $ ", symbols.last_branch);
    let command_continuation = "       ";
    if expanded {
        for (index, command_line) in command_lines.iter().enumerate() {
            let prefix = if index == 0 {
                command_prefix.as_str()
            } else {
                command_continuation
            };
            lines.push(Line::from(Span::styled(
                format!("{prefix}{command_line}"),
                styles.tool(),
            )));
        }
    } else {
        let mut preview = first_line.trim().to_string();
        if command_lines.len() > 1 {
            preview.push_str(" …");
        }
        lines.push(Line::from(Span::styled(
            format!("{command_prefix}{preview}"),
            styles.tool(),
        )));
    }

    let output_prefix = format!("  {} ", symbols.last_branch);
    let output_continuation = "     ";
    let output_lines = tool_output::lines(
        &tool.output,
        expanded,
        &output_prefix,
        output_continuation,
        styles,
        symbols,
    );
    lines.extend(output_lines);

    Text::from(lines)
}
