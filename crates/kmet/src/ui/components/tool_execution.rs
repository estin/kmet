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

/// One-line summary for a run of consecutive tool calls in focus mode.
pub(crate) fn focus_group(
    tools: &[&ToolEntry],
    styles: Styles,
    symbols: &Symbols,
) -> Text<'static> {
    let mut total = Duration::ZERO;
    let mut failed = 0usize;
    let mut running: Option<(&ToolEntry, Duration)> = None;
    for tool in tools {
        if tool.status == ToolStatus::Running {
            let elapsed = tool.duration.unwrap_or_else(|| {
                tool.started
                    .map_or(Duration::ZERO, |started| started.elapsed())
            });
            if running.is_none() {
                running = Some((tool, elapsed));
            }
            // Keep the aggregate timer stable until the running command ends.
            continue;
        }
        total += tool.duration.unwrap_or(Duration::ZERO);
        match tool.status {
            ToolStatus::Failed => failed += 1,
            ToolStatus::Completed | ToolStatus::Running => {}
        }
    }
    let name = tools.first().map_or("Tool", |tool| tool.name.as_str());
    let count = tools.len();
    let call_word = if count == 1 { "call" } else { "calls" };
    let mut header = vec![
        Span::styled(format!("{} ", symbols.assistant), styles.assistant_prefix()),
        Span::styled(format!("{name}: {count} {call_word}"), styles.primary()),
        Span::styled(format!(" · {}", format_duration(total)), styles.muted()),
    ];
    if let Some((_, elapsed)) = running {
        header.push(Span::styled(
            format!(" · running {}", format_duration(elapsed)),
            styles.muted(),
        ));
    }
    if failed > 0 {
        header.push(Span::styled(format!(" · {failed} failed"), styles.muted()));
    }

    let mut lines = vec![Line::from(header)];
    // Keep the command row in both running and completed states so the
    // focus group height does not change on every short tool call.
    let command_tool = running
        .map(|(tool, _)| tool)
        .or_else(|| tools.last().copied());
    if let Some(tool) = command_tool {
        let first_line = tool.command.lines().next().unwrap_or_default().trim();
        lines.push(Line::from(Span::styled(
            format!("  {} $ {first_line}", symbols.last_branch),
            styles.tool(),
        )));
    }
    lines.push(Line::from(Span::styled(
        format!("  {} ctrl+o for full", symbols.collapsed),
        styles.tool_output(),
    )));
    Text::from(lines)
}
