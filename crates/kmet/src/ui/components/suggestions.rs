//! Inline slash command autosuggest dropdown rendered above the composer.

use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::{Block, Borders, Padding, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::commands::{SlashChoice, SlashSuggest};
use crate::skills::SkillCatalog;
use crate::ui::layout::HORIZONTAL_INSET;
use crate::ui::styles::Styles;
use crate::ui::truncate_to_width;

const COMMAND_COL_WIDTH: usize = 16;

pub(crate) fn draw(
    frame: &mut Frame,
    area: Rect,
    input: &str,
    suggest: &mut SlashSuggest,
    skills: &SkillCatalog,
    styles: Styles,
) {
    let matches = suggest.matches(input, skills);
    if matches.is_empty() {
        return;
    }

    let block = Block::default()
        .borders(Borders::TOP)
        .padding(Padding::horizontal(HORIZONTAL_INSET))
        .border_style(styles.border())
        .style(styles.surface());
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
        let name_width = matches
            .iter()
            .map(|choice| choice.name().chars().count() + 1)
            .max()
            .unwrap_or(COMMAND_COL_WIDTH)
            .max(COMMAND_COL_WIDTH)
            .min(width.saturating_sub(10).max(COMMAND_COL_WIDTH));
        for (offset, choice) in matches[suggest.scroll..end].iter().enumerate() {
            let selected = suggest.scroll + offset == suggest.selected;
            lines.push(item_line(*choice, selected, width, name_width, styles));
        }
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn header_line(count: usize, width: usize, styles: Styles) -> Line<'static> {
    let title = format!("Commands ({count})");
    let hint = "↑↓ move · Tab complete · Esc hide";
    let mut spans = vec![Span::styled(
        truncate_to_width(&title, width),
        styles.status_text(),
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
    choice: SlashChoice<'_>,
    selected: bool,
    width: usize,
    name_width: usize,
    styles: Styles,
) -> Line<'static> {
    let marker = if selected { "▸ " } else { "  " };
    let name = format!("/{}", choice.name());
    let padded_name = pad_text(&name, name_width);

    let mut used = marker.width() + padded_name.width();
    let mut spans = if selected {
        vec![
            Span::styled(marker, styles.suggestion_selected()),
            Span::styled(padded_name, styles.suggestion_selected()),
        ]
    } else {
        vec![
            Span::styled(marker, styles.muted()),
            Span::styled(padded_name, styles.status_text()),
        ]
    };

    let args_hint = choice.args_hint();
    if !args_hint.is_empty() && used + 2 < width {
        let remaining = width - used;
        let args_text = truncate_to_width(args_hint, remaining.min(28));
        used += args_text.width() + 2;
        let args_style = if selected {
            styles.suggestion_selected()
        } else {
            styles.muted()
        };
        spans.push(Span::styled(args_text, args_style));
        spans.push(Span::styled("  ", args_style));
    }

    if used < width {
        let desc = truncate_to_width(choice.description(), width - used);
        used += desc.width();
        let desc_style = if selected {
            styles.suggestion_selected()
        } else {
            styles.status_text()
        };
        spans.push(Span::styled(desc, desc_style));
    }

    if selected && used < width {
        spans.push(Span::styled(
            " ".repeat(width - used),
            styles.suggestion_selected(),
        ));
    }

    Line::from(spans)
}

fn pad_text(text: &str, width: usize) -> String {
    let truncated = truncate_to_width(text, width);
    let pad = width.saturating_sub(truncated.width());
    format!("{truncated}{}", " ".repeat(pad))
}
