//! Terminal UI built from semantic themes, styles and reusable components.

use std::time::Duration;

use ratatui::{
    Frame,
    text::Text,
    widgets::{Block, Paragraph, Wrap},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::ui::symbols::Symbols;
use crate::widget::{InteractiveWidget, WidgetPlacement};
use crate::{App, CellPos, Entry, EntryKind, OutputMode, ToolStatus};

pub(crate) mod components;
pub(crate) mod layout;
pub(crate) mod styles;
pub(crate) mod symbols;
pub(crate) mod theme;

use layout::{HORIZONTAL_INSET, content_area};
use styles::Styles;

#[allow(clippy::too_many_lines)]
pub(crate) fn draw(frame: &mut Frame, app: &mut App) {
    let palette = app.theme().palette;
    let styles = Styles::new(palette);
    frame.render_widget(Block::default().style(styles.background()), frame.area());

    let composer_width = frame.area().width.saturating_sub(HORIZONTAL_INSET * 2);
    let input_lines = components::composer::visual_line_count(app, composer_width);
    let max_widget_height = frame.area().height / 2;
    let widget_height = if let Some(widget) = app.widget.as_ref() {
        widget.desired_height(max_widget_height)
    } else {
        app.suggest
            .desired_height(&app.input, &app.skills, max_widget_height)
    };
    let full_pane_widget = app
        .widget
        .as_ref()
        .is_some_and(|widget| widget.placement() == WidgetPlacement::MainSection);
    let prompt_completion = matches!(
        app.widget.as_ref(),
        Some(InteractiveWidget::Picker(picker)) if picker.target == crate::widget::WidgetTarget::PromptCompletion
    );
    let layout_widget_height = if prompt_completion { 0 } else { widget_height };
    let regions = layout::split(
        frame.area(),
        input_lines,
        layout_widget_height,
        app.is_busy(),
    );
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
    if prompt_completion {
        if let Some(InteractiveWidget::Picker(picker)) = app.widget.as_mut() {
            let popup_height = widget_height.min(regions.composer.y.saturating_sub(frame.area().y));
            if popup_height > 0 {
                let completion_area = ratatui::layout::Rect::new(
                    frame.area().x,
                    regions.composer.y.saturating_sub(popup_height),
                    frame.area().width,
                    popup_height,
                );
                components::picker::draw(frame, completion_area, picker, styles, &app.symbols);
            }
        }
    } else if let Some(area) = regions.widget {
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
        } else {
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
    if let Some(dialog) = app.dialog.as_mut() {
        components::dialog::draw(frame, dialog, styles);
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
    let mode = app.output_mode();
    let last_assistant = app
        .entries
        .iter()
        .rposition(|entry| matches!(entry.kind, EntryKind::Assistant(_)));
    let mut cache = std::mem::take(&mut app.entry_heights);
    cache.resize(app.entries.len(), None);
    let blocks = conversation_blocks(&app.entries, mode);
    let mut layouts: Vec<(Vec<usize>, usize)> = Vec::with_capacity(blocks.len());
    let mut total_height = 0usize;
    for block in blocks {
        let first = block[0];
        let last = *block.last().unwrap_or(&first);
        if block.len() == 1
            && matches!(&app.entries[first].kind, EntryKind::Assistant(text) if text.trim().is_empty())
        {
            cache[first] = None;
            continue;
        }
        let live_thinking = if block.len() == 1 {
            app.live_thinking_elapsed(first)
        } else {
            None
        };
        let streaming = app.streaming && Some(first) == last_assistant;
        let is_last = last + 1 == app.entries.len();
        let has_running_tool = block.iter().any(|&index| {
            matches!(
                &app.entries[index].kind,
                EntryKind::Tool(tool) if tool.status == ToolStatus::Running
            )
        });
        let cacheable = !is_last && live_thinking.is_none() && !has_running_tool;
        let height = if cacheable {
            let fingerprint = block_fingerprint(&app.entries, &block);
            if let Some((width, cached_mode, cached_fingerprint, height)) = cache[first]
                && width == inner.width
                && cached_mode == mode
                && cached_fingerprint == fingerprint
            {
                height
            } else {
                let (_, height) = render_block(
                    &app.entries,
                    &block,
                    inner.width,
                    mode,
                    live_thinking,
                    is_last,
                    streaming,
                    styles,
                    &app.symbols,
                );
                cache[first] = Some((inner.width, mode, fingerprint, height));
                height
            }
        } else {
            let (_, height) = render_block(
                &app.entries,
                &block,
                inner.width,
                mode,
                live_thinking,
                is_last,
                streaming,
                styles,
                &app.symbols,
            );
            cache[first] = None;
            height
        };
        for &index in &block {
            if index != first {
                cache[index] = None;
            }
        }
        total_height += height + 1;
        layouts.push((block, height));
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
    for (block, height) in &layouts {
        let first = block[0];
        let last = *block.last().unwrap_or(&first);
        let bottom = y + isize::try_from(*height).unwrap_or(isize::MAX);
        if bottom > inner_top && y < inner_bottom {
            let visible_y = u16::try_from(y.max(inner_top)).unwrap_or(u16::MAX);
            let visible_bottom = u16::try_from(bottom.min(inner_bottom)).unwrap_or(u16::MAX);
            let skipped =
                u16::try_from((isize::try_from(visible_y).unwrap_or(isize::MAX) - y).max(0))
                    .unwrap_or(u16::MAX);
            let live_thinking = if block.len() == 1 {
                app.live_thinking_elapsed(first)
            } else {
                None
            };
            let streaming = app.streaming && Some(first) == last_assistant;
            let is_last = last + 1 == app.entries.len();
            let (paragraph, _) = render_block(
                &app.entries,
                block,
                inner.width,
                mode,
                live_thinking,
                is_last,
                streaming,
                styles,
                &app.symbols,
            );
            visible_paragraphs.push((block.clone(), paragraph, visible_y, visible_bottom, skipped));
        }
        y = bottom + 1;
    }
    for (block, paragraph, visible_y, visible_bottom, skipped) in visible_paragraphs {
        let visible_height = visible_bottom.saturating_sub(visible_y);
        let visible = ratatui::layout::Rect::new(inner.x, visible_y, inner.width, visible_height);
        let anchor = block[0];
        for &index in &block {
            app.entry_bounds.push((index, visible_y, visible_bottom));
        }
        for offset in 0..visible_height {
            let rel_row = usize::from(visible_y.saturating_add(offset).saturating_sub(inner.y));
            if let Some(slot) = app.conversation_rows.get_mut(rel_row) {
                *slot = Some((anchor, usize::from(skipped.saturating_add(offset))));
            }
        }
        frame.render_widget(paragraph.scroll((skipped, 0)), visible);
    }

    capture_conversation_cells(frame, inner, app, styles);
}

fn conversation_blocks(entries: &[Entry], mode: OutputMode) -> Vec<Vec<usize>> {
    let mut blocks = Vec::new();
    let mut index = 0;
    while index < entries.len() {
        if mode == OutputMode::Focus
            && let EntryKind::Tool(tool) = &entries[index].kind
        {
            let mut block = vec![index];
            let mut next = index + 1;
            while let Some(Entry {
                kind: EntryKind::Tool(other),
            }) = entries.get(next)
            {
                if other.name != tool.name {
                    break;
                }
                block.push(next);
                next += 1;
            }
            index = next;
            blocks.push(block);
            continue;
        }
        blocks.push(vec![index]);
        index += 1;
    }
    blocks
}

#[allow(clippy::too_many_arguments)]
fn render_block(
    entries: &[Entry],
    block: &[usize],
    width: u16,
    mode: OutputMode,
    live_thinking: Option<Duration>,
    is_last: bool,
    streaming: bool,
    styles: Styles,
    symbols: &Symbols,
) -> (Paragraph<'static>, usize) {
    let first = block[0];
    if mode == OutputMode::Focus
        && block
            .iter()
            .all(|&index| matches!(&entries[index].kind, EntryKind::Tool(_)))
    {
        let tools: Vec<&crate::ToolEntry> = block
            .iter()
            .filter_map(|&index| match &entries[index].kind {
                EntryKind::Tool(tool) => Some(tool),
                _ => None,
            })
            .collect();
        let text: Text<'static> = components::tool_execution::focus_group(&tools, styles, symbols);
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        let height = paragraph.line_count(width.max(1)).max(1);
        return (paragraph, height);
    }
    let expanded = mode == OutputMode::Full;
    components::entry_paragraph(
        &entries[first],
        width,
        expanded,
        live_thinking,
        is_last,
        streaming,
        styles,
        symbols,
    )
}

fn block_fingerprint(entries: &[Entry], block: &[usize]) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for &index in block {
        entry_fingerprint(&entries[index]).hash(&mut hasher);
    }
    hasher.finish()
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
