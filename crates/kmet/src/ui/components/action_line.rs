//! Live action indicator shown while the agent is evaluating a turn.

use std::time::Duration;

use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

use crate::App;
use crate::ui::layout::content_area;
use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;
use crate::ui::truncate_to_width;

const BLINK_INTERVAL_MS: u128 = 500;

pub(crate) fn symbol_for_elapsed(symbols: &Symbols, elapsed: Duration) -> &'static str {
    if (elapsed.as_millis() / BLINK_INTERVAL_MS).is_multiple_of(2) {
        symbols.active
    } else {
        symbols.active_filled
    }
}

pub(crate) fn draw(frame: &mut Frame, area: Rect, app: &App, styles: Styles) {
    let Some(action) = app.active_action_name() else {
        return;
    };
    let area = content_area(area);
    if area.width == 0 {
        return;
    }

    let elapsed = app.turn_elapsed().unwrap_or_default();
    let symbol = symbol_for_elapsed(&app.symbols, elapsed);
    let queued = app.queued_message_count();
    let queue_label = if queued == 0 {
        String::new()
    } else {
        format!("{queued} queued · ")
    };
    let width = usize::from(area.width);
    let mut spans = Vec::new();
    let mut remaining = width;
    for (text, style) in [
        (format!("{symbol} "), styles.accent()),
        (queue_label, styles.info()),
        (action.to_string(), styles.accent()),
    ] {
        if remaining == 0 {
            break;
        }
        let text_width = text.width();
        let rendered = truncate_to_width(&text, remaining);
        let rendered_width = rendered.width();
        if !rendered.is_empty() {
            spans.push(Span::styled(rendered, style));
            remaining -= rendered_width;
        }
        if rendered_width < text_width {
            break;
        }
    }

    if remaining > 0 {
        let detail = format!(" (esc / ctrl-c to interrupt · {}s)", elapsed.as_secs());
        let detail_text = truncate_to_width(&detail, remaining);
        if !detail_text.is_empty() {
            spans.push(Span::styled(detail_text, styles.muted()));
        }
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
