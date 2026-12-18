use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ante_protocol_shape::{
    ContextWindow, Effort, Evt, Op, SessionInfo, SessionRequest, ToolUse, TurnEndStatus,
};
use anyhow::{Context as _, Result};
use crossterm::{
    cursor::MoveTo,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{Clear as TerminalClear, ClearType},
};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Padding, Paragraph, Wrap},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

mod client;
mod editor;
mod freehand;
mod settings;

use client::Client;
use settings::Settings;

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

    const fn palette(self) -> Palette {
        match self {
            Self::Ante => Palette {
                background: Color::Rgb(30, 30, 30),
                text: Color::Rgb(232, 232, 232),
                muted: Color::Rgb(130, 137, 148),
                accent: Color::Rgb(250, 146, 59),
                error: Color::Rgb(224, 108, 94),
                user_background: Color::Rgb(42, 27, 13),
                border: Color::Rgb(70, 62, 55),
            },
            Self::Midnight => Palette {
                background: Color::Rgb(18, 20, 30),
                text: Color::Rgb(223, 228, 238),
                muted: Color::Rgb(136, 147, 168),
                accent: Color::Rgb(129, 160, 255),
                error: Color::Rgb(255, 120, 120),
                user_background: Color::Rgb(34, 38, 54),
                border: Color::Rgb(57, 64, 83),
            },
            Self::Light => Palette {
                background: Color::Rgb(248, 246, 242),
                text: Color::Rgb(38, 40, 45),
                muted: Color::Rgb(111, 116, 125),
                accent: Color::Rgb(190, 82, 38),
                error: Color::Rgb(176, 48, 40),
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
    error: Color,
    user_background: Color,
    border: Color,
}

#[derive(Clone, Copy)]
enum Speaker {
    User,
    Assistant,
    Tool,
    Info,
    Error,
}

struct Message {
    speaker: Speaker,
    text: String,
}

enum Action {
    None,
    Quit,
    Send(Box<Op>),
    OpenEditor,
}

impl Action {
    fn send(op: Op) -> Self {
        Self::Send(Box::new(op))
    }
}

struct App {
    base_request: SessionRequest,
    messages: Vec<Message>,
    session_name: Option<String>,
    provider_id: String,
    model_id: String,
    project_name: String,
    prompt_symbol: String,
    branch: String,
    context: Option<ContextWindow>,
    busy: bool,
    streaming: bool,
    input: String,
    cursor: usize,
    scroll: usize,
    follow_tail: bool,
    max_scroll: usize,
    theme: Theme,
}

impl App {
    fn new(project_path: &Path, settings: &Settings, base_request: SessionRequest) -> Self {
        let branch = git_branch(project_path).unwrap_or_else(|| "-".to_string());
        let project_name = project_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("-")
            .to_string();
        Self {
            base_request,
            messages: Vec::new(),
            session_name: None,
            provider_id: settings.provider.clone(),
            model_id: settings.model.clone(),
            project_name,
            prompt_symbol: settings.prompt_symbol.clone(),
            branch,
            context: None,
            busy: false,
            streaming: false,
            input: String::new(),
            cursor: 0,
            scroll: 0,
            follow_tail: true,
            max_scroll: 0,
            theme: Theme::default(),
        }
    }

    fn push_message(&mut self, speaker: Speaker, text: String) {
        self.messages.push(Message { speaker, text });
    }

    fn set_input(&mut self, text: String) {
        self.cursor = text.len();
        self.input = text;
    }

    fn context_percent(&self) -> u32 {
        self.context.map_or(0, |context| {
            context
                .used_tokens
                .saturating_mul(100)
                .checked_div(context.limit_tokens)
                .unwrap_or(0)
        })
    }

    fn scroll_up(&mut self, lines: usize) {
        if self.max_scroll == 0 {
            return;
        }
        if self.follow_tail {
            self.follow_tail = false;
            self.scroll = self.max_scroll;
        }
        self.scroll = self.scroll.saturating_sub(lines);
    }

    fn scroll_down(&mut self, lines: usize) {
        if self.max_scroll == 0 || self.follow_tail {
            return;
        }
        self.scroll = self.scroll.saturating_add(lines).min(self.max_scroll);
        if self.scroll >= self.max_scroll {
            self.scroll = 0;
            self.follow_tail = true;
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return if self.busy {
                Action::send(Op::Interrupt)
            } else {
                Action::Quit
            };
        }
        if key.code == KeyCode::Esc {
            if self.busy {
                return Action::send(Op::Interrupt);
            }
            self.input.clear();
            self.cursor = 0;
            return Action::None;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('g') => return Action::OpenEditor,
                KeyCode::Char('t') => self.theme = self.theme.next(),
                KeyCode::Char('a') => self.cursor = 0,
                KeyCode::Char('e') => self.cursor = self.input.len(),
                KeyCode::Char('j') => self.insert('\n'),
                KeyCode::Char('d') if self.input.is_empty() && !self.busy => return Action::Quit,
                _ => {}
            }
            return Action::None;
        }

        match (key.modifiers, key.code) {
            (modifiers, KeyCode::Enter)
                if modifiers.contains(KeyModifiers::SHIFT)
                    || modifiers.contains(KeyModifiers::ALT) =>
            {
                self.insert('\n');
            }
            (_, KeyCode::Enter) => return self.submit_input(),
            (_, KeyCode::Char(ch)) => self.insert(ch),
            (_, KeyCode::Backspace) => self.delete_before_cursor(),
            (_, KeyCode::Delete) => self.delete_at_cursor(),
            (_, KeyCode::Left) => self.move_left(),
            (_, KeyCode::Right) => self.move_right(),
            (_, KeyCode::Home) => self.cursor = 0,
            (_, KeyCode::End) => self.cursor = self.input.len(),
            (_, KeyCode::PageUp) => self.scroll_up(4),
            (_, KeyCode::PageDown) => self.scroll_down(4),
            (_, KeyCode::Up) => self.scroll_up(1),
            (_, KeyCode::Down) => self.scroll_down(1),
            _ => {}
        }
        Action::None
    }

    fn submit_input(&mut self) -> Action {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return Action::None;
        }
        if self.busy {
            self.push_message(
                Speaker::Info,
                "Wait for this turn to finish, or press Esc to interrupt it.".into(),
            );
            return Action::None;
        }
        if let Some(slash) = text.strip_prefix('/') {
            self.input.clear();
            self.cursor = 0;
            return self.handle_slash_command(slash);
        }
        if self.session_name.is_none() {
            let first_line = text.lines().next().unwrap_or_default().trim();
            if !first_line.is_empty() {
                self.session_name = Some(first_line.to_string());
            }
        }
        self.input.clear();
        self.cursor = 0;
        self.scroll = 0;
        self.follow_tail = true;
        self.messages.push(Message {
            speaker: Speaker::User,
            text: text.clone(),
        });
        self.busy = true;
        self.streaming = false;
        Action::send(Op::UserInput(text))
    }

    fn handle_slash_command(&mut self, slash: &str) -> Action {
        let mut parts = slash.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or_default().trim();
        match name {
            "quit" | "exit" => Action::Quit,
            "clear" | "new" => {
                self.messages.clear();
                self.session_name = None;
                self.context = None;
                self.busy = false;
                self.streaming = false;
                self.scroll = 0;
                self.follow_tail = true;
                self.max_scroll = 0;
                Action::send(Op::StartSession(self.base_request.clone()))
            }
            "editor" | "edit" => Action::OpenEditor,
            "help" => {
                self.push_message(
                    Speaker::Info,
                    "Enter sends, Shift+Enter adds a newline, Ctrl+G opens the editor, Esc interrupts, Ctrl+T changes the theme. /clear starts a fresh conversation. /quit exits."
                        .into(),
                );
                Action::None
            }
            other => {
                self.push_message(Speaker::Info, format!("Unknown command: /{other}"));
                Action::None
            }
        }
    }

    fn on_event(&mut self, event: Evt) {
        match event {
            Evt::SessionStart(info) | Evt::SessionUpdated(info) => self.apply_session_info(&info),
            Evt::MessageDelta(delta) => {
                let streaming_last = self.streaming
                    && matches!(
                        self.messages.last(),
                        Some(message) if matches!(message.speaker, Speaker::Assistant)
                    );
                if streaming_last {
                    if let Some(last) = self.messages.last_mut() {
                        last.text.push_str(&delta);
                    }
                } else {
                    self.messages.push(Message {
                        speaker: Speaker::Assistant,
                        text: delta,
                    });
                    self.streaming = true;
                }
            }
            Evt::AgentMessage(text) => {
                let streaming_last = self.streaming
                    && matches!(
                        self.messages.last(),
                        Some(message) if matches!(message.speaker, Speaker::Assistant)
                    );
                if streaming_last {
                    if let Some(last) = self.messages.last_mut() {
                        last.text = text;
                    }
                } else {
                    self.messages.push(Message {
                        speaker: Speaker::Assistant,
                        text,
                    });
                }
                self.streaming = false;
            }
            Evt::ToolStart(tool) => {
                self.push_message(Speaker::Tool, format!("run {}", describe_tool(&tool)));
            }
            Evt::ToolEnd(end) => {
                let status = if end.status.is_error() {
                    "failed"
                } else {
                    "done"
                };
                let detail = tool_result_excerpt(&end.result_json);
                let text = if detail.is_empty() {
                    format!("{} {status}", end.tool_name)
                } else {
                    format!("{} {status}: {detail}", end.tool_name)
                };
                if end.status.is_error() {
                    self.push_message(Speaker::Error, text);
                } else {
                    self.push_message(Speaker::Tool, text);
                }
            }
            Evt::Info(notice) => {
                if self.session_name.is_some() {
                    self.push_message(Speaker::Info, notice.to_string());
                }
            }
            Evt::Error(notice) => self.push_message(Speaker::Error, notice.to_string()),
            Evt::TurnEnd { status, .. } => {
                if let TurnEndStatus::Error(notice) = status {
                    self.push_message(Speaker::Error, notice.to_string());
                }
                self.busy = false;
                self.streaming = false;
            }
            Evt::UsageUpdate {
                context: Some(context),
                ..
            } => self.context = Some(context),
            _ => {}
        }
    }

    fn apply_session_info(&mut self, info: &SessionInfo) {
        if !info.provider.id.is_empty() {
            self.provider_id.clone_from(&info.provider.id);
        }
        if !info.model.id.is_empty() {
            self.model_id.clone_from(&info.model.id);
        }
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
            .map_or(0, |(index, _)| index);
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
            .map_or(0, |(index, _)| index);
    }

    fn move_right(&mut self) {
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }
}

