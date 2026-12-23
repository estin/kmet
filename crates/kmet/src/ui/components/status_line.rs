//! Model, provider, project, context, branch and session status line.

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
use crate::ui::truncate_to_width;

pub(crate) fn draw(frame: &mut Frame, area: Rect, app: &App, styles: Styles) {
    let area = content_area(area);
    if area.width == 0 {
        return;
    }
    if let Some(notice) = app.active_flash_notice() {
        let notice = truncate_to_width(notice, usize::from(area.width));
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(notice, styles.success()))),
            area,
        );
        return;
    }
    let model_label = app.effort().map_or_else(
        || app.model_id.clone(),
        |effort| format!("{} ({effort})", app.model_id),
    );
    let mut spans = vec![
        Span::styled(model_label, styles.status_text()),
        Span::styled(" · ", styles.status_text()),
        Span::styled(app.provider_id.clone(), styles.status_text()),
        Span::styled(" · ", styles.status_text()),
        Span::styled(app.project_name.clone(), styles.status_text()),
        Span::styled(" · ", styles.status_text()),
        Span::styled(
            format!("{}% ctx", app.context_percent()),
            styles.status_text(),
        ),
        Span::styled(" · ", styles.status_text()),
        Span::styled(app.branch.clone(), styles.status_text()),
    ];

    if app.session_read_only.is_some() {
        spans.push(Span::styled(" · read-only", styles.status_text()));
    }

    if let Some(session_name) = &app.session_name {
        let used: usize = spans.iter().map(|span| span.content.width()).sum();
        let separator = " · ";
        let remaining = usize::from(area.width).saturating_sub(used + separator.width());
        let name = truncate_to_width(session_name, remaining);
        if !name.is_empty() {
            spans.push(Span::styled(separator.to_string(), styles.status_text()));
            spans.push(Span::styled(name, styles.status_text()));
        }
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
