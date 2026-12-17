use std::{io, path::PathBuf};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Padding, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

const APP_TITLE: &str = "Kmet";
const MODEL: &str = "a6api-free:gpt-6.2-sol";
const PROVIDER: &str = "cliproxyapi";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Theme {
    #[default]
    Ante,
    Midnight,
    Light,
}

impl Theme {
    const fn next(self) -> Self {
        match self {
            Self::Ante => Self::Midnight,
            Self::Midnight => Self::Light,
            Self::Light => Self::Ante,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Ante => "Ante dark",
            Self::Midnight => "Midnight",
            Self::Light => "Light",
        }
    }

    const fn palette(self) -> Palette {
        match self {
            Self::Ante => Palette {
                background: Color::Rgb(30, 30, 30),
                text: Color::Rgb(232, 232, 232),
                muted: Color::Rgb(130, 137, 148),
                accent: Color::Rgb(250, 146, 59),
                user_background: Color::Rgb(42, 27, 13),
                border: Color::Rgb(70, 62, 55),
            },
            Self::Midnight => Palette {
                background: Color::Rgb(18, 20, 30),
                text: Color::Rgb(223, 228, 238),
                muted: Color::Rgb(136, 147, 168),
                accent: Color::Rgb(129, 160, 255),
                user_background: Color::Rgb(34, 38, 54),
                border: Color::Rgb(57, 64, 83),
            },
            Self::Light => Palette {
                background: Color::Rgb(248, 246, 242),
                text: Color::Rgb(38, 40, 45),
                muted: Color::Rgb(111, 116, 125),
                accent: Color::Rgb(190, 82, 38),
                user_background: Color::Rgb(239, 228, 215),
                border: Color::Rgb(214, 208, 198),
            },
        }
    }
}

#[derive(Clone, Copy)]
struct Palette {
    background: Color,
    text: Color,
    muted: Color,
    accent: Color,
    user_background: Color,
    border: Color,
}

#[derive(Clone, Copy)]
enum Speaker {
    User,
    Assistant,
}

struct Message {
    speaker: Speaker,
    text: String,
}

#[derive(Clone, Copy)]
enum DisplayMode {
    Auto,
    Ask,
    Yolo,
}

impl DisplayMode {
    fn next(self) -> Self {
        match self {
            Self::Auto => Self::Ask,
            Self::Ask => Self::Yolo,
            Self::Yolo => Self::Auto,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto mode on",
            Self::Ask => "ask mode on",
            Self::Yolo => "yolo mode on",
        }
    }
}

struct App {
    project_path: PathBuf,
    messages: Vec<Message>,
    input: String,
    cursor: usize,
    scroll: usize,
    mode: DisplayMode,
    theme: Theme,
}

impl App {
    fn new(project_path: PathBuf) -> Self {
        Self {
            project_path,
            messages: vec![
                Message {
                    speaker: Speaker::User,
                    text: "hey".into(),
                },
                Message {
                    speaker: Speaker::Assistant,
                    text: "Hey! What are we working on?".into(),
                },
            ],
            input: String::new(),
            cursor: 0,
            scroll: 0,
            mode: DisplayMode::Auto,
            theme: Theme::default(),
        }
    }

    /// Return `true` when the user asks the display to close.
    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') | KeyCode::Char('d') => return true,
                KeyCode::Char('a') => self.cursor = 0,
                KeyCode::Char('e') => self.cursor = self.input.len(),
                KeyCode::Char('t') => self.theme = self.theme.next(),
                _ => {}
            }
            return false;
        }

        match (key.modifiers, key.code) {
            (KeyModifiers::SHIFT, KeyCode::BackTab) => self.mode = self.mode.next(),
            (KeyModifiers::SHIFT, KeyCode::Enter) => self.insert('\n'),
            (_, KeyCode::Enter) => self.submit_prompt(),
            (_, KeyCode::Char(ch)) => self.insert(ch),
            (_, KeyCode::Backspace) => self.delete_before_cursor(),
            (_, KeyCode::Delete) => self.delete_at_cursor(),
            (_, KeyCode::Left) => self.move_left(),
            (_, KeyCode::Right) => self.move_right(),
            (_, KeyCode::Home) => self.cursor = 0,
            (_, KeyCode::End) => self.cursor = self.input.len(),
            (_, KeyCode::PageUp) => self.scroll = self.scroll.saturating_add(4),
            (_, KeyCode::PageDown) => self.scroll = self.scroll.saturating_sub(4),
            (_, KeyCode::Up) => self.scroll = self.scroll.saturating_add(1),
            (_, KeyCode::Down) => self.scroll = self.scroll.saturating_sub(1),
            _ => {}
        }
        false
    }

    fn submit_prompt(&mut self) {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.messages.push(Message {
            speaker: Speaker::User,
            text,
        });
        self.input.clear();
        self.cursor = 0;
        self.scroll = 0;
    }

    fn insert(&mut self, ch: char) {
        self.input.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    fn delete_before_cursor(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let previous = self.input[..self.cursor]
            .char_indices()
            .last()
            .map(|(index, _)| index)
            .unwrap_or(0);
        self.input.drain(previous..self.cursor);
        self.cursor = previous;
    }

    fn delete_at_cursor(&mut self) {
        let Some(ch) = self.input[self.cursor..].chars().next() else {
            return;
        };
        let next = self.cursor + ch.len_utf8();
        self.input.drain(self.cursor..next);
    }

    fn move_left(&mut self) {
        self.cursor = self.input[..self.cursor]
            .char_indices()
            .last()
            .map(|(index, _)| index)
            .unwrap_or(0);
    }

    fn move_right(&mut self) {
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }
}