struct KeyReader {
    stop: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
    receiver: tokio::sync::mpsc::UnboundedReceiver<Event>,
}

impl KeyReader {
    fn spawn() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let thread_stop = Arc::clone(&stop);
        let handle = tokio::task::spawn_blocking(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match event::poll(Duration::from_millis(50)) {
                    Ok(true) => {
                        if let Ok(key_event) = event::read()
                            && sender.send(key_event).is_err()
                        {
                            break;
                        }
                    }
                    Ok(false) => {}
                    Err(_) => break,
                }
            }
        });
        Self {
            stop,
            handle,
            receiver,
        }
    }

    async fn shutdown(self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.handle.await;
    }
}

fn session_request(
    settings: &Settings,
    cwd: &Path,
    model: String,
    effort: Option<Effort>,
) -> SessionRequest {
    SessionRequest {
        provider: Some(settings.provider.clone()),
        model: Some(model),
        effort,
        system_prompt: Some(settings.system_prompt.clone()),
        tools: Some(vec!["Bash".to_string()]),
        cwd: Some(cwd.to_path_buf()),
        max_steps_per_turn: Some(settings.max_steps),
        terminal: Some(true),
        ..Default::default()
    }
}

/// Run the Kmet TUI with the `FreeHand` agent loop.
pub async fn run() -> Result<()> {
    let settings = Settings::load().context("load settings")?;
    let project_path = std::env::current_dir().context("read current directory")?;
    let model = settings.model_id()?;
    let effort = settings.effort_level()?;
    let request = session_request(&settings, &project_path, model, effort);
    let mut client = freehand::start(&request, &settings)?;
    client.send(Op::StartSession(request.clone())).await?;

    let mut terminal = ratatui::init();
    let result = run_ui(&mut terminal, &mut client, project_path, &settings, request).await;
    ratatui::restore();
    client.close().await;
    result
}

