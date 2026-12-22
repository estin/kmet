//! Terminal UI built from semantic themes, styles and reusable components.

use std::time::Duration;

use ratatui::{Frame, widgets::Block};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::widget::{InteractiveWidget, WidgetPlacement};
use crate::{App, CellPos, Entry, EntryKind, ToolStatus};

pub(crate) mod components;
mod layout;
pub(crate) mod styles;
pub(crate) mod symbols;
pub(crate) mod theme;

use layout::{HORIZONTAL_INSET, content_area};
use styles::Styles;

pub(crate) fn draw(frame: &mut Frame, app: &mut App) {
    let palette = app.theme().palette;
    let styles = Styles::new(palette);
    frame.render_widget(Block::default().style(styles.background()), frame.area());

    let composer_width = frame.area().width.saturating_sub(HORIZONTAL_INSET * 2);
    let input_lines = components::composer::visual_line_count(app, composer_width);
    let max_widget_height = frame.area().height / 2;
    let widget_height = if let Some(widget) = app.widget.as_ref() {
        widget.desired_height(max_widget_height)
    } else if !app.is_busy() {
        app.suggest
            .desired_height(&app.input, &app.skills, max_widget_height)
    } else {
        0
    };
    let full_pane_widget = app
        .widget
        .as_ref()
        .is_some_and(|widget| widget.placement() == WidgetPlacement::MainSection);
    let regions = layout::split(frame.area(), input_lines, widget_height, app.is_busy());
    if full_pane_widget {
        let symbols = &app.symbols;
        if let Some(InteractiveWidget::Browser(browser)) = app.widget.as_mut() {
            components::browser::draw(frame, regions.conversation, browser, styles, symbols);
        } else if let Some(InteractiveWidget::Queue(queue)) = app.widget.as_mut() {
            components::queue::draw(frame, regions.conversation, queue, styles, symbols);
        } else if let Some(InteractiveWidget::Mcp(mcp)) = app.widget.as_mut() {
            components::mcp::draw(frame, regions.conversation, mcp, styles, symbols);
        }
    } else {
        draw_conversation(frame, regions.conversation, app, styles);
    }
    if let Some(area) = regions.action {
        components::action_line::draw(frame, area, app, styles);
    }
    components::composer::draw(frame, regions.composer, app, styles);
    if let Some(area) = regions.widget {
        if let Some(widget) = app.widget.as_mut() {
            let symbols = &app.symbols;
            match widget {
                InteractiveWidget::Picker(picker) => {
                    components::picker::draw(frame, area, picker, styles, symbols);
                }
                InteractiveWidget::Logs(logs) => {
                    components::logs::draw(frame, area, logs, styles);
                }
                InteractiveWidget::Browser(_)
                | InteractiveWidget::Queue(_)
                | InteractiveWidget::Mcp(_)
                | InteractiveWidget::Popup(_) => {}
            }
        } else if !app.is_busy() {
            components::suggestions::draw(
                frame,
                area,
                &app.input,
                &mut app.suggest,
                &app.skills,
                styles,
            );
        }
    }
    components::status_line::draw(frame, regions.status, app, styles);
    if let Some(InteractiveWidget::Popup(popup)) = app.widget.as_mut() {
        components::popup::draw(frame, frame.area(), popup, styles);
    }
    if let Some(confirm) = app.archive_confirm.as_ref() {
        components::confirm::draw(
            frame,
            frame.area(),
            "Archive session",
            &confirm.question,
            styles,
        );
    }
    if let Some(confirm) = app.queue_confirm.as_ref() {
        components::confirm::draw(
            frame,
            frame.area(),
            "Queued messages",
            &confirm.question,
            styles,
        );
    }
    if let Some(hints) = app.pending_key_hints() {
        components::key_hints::draw(frame, frame.area(), &hints, styles);
    }
}

