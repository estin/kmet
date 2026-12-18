//! Inline slash command autosuggest dropdown rendered above the composer.

use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::{Block, Borders, Padding, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::commands::{SlashCommandSpec, SlashSuggest};
use crate::ui::layout::HORIZONTAL_INSET;
use crate::ui::styles::Styles;
use crate::ui::truncate_to_width;

const COMMAND_COL_WIDTH: usize = 16;

pub(crate) fn draw(
    frame: &mut Frame,
    area: Rect,
    input: &str,
    suggest: &mut SlashSuggest,
    styles: Styles,
) {
    let matches = suggest.matches(input);
    if matches.is_empty() {
        return;
    }

    let block = Block::default()
        .borders(Borders::TOP)
        .padding(Padding::horizontal(HORIZONTAL_INSET))
        .border_style(styles.border())
        .style(styles.background());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let width = usize::from(inner.width);
    let mut lines = Vec::with_capacity(usize::from(inner.height));
    lines.push(header_line(matches.len(), width, styles));

    let list_rows = usize::from(inner.height).saturating_sub(1);
    if list_rows > 0 {
        suggest.sync_scroll(matches.len(), list_rows);
        let end = (suggest.scroll + list_rows).min(matches.len());
        for (offset, spec) in matches[suggest.scroll..end].iter().enumerate() {
            let selected = suggest.scroll + offset == suggest.selected;
            lines.push(item_line(spec, selected, width, styles));
        }
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn header_line(count: usize, width: usize, styles: Styles) -> Line<'static> {
    let title = format!("Commands ({count})");
    let hint = "↑↓ move · Tab complete · Esc hide";
    let mut spans = vec![Span::styled(
        truncate_to_width(&title, width),
        styles.prompt_prefix(),
    )];
    let title_width = spans[0].content.width();
    let hint_width = hint.width();
    if title_width + hint_width + 2 <= width {
        let gap = width - title_width - hint_width;
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(hint, styles.muted()));
    }
    Line::from(spans)
}

fn item_line(
    spec: &SlashCommandSpec,
    selected: bool,
    width: usize,
    styles: Styles,
) -> Line<'static> {
    let marker = if selected { "▸ " } else { "  " };
    let name = format!("/{}", spec.name);
    let padded_name = pad_text(&name, COMMAND_COL_WIDTH);

    let mut used = marker.width() + padded_name.width();
    let mut spans = if selected {
        vec![
            Span::styled(marker, styles.picker_selected()),
            Span::styled(padded_name, styles.picker_selected()),
        ]
    } else {
        vec![
            Span::styled(marker, styles.muted()),
            Span::styled(padded_name, styles.accent()),
        ]
    };

    if !spec.args_hint.is_empty() && used + 2 < width {
        let remaining = width - used;
        let args_text = truncate_to_width(spec.args_hint, remaining.min(28));
        used += args_text.width() + 2;
        let args_style = if selected {
            styles.picker_selected()
        } else {
            styles.muted()
        };
        spans.push(Span::styled(args_text, args_style));
        spans.push(Span::styled("  ", args_style));
    }

    if used < width {
        let desc = truncate_to_width(spec.description, width - used);
        used += desc.width();
        let desc_style = if selected {
            styles.picker_selected()
        } else {
            styles.status_text()
        };
        spans.push(Span::styled(desc, desc_style));
    }

    if selected && used < width {
        spans.push(Span::styled(
            " ".repeat(width - used),
            styles.picker_selected(),
        ));
    }

    Line::from(spans)
}

fn pad_text(text: &str, width: usize) -> String {
    let truncated = truncate_to_width(text, width);
    let pad = width.saturating_sub(truncated.width());
    format!("{truncated}{}", " ".repeat(pad))
}