async fn run_ui(
    terminal: &mut DefaultTerminal,
    client: &mut Client,
    project_path: PathBuf,
    settings: &Settings,
    base_request: SessionRequest,
) -> Result<()> {
    let mut app = App::new(&project_path, settings, base_request);
    let mut keys = KeyReader::spawn();

    loop {
        terminal.draw(|frame| draw(frame, &mut app))?;

        let action = tokio::select! {
            Some(message) = client.next_event() => {
                app.on_event(message.event);
                Action::None
            }
            Some(event) = keys.receiver.recv() => match event {
                Event::Key(key) if key.kind == KeyEventKind::Press => app.handle_key(key),
                _ => Action::None,
            },
            else => break,
        };

        match action {
            Action::None => {}
            Action::Quit => break,
            Action::Send(op) => {
                if client.send(*op).await.is_err() {
                    app.push_message(Speaker::Error, "connection to the agent closed".into());
                    break;
                }
            }
            Action::OpenEditor => {
                keys.shutdown().await;
                ratatui::restore();
                let edited = editor::edit_in_external_editor(&app.input);
                *terminal = ratatui::init();
                execute!(
                    std::io::stdout(),
                    TerminalClear(ClearType::All),
                    MoveTo(0, 0)
                )?;
                keys = KeyReader::spawn();

                match edited {
                    Ok(text) => app.set_input(text),
                    Err(error) => app.push_message(Speaker::Error, error),
                }
            }
        }
    }

    keys.shutdown().await;
    Ok(())
}