#[allow(clippy::too_many_lines)]
fn draw_conversation(
    frame: &mut Frame,
    area: ratatui::layout::Rect,
    app: &mut App,
    styles: Styles,
) {
    let inner = content_area(area);
    app.conversation_area = inner;
    app.entry_bounds.clear();
    app.conversation_cells.clear();
    app.conversation_rows = vec![None; usize::from(inner.height)];
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let expanded = app.expanded_output;
    let last_assistant = app
        .entries
        .iter()
        .rposition(|entry| matches!(entry.kind, EntryKind::Assistant(_)));
    let mut cache = std::mem::take(&mut app.entry_heights);
    cache.resize(app.entries.len(), None);
    let mut layouts: Vec<(usize, usize)> = Vec::with_capacity(app.entries.len());
    let mut total_height = 0usize;
    for (index, entry) in app.entries.iter().enumerate() {
        if matches!(&entry.kind, EntryKind::Assistant(text) if text.trim().is_empty()) {
            cache[index] = None;
            continue;
        }
        let live_thinking = app.live_thinking_elapsed(index);
        let streaming = app.streaming && Some(index) == last_assistant;
        let is_last = index + 1 == app.entries.len();
        let height = if !is_last && live_thinking.is_none() {
            let fingerprint = entry_fingerprint(entry);
            if let Some((width, cached_expanded, cached_fingerprint, height)) = cache[index]
                && width == inner.width
                && cached_expanded == expanded
                && cached_fingerprint == fingerprint
            {
                height
            } else {
                let (_, height) = components::entry_paragraph(
                    entry,
                    inner.width,
                    expanded,
                    live_thinking,
                    is_last,
                    streaming,
                    styles,
                    &app.symbols,
                );
                cache[index] = Some((inner.width, expanded, fingerprint, height));
                height
            }
        } else {
            let (_, height) = components::entry_paragraph(
                entry,
                inner.width,
                expanded,
                live_thinking,
                is_last,
                streaming,
                styles,
                &app.symbols,
            );
            cache[index] = None;
            height
        };
        total_height += height + 1;
        layouts.push((index, height));
    }
    app.entry_heights = cache;
    total_height = total_height.saturating_sub(1);

    let max_scroll = total_height.saturating_sub(usize::from(inner.height));
    app.max_scroll = max_scroll;
    if app.follow_tail {
        app.scroll = max_scroll;
    } else if app.scroll >= max_scroll {
        app.scroll = max_scroll;
        app.follow_tail = true;
    }
    let offset = app.scroll;
    let top_padding = if total_height == 0 {
        0
    } else {
        inner.height.saturating_sub(to_u16(total_height)).min(1)
    };
    let inner_top = isize::try_from(inner.y).unwrap_or(isize::MAX);
    let inner_bottom = isize::try_from(inner.bottom()).unwrap_or(isize::MAX);
    let mut y = inner_top + isize::try_from(top_padding).unwrap_or(isize::MAX)
        - isize::try_from(offset).unwrap_or(isize::MAX);
    let mut visible_paragraphs = Vec::new();
    for &(index, height) in &layouts {
        let bottom = y + isize::try_from(height).unwrap_or(isize::MAX);
        if bottom > inner_top && y < inner_bottom {
            let visible_y = u16::try_from(y.max(inner_top)).unwrap_or(u16::MAX);
            let visible_bottom = u16::try_from(bottom.min(inner_bottom)).unwrap_or(u16::MAX);
            let skipped =
                u16::try_from((isize::try_from(visible_y).unwrap_or(isize::MAX) - y).max(0))
                    .unwrap_or(u16::MAX);
            let live_thinking = app.live_thinking_elapsed(index);
            let streaming = app.streaming && Some(index) == last_assistant;
            let is_last = index + 1 == app.entries.len();
            let (paragraph, _) = components::entry_paragraph(
                &app.entries[index],
                inner.width,
                expanded,
                live_thinking,
                is_last,
                streaming,
                styles,
                &app.symbols,
            );
            visible_paragraphs.push((index, paragraph, visible_y, visible_bottom, skipped));
        }
        y = bottom + 1;
    }
    for (index, paragraph, visible_y, visible_bottom, skipped) in visible_paragraphs {
        let visible_height = visible_bottom.saturating_sub(visible_y);
        let visible = ratatui::layout::Rect::new(inner.x, visible_y, inner.width, visible_height);
        app.entry_bounds.push((index, visible_y, visible_bottom));
        for offset in 0..visible_height {
            let rel_row = usize::from(visible_y.saturating_add(offset).saturating_sub(inner.y));
            if let Some(slot) = app.conversation_rows.get_mut(rel_row) {
                *slot = Some((index, usize::from(skipped.saturating_add(offset))));
            }
        }
        frame.render_widget(paragraph.scroll((skipped, 0)), visible);
    }

    capture_conversation_cells(frame, inner, app, styles);
}