fn main() -> io::Result<()> {
    let path = std::env::current_dir()?;
    ratatui::run(|terminal| {
        let mut app = App::new(path);
        loop {
            terminal.draw(|frame| draw(frame, &app))?;
            if let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
                && app.handle_key(key)
            {
                break Ok(());
            }
        }
    })
}

fn draw(frame: &mut Frame, app: &App) {
    let palette = app.theme.palette();
    frame.render_widget(
        Block::default().style(Style::default().bg(palette.background)),
        frame.area(),
    );

    let [header, conversation, composer, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Fill(1),
        Constraint::Length(4),
        Constraint::Length(3),
    ])
    .areas(frame.area());

    draw_header(frame, header, &app.project_path, palette);
    draw_conversation(frame, conversation, app, palette);
    draw_composer(frame, composer, app, palette);
    draw_footer(frame, footer, app, palette);
}

fn abbreviated_path(path: &std::path::Path) -> String {
    let suffix = path
        .components()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    format!(".../{suffix}")
}

fn draw_header(frame: &mut Frame, area: Rect, project_path: &std::path::Path, palette: Palette) {
    let [top, path, _space] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(area);
    let [title_area, model_area] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length((MODEL.len() + PROVIDER.len() + 3) as u16),
    ])
    .areas(top);

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            APP_TITLE,
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ))),
        title_area,
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(MODEL, Style::default().fg(palette.text)),
            Span::styled(" - ", Style::default().fg(palette.muted)),
            Span::styled(PROVIDER, Style::default().fg(palette.muted)),
        ])),
        model_area,
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            abbreviated_path(project_path),
            Style::default().fg(palette.muted),
        ))),
        path,
    );
}

fn draw_conversation(frame: &mut Frame, area: Rect, app: &App, palette: Palette) {
    let inner = area.inner(Margin {
        horizontal: 1,
        vertical: 0,
    });
    let mut paragraphs = Vec::with_capacity(app.messages.len());
    let mut total_height = 0usize;

    for message in &app.messages {
        let (line, style, padding) = match message.speaker {
            Speaker::User => (
                Line::from(vec![
                    Span::styled("› ", Style::default().fg(palette.accent)),
                    Span::styled(&message.text, Style::default().fg(palette.text)),
                ]),
                Style::default().bg(palette.user_background),
                Padding::horizontal(2),
            ),
            Speaker::Assistant => (
                Line::from(vec![
                    Span::styled("● ", Style::default().fg(palette.accent)),
                    Span::styled(&message.text, Style::default().fg(palette.text)),
                ]),
                Style::default().fg(palette.text),
                Padding::horizontal(2),
            ),
        };
        let paragraph = Paragraph::new(line)
            .wrap(Wrap { trim: false })
            .block(Block::default().style(style).padding(padding));
        let height = paragraph
            .line_count(inner.width.saturating_sub(4).max(1))
            .max(1);
        total_height += height + 1;
        paragraphs.push((paragraph, height));
    }
    total_height = total_height.saturating_sub(1);

    let top_padding = inner.height.saturating_sub(total_height as u16) / 3;
    let mut y = inner.y as isize + top_padding as isize - app.scroll as isize;
    for (paragraph, height) in paragraphs {
        let bottom = y + height as isize;
        if bottom > inner.y as isize && y < inner.bottom() as isize {
            let visible_y = y.max(inner.y as isize) as u16;
            let visible_bottom = bottom.min(inner.bottom() as isize) as u16;
            let skipped = (visible_y as isize - y).max(0) as u16;
            let visible = Rect::new(inner.x, visible_y, inner.width, visible_bottom - visible_y);
            frame.render_widget(paragraph.scroll((skipped, 0)), visible);
        }
        y = bottom + 1;
    }
}