fn draw(frame: &mut Frame, app: &mut App) {
    let palette = app.theme.palette();
    frame.render_widget(
        Block::default().style(Style::default().bg(palette.background)),
        frame.area(),
    );

    let composer_height = to_u16(app.input.split('\n').count()).clamp(1, 6) + 2;
    let [conversation, composer, footer] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(composer_height),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    draw_conversation(frame, conversation, app, palette);
    draw_composer(frame, composer, app, palette);
    draw_footer(frame, footer, app, palette);
}

fn git_branch(path: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8(output.stdout).ok()?;
    let branch = branch.trim();
    if branch.is_empty() {
        None
    } else {
        Some(branch.to_string())
    }
}

fn to_u16(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

fn to_isize(value: u16) -> isize {
    isize::try_from(value).unwrap_or(isize::MAX)
}

fn usize_to_isize(value: usize) -> isize {
    isize::try_from(value).unwrap_or(isize::MAX)
}

fn isize_to_u16(value: isize) -> u16 {
    u16::try_from(value.max(0)).unwrap_or(u16::MAX)
}

fn truncate_to_width(text: &str, max_width: usize) -> String {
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

fn prefixed_text(
    prefix: &str,
    body: &str,
    body_style: Style,
    prefix_style: Style,
) -> Text<'static> {
    let mut lines = Vec::new();
    for (index, line) in body.split('\n').enumerate() {
        let mut spans = Vec::new();
        if index == 0 && !prefix.is_empty() {
            spans.push(Span::styled(prefix.to_string(), prefix_style));
        }
        spans.push(Span::styled(line.to_string(), body_style));
        lines.push(Line::from(spans));
    }
    Text::from(lines)
}

fn message_paragraph(
    message: &Message,
    width: u16,
    palette: Palette,
    prompt_symbol: &str,
) -> (Paragraph<'static>, usize) {
    let prompt_prefix = format!("{prompt_symbol} ");
    let (text, style, padding) = match message.speaker {
        Speaker::User => (
            prefixed_text(
                &prompt_prefix,
                &message.text,
                Style::default().fg(palette.text),
                Style::default().fg(palette.accent),
            ),
            Style::default().bg(palette.user_background),
            Padding::horizontal(2),
        ),
        Speaker::Assistant => (
            prefixed_text(
                "● ",
                &message.text,
                Style::default().fg(palette.text),
                Style::default().fg(palette.accent),
            ),
            Style::default().fg(palette.text),
            Padding::horizontal(2),
        ),
        Speaker::Tool => (
            prefixed_text(
                "$ ",
                &message.text,
                Style::default().fg(palette.muted),
                Style::default().fg(palette.muted),
            ),
            Style::default(),
            Padding::horizontal(2),
        ),
        Speaker::Info => (
            prefixed_text(
                "* ",
                &message.text,
                Style::default().fg(palette.muted),
                Style::default().fg(palette.muted),
            ),
            Style::default(),
            Padding::horizontal(2),
        ),
        Speaker::Error => (
            prefixed_text(
                "! ",
                &message.text,
                Style::default().fg(palette.error),
                Style::default().fg(palette.error),
            ),
            Style::default(),
            Padding::horizontal(2),
        ),
    };
    let paragraph = Paragraph::new(text)
        .wrap(Wrap { trim: false })
        .block(Block::default().style(style).padding(padding));
    let height = paragraph.line_count(width.saturating_sub(4).max(1)).max(1);
    (paragraph, height)
}

fn draw_conversation(frame: &mut Frame, area: Rect, app: &mut App, palette: Palette) {
    let inner = area.inner(Margin {
        horizontal: 1,
        vertical: 0,
    });
    let mut paragraphs = Vec::with_capacity(app.messages.len());
    let mut total_height = 0usize;

    for message in &app.messages {
        let (paragraph, height) =
            message_paragraph(message, inner.width, palette, &app.prompt_symbol);
        total_height += height + 1;
        paragraphs.push((paragraph, height));
    }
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
    let top_padding = inner.height.saturating_sub(to_u16(total_height)) / 3;
    let inner_top = to_isize(inner.y);
    let inner_bottom = to_isize(inner.bottom());
    let mut y = inner_top + to_isize(top_padding) - usize_to_isize(offset);
    for (paragraph, height) in paragraphs {
        let bottom = y + usize_to_isize(height);
        if bottom > inner_top && y < inner_bottom {
            let visible_y = isize_to_u16(y.max(inner_top));
            let visible_bottom = isize_to_u16(bottom.min(inner_bottom));
            let skipped = isize_to_u16(to_isize(visible_y) - y);
            let visible = Rect::new(inner.x, visible_y, inner.width, visible_bottom - visible_y);
            frame.render_widget(paragraph.scroll((skipped, 0)), visible);
        }
        y = bottom + 1;
    }
}

fn tool_command(tool: &ToolUse) -> String {
    tool.args
        .get("command")
        .and_then(serde_json::Value::as_str)
        .map_or_else(|| tool.args.to_string(), str::to_string)
}

fn draw_composer(frame: &mut Frame, area: Rect, app: &App, palette: Palette) {
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .padding(Padding::horizontal(3))
        .border_style(Style::default().fg(palette.border))
        .style(Style::default().bg(palette.background));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 {
        return;
    }

    let prompt = format!("{} ", app.prompt_symbol);
    let input = if app.input.is_empty() {
        prefixed_text(
            &prompt,
            "Send a message...",
            Style::default().fg(palette.muted),
            Style::default().fg(palette.accent),
        )
    } else {
        prefixed_text(
            &prompt,
            &app.input,
            Style::default().fg(palette.text),
            Style::default().fg(palette.accent),
        )
    };
    frame.render_widget(Paragraph::new(input).wrap(Wrap { trim: false }), inner);

    let before_cursor = &app.input[..app.cursor];
    let row = to_u16(before_cursor.chars().filter(|&ch| ch == '\n').count());
    let line_width = before_cursor
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .width();
    let col = if row == 0 {
        line_width.saturating_add(app.prompt_symbol.width() + 1)
    } else {
        line_width
    };
    let col = to_u16(col);
    let cursor_y = inner.y.saturating_add(row);
    let cursor_x = inner
        .x
        .saturating_add(col)
        .min(inner.right().saturating_sub(1));
    if cursor_y < inner.bottom() {
        frame.set_cursor_position((cursor_x, cursor_y));
    }
}

fn describe_tool(tool: &ToolUse) -> String {
    let command = tool_command(tool);
    let short: String = command.chars().take(160).collect();
    format!("{}: {short}", tool.name)
}

fn tool_result_excerpt(result_json: &serde_json::Value) -> String {
    let text = match result_json {
        serde_json::Value::Null => return String::new(),
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let mut excerpt = String::new();
    let mut truncated = false;
    for (index, line) in text.lines().enumerate() {
        if index >= 8 || excerpt.len() + line.len() > 600 {
            truncated = true;
            break;
        }
        if index > 0 {
            excerpt.push('\n');
        }
        excerpt.push_str(line);
    }
    if truncated {
        excerpt.push_str("\n…");
    }
    excerpt
}

fn draw_footer(frame: &mut Frame, area: Rect, app: &App, palette: Palette) {
    let area = area.inner(Margin {
        horizontal: 3,
        vertical: 0,
    });
    let mut line = format!(
        "{} {} · {} · {}% ctx · {}",
        app.model_id,
        app.provider_id,
        app.project_name,
        app.context_percent(),
        app.branch
    );
    if app.busy {
        line.push_str(" · working...");
    }
    if let Some(session_name) = &app.session_name {
        let separator = " · ";
        let remaining = usize::from(area.width).saturating_sub(line.width() + separator.width());
        let name = truncate_to_width(session_name, remaining);
        if !name.is_empty() {
            line.push_str(separator);
            line.push_str(&name);
        }
    }
    frame.render_widget(
        Paragraph::new(Span::styled(line, Style::default().fg(palette.muted))),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn test_app() -> App {
        App::new(
            Path::new("/tmp/project"),
            &Settings::default(),
            SessionRequest::default(),
        )
    }

    #[test]
    fn prompt_submission_sends_user_input_and_updates_session() {
        let mut app = test_app();
        app.input = "hello".into();
        app.cursor = app.input.len();
        let action = app.submit_input();

        assert!(
            matches!(action, Action::Send(op) if matches!(*op, Op::UserInput(ref text) if text == "hello"))
        );
        assert_eq!(app.messages.len(), 1);
        assert!(matches!(app.messages[0].speaker, Speaker::User));
        assert_eq!(app.messages[0].text, "hello");
        assert_eq!(app.session_name.as_deref(), Some("hello"));
        assert_eq!(app.input, "");
        assert!(app.busy);
    }

    #[test]
    fn ctrl_c_interrupts_a_busy_turn() {
        let mut app = test_app();
        app.busy = true;
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(matches!(action, Action::Send(op) if matches!(*op, Op::Interrupt)));
    }

    #[test]
    fn current_ante_theme_is_the_default() {
        let app = test_app();
        assert_eq!(app.theme, Theme::Ante);
        assert_eq!(app.theme.palette().background, Color::Rgb(30, 30, 30));
    }

    #[test]
    fn ctrl_t_cycles_all_themes_and_returns_to_the_default() {
        let mut app = test_app();
        let key = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL);

        assert!(matches!(app.handle_key(key), Action::None));
        assert_eq!(app.theme, Theme::Midnight);
        assert!(matches!(app.handle_key(key), Action::None));
        assert_eq!(app.theme, Theme::Light);
        assert!(matches!(app.handle_key(key), Action::None));
        assert_eq!(app.theme, Theme::Ante);
    }

    #[test]
    fn multiline_input_renders_one_line_per_input_line() -> Result<()> {
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.input = "one\ntwo".into();
        app.cursor = app.input.len();

        terminal.draw(|frame| draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let first: String = (3..12).map(|x| buffer[(x, 8)].symbol()).collect();
        let second: String = (3..12).map(|x| buffer[(x, 9)].symbol()).collect();
        assert!(first.starts_with("❯ one"));
        assert!(second.starts_with("two"));
        Ok(())
    }

    #[test]
    fn footer_shows_busy_indicator() -> Result<()> {
        let backend = TestBackend::new(80, 10);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.busy = true;

        terminal.draw(|frame| draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let row: String = (3..77).map(|x| buffer[(x, 9)].symbol()).collect();
        assert!(row.contains("working..."));
        Ok(())
    }

    #[test]
    fn ctrl_g_opens_the_external_editor() {
        let mut app = test_app();
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(matches!(action, Action::OpenEditor));
    }

    #[test]
    fn custom_prompt_symbol_is_rendered_with_theme_accent() -> Result<()> {
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend)?;
        let settings = Settings {
            prompt_symbol: "λ".into(),
            ..Settings::default()
        };
        let mut app = App::new(
            Path::new("/tmp/project"),
            &settings,
            SessionRequest::default(),
        );

        terminal.draw(|frame| draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let cell = &buffer[(3, 9)];
        assert_eq!(cell.symbol(), "λ");
        assert_eq!(cell.fg, Theme::Ante.palette().accent);
        assert_eq!(buffer[(0, 8)].symbol(), "─");
        assert_eq!(buffer[(0, 10)].symbol(), "─");
        Ok(())
    }

    #[test]
    fn display_uses_the_dark_background() -> Result<()> {
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.input = "hello".into();
        app.cursor = app.input.len();
        let _ = app.submit_input();
        for theme in [Theme::Ante, Theme::Midnight, Theme::Light] {
            app.theme = theme;
            terminal.draw(|frame| draw(frame, &mut app))?;
            let palette = theme.palette();
            let buffer = terminal.backend().buffer();
            assert!(
                buffer
                    .content
                    .iter()
                    .any(|cell| cell.bg == palette.background)
            );
            assert!(
                buffer
                    .content
                    .iter()
                    .any(|cell| cell.bg == palette.user_background)
            );
        }
        Ok(())
    }

    #[test]
    fn shift_or_alt_enter_inserts_a_newline_not_submit() {
        for modifiers in [KeyModifiers::SHIFT, KeyModifiers::ALT] {
            let mut app = test_app();
            app.input = "a".into();
            app.cursor = 1;
            let action = app.handle_key(KeyEvent::new(KeyCode::Enter, modifiers));
            assert!(matches!(action, Action::None));
            assert_eq!(app.input, "a\n");
            assert!(app.messages.is_empty());
        }
    }

    #[test]
    fn new_messages_follow_tail_and_scrolling_back_preserves_position() -> Result<()> {
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        for index in 0..40 {
            app.push_message(Speaker::Assistant, format!("message {index}"));
        }
        terminal.draw(|frame| draw(frame, &mut app))?;
        assert!(app.max_scroll > 0);
        assert!(app.follow_tail);
        assert_eq!(app.scroll, app.max_scroll);
        let bottom_scroll = app.scroll;

        let _ = app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert!(!app.follow_tail);
        let scrolled = app.scroll;
        assert!(scrolled < bottom_scroll);

        app.push_message(Speaker::Assistant, "new reply".into());
        assert_eq!(app.scroll, scrolled);
        assert!(!app.follow_tail);
        terminal.draw(|frame| draw(frame, &mut app))?;
        assert_eq!(app.scroll, scrolled);

        for _ in 0..50 {
            let _ = app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        }
        assert!(app.follow_tail);
        Ok(())
    }

    #[test]
    fn footer_shows_status_and_cuts_long_session_name() -> Result<()> {
        let backend = TestBackend::new(90, 12);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.model_id = "opencodego-fx:deepseek-v4.1-flash".into();
        app.provider_id = "openai-compatible".into();
        app.branch = "main".into();
        app.context = Some(ContextWindow {
            used_tokens: 42,
            limit_tokens: 100,
        });
        app.input = "a very long session name that should be cut".into();
        app.cursor = app.input.len();
        let _ = app.submit_input();
        app.busy = false;

        terminal.draw(|frame| draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let row: String = (3..87).map(|x| buffer[(x, 11)].symbol()).collect();
        let line = row.trim_end();
        assert!(line.starts_with(
            "opencodego-fx:deepseek-v4.1-flash openai-compatible · project · 42% ctx · main · "
        ));
        assert!(line.ends_with('…'));
        assert!(line.chars().count() <= 84);
        Ok(())
    }

    #[test]
    fn first_prompt_sets_the_session_name_once() {
        let mut app = test_app();
        app.input = "first task".into();
        app.cursor = app.input.len();
        let _ = app.submit_input();
        app.busy = false;
        app.input = "second task".into();
        app.cursor = app.input.len();
        let _ = app.submit_input();

        assert_eq!(app.session_name.as_deref(), Some("first task"));
        assert_eq!(app.messages.len(), 2);
    }
}
