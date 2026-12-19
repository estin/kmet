//! Reusable rendering components.

use ratatui::widgets::{Paragraph, Wrap};

use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;
use crate::{Entry, EntryKind};

pub(crate) mod action_line;
pub(crate) mod browser;
pub(crate) mod composer;
pub(crate) mod confirm;
pub(crate) mod context_edit;
pub(crate) mod markdown;
pub(crate) mod message;
pub(crate) mod picker;
pub(crate) mod popup;
pub(crate) mod status_line;
pub(crate) mod suggestions;
pub(crate) mod thinking;
pub(crate) mod tool_execution;
pub(crate) mod tool_output;

#[allow(clippy::too_many_arguments)]
pub(crate) fn entry_paragraph(
    entry: &Entry,
    width: u16,
    expanded: bool,
    live_thinking: Option<std::time::Duration>,
    is_last: bool,
    streaming: bool,
    styles: Styles,
    symbols: &Symbols,
) -> (Paragraph<'static>, usize) {
    let text = match &entry.kind {
        EntryKind::User(text) => message::user_text(text, symbols, styles),
        EntryKind::QueuedUser(text) => message::queued_user_text(text, symbols, styles),
        EntryKind::Assistant(text) => {
            let text = message::assistant_text(text, width, symbols, styles, streaming);
            let height = text.lines.len().max(1);
            return (Paragraph::new(text), height);
        }
        EntryKind::Thinking { text, duration } => {
            let effective = match (*duration, live_thinking) {
                (Some(base), Some(extra)) => Some(base.saturating_add(extra)),
                (Some(base), None) => Some(base),
                (None, Some(extra)) => Some(extra),
                (None, None) => None,
            };
            thinking::text(text, effective, expanded, styles, symbols)
        }
        EntryKind::Tool(tool) => {
            tool_execution::text(tool, tool.is_expanded(expanded), is_last, styles, symbols)
        }
        EntryKind::ContextEdit { summary, details } => {
            context_edit::text(summary, details, expanded, styles, symbols)
        }
        EntryKind::Info(text) => message::info_text(text, styles),
        EntryKind::Error(text) => message::error_text(text, styles),
    };
    let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
    let height = paragraph.line_count(width.max(1)).max(1);
    (paragraph, height)
}