fn draw_composer(frame: &mut Frame, area: Rect, app: &App, palette: Palette) {
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(Style::default().fg(palette.border))
        .style(Style::default().bg(palette.background));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 {
        return;
    }

    let input = if app.input.is_empty() {
        Line::from(vec![
            Span::styled("› ", Style::default().fg(palette.accent)),
            Span::styled("Send a message...", Style::default().fg(palette.muted)),
        ])
    } else {
        Line::from(vec![
            Span::styled("› ", Style::default().fg(palette.accent)),
            Span::styled(&app.input, Style::default().fg(palette.text)),
        ])
    };
    frame.render_widget(Paragraph::new(input).wrap(Wrap { trim: false }), inner);

    let before_cursor = &app.input[..app.cursor];
    let row = before_cursor.chars().filter(|&ch| ch == '\n').count() as u16;
    let col = before_cursor
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .width()
        .saturating_add(2) as u16;
    let cursor_y = inner.y.saturating_add(row);
    let cursor_x = inner
        .x
        .saturating_add(col)
        .min(inner.right().saturating_sub(1));
    if cursor_y < inner.bottom() {
        frame.set_cursor_position((cursor_x, cursor_y));
    }
}

fn draw_footer(frame: &mut Frame, area: Rect, app: &App, palette: Palette) {
    let [context, mode, help] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);
    let status = Line::from(vec![
        Span::styled(MODEL, Style::default().fg(palette.muted)),
        Span::styled(" - kmet - 86% ctx", Style::default().fg(palette.muted)),
    ]);
    frame.render_widget(Paragraph::new(status), context);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("»» ", Style::default().fg(palette.accent)),
            Span::styled(app.mode.label(), Style::default().fg(palette.text)),
            Span::styled(" (shift+tab to cycle)", Style::default().fg(palette.muted)),
        ])),
        mode,
    );
    frame.render_widget(
        Paragraph::new(Span::styled(
            format!(
                "theme: {} (ctrl+t)  ·  enter add message  ·  shift+enter newline  ·  pgup/pgdn scroll  ·  ctrl+c quit",
                app.theme.name()
            ),
            Style::default().fg(palette.muted),
        )),
        help,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn prompt_submission_only_adds_a_local_message() {
        let mut app = App::new(PathBuf::from("/tmp/project"));
        app.input = "hello".into();
        app.cursor = app.input.len();
        app.submit_prompt();

        assert_eq!(app.messages.len(), 3);
        assert!(matches!(app.messages[2].speaker, Speaker::User));
        assert_eq!(app.messages[2].text, "hello");
        assert!(app.input.is_empty());
    }

    #[test]
    fn mode_key_cycles_the_status_without_running_commands() {
        let mut app = App::new(PathBuf::from("/tmp/project"));
        let key = KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert!(!app.handle_key(key));
        assert_eq!(app.mode.label(), "ask mode on");
    }

    #[test]
    fn current_ante_theme_is_the_default() {
        let app = App::new(PathBuf::from("/tmp/project"));
        assert_eq!(app.theme, Theme::Ante);
        assert_eq!(app.theme.palette().background, Color::Rgb(30, 30, 30));
    }

    #[test]
    fn ctrl_t_cycles_all_themes_and_returns_to_the_default() {
        let mut app = App::new(PathBuf::from("/tmp/project"));
        let key = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL);

        assert!(!app.handle_key(key));
        assert_eq!(app.theme, Theme::Midnight);
        assert!(!app.handle_key(key));
        assert_eq!(app.theme, Theme::Light);
        assert!(!app.handle_key(key));
        assert_eq!(app.theme, Theme::Ante);
    }

    #[test]
    fn header_path_keeps_the_project_name_and_shortens_parent_directories() {
        assert_eq!(
            abbreviated_path(std::path::Path::new("/home/user/prj/kmet")),
            ".../user/prj/kmet"
        );
    }

    #[test]
    fn display_uses_the_dark_background() {
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut app = App::new(PathBuf::from("/tmp/project"));
        for theme in [Theme::Ante, Theme::Midnight, Theme::Light] {
            app.theme = theme;
            terminal.draw(|frame| draw(frame, &app)).unwrap();
            let palette = theme.palette();
            assert_eq!(terminal.backend().buffer()[(0, 0)].bg, palette.background);
            assert_eq!(
                terminal.backend().buffer()[(3, 6)].bg,
                palette.user_background
            );
        }
    }
}
