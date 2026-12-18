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

    let mut header_spans = vec![
        Span::styled(format!("{} ", symbols.assistant), styles.assistant_prefix()),
        Span::styled(description, styles.primary()),
        Span::styled(format!(" · {}", format_duration(duration)), styles.muted()),
    ];

    if !expanded {
        let output_lines = tool_output::line_count(&tool.output);
        if output_lines > 0 {
            let unit = if output_lines == 1 { "line" } else { "lines" };
            header_spans.push(Span::styled(
                format!(" · {} {output_lines} {unit}", symbols.collapsed),
                styles.muted(),
            ));
        }
        header_spans.push(Span::styled(" (ctrl+o expand)", styles.muted()));
        return Text::from(vec![Line::from(header_spans)]);
    }

    header_spans.push(Span::styled(" (ctrl+o collapse)", styles.muted()));
    let mut lines = vec![Line::from(header_spans)];

    let command_lines: Vec<&str> = tool.command.split('\n').collect();
    let first_prefix = format!("  {} $ ", symbols.last_branch);
    let continuation = "       ".to_string();
    for (index, command_line) in command_lines.iter().enumerate() {
        let prefix = if index == 0 {
            first_prefix.clone()
        } else {
            continuation.clone()
        };
        lines.push(Line::from(Span::styled(
            format!("{prefix}{command_line}"),
            styles.tool(),
        )));
    }

    let output_lines = tool_output::lines(&tool.output, &continuation, styles);
    lines.extend(output_lines);

    Text::from(lines)
}