fn entry_fingerprint(entry: &Entry) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match &entry.kind {
        EntryKind::User(text) => {
            0u8.hash(&mut hasher);
            text.hash(&mut hasher);
        }
        EntryKind::QueuedUser { text, .. } => {
            1u8.hash(&mut hasher);
            text.hash(&mut hasher);
        }
        EntryKind::Assistant(text) => {
            2u8.hash(&mut hasher);
            text.hash(&mut hasher);
        }
        EntryKind::Thinking { text, duration } => {
            3u8.hash(&mut hasher);
            text.hash(&mut hasher);
            duration.hash(&mut hasher);
        }
        EntryKind::Tool(tool) => {
            4u8.hash(&mut hasher);
            tool.id.hash(&mut hasher);
            tool.name.hash(&mut hasher);
            tool.command.hash(&mut hasher);
            tool.summary.hash(&mut hasher);
            tool.output.hash(&mut hasher);
            let status = match tool.status {
                ToolStatus::Running => 0u8,
                ToolStatus::Completed => 1u8,
                ToolStatus::Failed => 2u8,
            };
            status.hash(&mut hasher);
            tool.duration.hash(&mut hasher);
            tool.expanded.hash(&mut hasher);
        }
        EntryKind::Info(text) => {
            6u8.hash(&mut hasher);
            text.hash(&mut hasher);
        }
        EntryKind::Error(text) => {
            7u8.hash(&mut hasher);
            text.hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn capture_conversation_cells(
    frame: &mut Frame,
    inner: ratatui::layout::Rect,
    app: &mut App,
    styles: Styles,
) {
    let buffer = frame.buffer_mut();
    for y in inner.y..inner.bottom() {
        let mut row = Vec::with_capacity(usize::from(inner.width));
        for x in inner.x..inner.right() {
            row.push(buffer[(x, y)].symbol().to_string());
        }
        app.conversation_cells.push(row);
    }
    if let Some(selection) = app.selection {
        let start = selection.anchor.min(selection.focus);
        let end = selection.anchor.max(selection.focus);
        let max_col = inner.right().saturating_sub(1);
        let max_row = inner.bottom().saturating_sub(1);
        let start = CellPos {
            row: start.row.clamp(inner.y, max_row),
            col: start.col.clamp(inner.x, max_col),
        };
        let end = CellPos {
            row: end.row.clamp(inner.y, max_row),
            col: end.col.clamp(inner.x, max_col),
        };
        for row in start.row..=end.row {
            let x_start = if row == start.row { start.col } else { inner.x };
            let x_end = if row == end.row { end.col } else { max_col };
            if x_end >= x_start {
                buffer.set_style(
                    ratatui::layout::Rect::new(x_start, row, x_end - x_start + 1, 1),
                    styles.selection(),
                );
            }
        }
    }
}

pub(crate) fn to_u16(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

pub(crate) fn truncate_to_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text.width() <= max_width {
        return text.to_string();
    }
    let mut result = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = ch.width().unwrap_or(0);
        if used + width + 1 > max_width {
            break;
        }
        result.push(ch);
        used += width;
    }
    result.push('…');
    result
}

pub(crate) fn format_duration(duration: Duration) -> String {
    format!("{:.1}s", duration.as_secs_f64())
}
