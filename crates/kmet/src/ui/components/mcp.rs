//! Full-pane widget for inspecting MCP servers, their tools, and disconnecting them.

use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::Paragraph,
};

use crate::ui::layout::content_area;
use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;
use crate::ui::truncate_to_width;
use crate::widget::{McpServerItem, McpWidget};

pub(crate) fn draw(
    frame: &mut Frame,
    area: Rect,
    widget: &mut McpWidget,
    styles: Styles,
    symbols: &Symbols,
) {
    let inner = content_area(area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    if widget.detail_open {
        draw_detail(frame, inner, widget, styles, symbols);
    } else {
        draw_list(frame, inner, widget, styles, symbols);
    }
}

fn draw_list(
    frame: &mut Frame,
    inner: Rect,
    widget: &mut McpWidget,
    styles: Styles,
    symbols: &Symbols,
) {
    let width = usize::from(inner.width);
    let total_rows = usize::from(inner.height);
    let mut lines = Vec::with_capacity(total_rows);
    let title = format!("MCP servers ({})", widget.items.len());
    lines.push(Line::from(vec![
        Span::styled(format!("{} ", symbols.active), styles.prompt_prefix()),
        Span::styled(
            truncate_to_width(&title, width.saturating_sub(2)),
            styles.primary(),
        ),
    ]));

    let show_columns = total_rows >= 3;
    if show_columns {
        lines.push(Line::from(Span::styled(
            truncate_to_width("  Name              Status          Tools", width),
            styles.muted(),
        )));
    }
    let show_hint = total_rows >= 4;
    let used_top = lines.len();
    let footer_rows = usize::from(show_hint);
    let list_rows = total_rows.saturating_sub(used_top + footer_rows);
    if list_rows > 0 {
        widget.sync_scroll(list_rows);
        for (index, item) in widget
            .items
            .iter()
            .enumerate()
            .skip(widget.scroll)
            .take(list_rows)
        {
            let selected = index == widget.selected;
            lines.push(server_row(item, selected, width, styles));
        }
    }
    if show_hint {
        while lines.len() < total_rows.saturating_sub(1) {
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(
            truncate_to_width("↑↓ move · Enter tools · Esc close", width),
            styles.muted(),
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn server_row(item: &McpServerItem, selected: bool, width: usize, styles: Styles) -> Line<'static> {
    let dot = if item.connected { "●" } else { "○" };
    let dot_style = if item.connected {
        styles.success()
    } else {
        styles.muted()
    };
    let status = if item.connected {
        "connected"
    } else {
        "disconnected"
    };
    let tools = format!("{} tools", item.tools.len());
    let prefix_width = 2;
    let status_width = 14;
    let tools_width = tools.chars().count();
    let name_width = width.saturating_sub(prefix_width + status_width + tools_width + 4);
    let name = truncate_to_width(&item.name, name_width);
    let name_style = if selected {
        styles.picker_selected()
    } else {
        styles.primary()
    };
    let status_style = if selected {
        styles.picker_selected()
    } else if item.connected {
        styles.status_text()
    } else {
        styles.muted()
    };
    let tools_style = if selected {
        styles.picker_selected()
    } else {
        styles.muted()
    };
    Line::from(vec![
        Span::styled(format!("{dot} "), dot_style),
        Span::styled(format!("{name:<name_width$}"), name_style),
        Span::raw("  "),
        Span::styled(format!("{status:<status_width$}"), status_style),
        Span::raw("  "),
        Span::styled(tools, tools_style),
    ])
}

fn draw_detail(
    frame: &mut Frame,
    inner: Rect,
    widget: &mut McpWidget,
    styles: Styles,
    symbols: &Symbols,
) {
    let Some(item) = widget.selected_item() else {
        return;
    };
    let width = usize::from(inner.width);
    let total_rows = usize::from(inner.height);
    let dot = if item.connected { "●" } else { "○" };
    let state = if item.connected {
        "connected"
    } else {
        "disconnected"
    };
    let title = format!("MCP server {} · {dot} {state}", item.name);
    let mut lines = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(format!("{} ", symbols.active), styles.prompt_prefix()),
        Span::styled(
            truncate_to_width(&title, width.saturating_sub(2)),
            styles.primary(),
        ),
    ]));
    lines.push(Line::from(Span::styled(
        truncate_to_width(&format!("Tools ({})", item.tools.len()), width),
        styles.status_text(),
    )));
    if item.tools.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_to_width("  (no tools exposed)", width),
            styles.muted(),
        )));
    } else {
        for tool in &item.tools {
            let description = tool.description.trim();
            let text = if description.is_empty() {
                format!("  • {}", tool.qualified_name)
            } else {
                format!("  • {} - {}", tool.qualified_name, description)
            };
            lines.push(Line::from(Span::styled(
                truncate_to_width(&text, width),
                styles.primary(),
            )));
        }
    }
    lines.push(Line::default());
    if item.connected {
        lines.push(Line::from(Span::styled(
            truncate_to_width("  Disconnect server  (d / x / Del)", width),
            styles.error(),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            truncate_to_width("  Disconnected", width),
            styles.muted(),
        )));
    }
    let show_footer = total_rows >= 3;
    let footer_rows = usize::from(show_footer);
    let body_rows = total_rows.saturating_sub(footer_rows).max(1);
    let max_scroll = lines.len().saturating_sub(body_rows);
    widget.detail_scroll = widget.detail_scroll.min(max_scroll);
    let scroll = widget.detail_scroll.min(lines.len());
    let end = (scroll + body_rows).min(lines.len());
    let body = lines[scroll..end].to_vec();
    frame.render_widget(
        Paragraph::new(body),
        Rect::new(
            inner.x,
            inner.y,
            inner.width,
            inner.height.saturating_sub(u16::from(show_footer)),
        ),
    );
    if show_footer {
        let footer = Line::from(Span::styled(
            truncate_to_width("↑↓/PgUp/PgDn scroll · Esc back · d/x disconnect", width),
            styles.muted(),
        ));
        frame.render_widget(
            Paragraph::new(footer),
            Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1),
        );
    }
}
