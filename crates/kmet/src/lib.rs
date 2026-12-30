use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::{IsTerminal, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use ante_exec::{CommandOptions, run_with_timeout};
use ante_llm::types::{ContentPart, Message, Role};
use ante_protocol_shape::{
    ContextWindow, Effort, EventMsg, Evt, Id, McpServerInfo, ModelSpec, Op, SessionInfo,
    SessionRequest, SessionUpdate, ToolEnd, ToolUpdate, ToolUse, TurnEndStatus, Usage,
};
use anyhow::{Context as _, Result, bail, ensure};
use crossterm::{
    cursor::{MoveTo, SetCursorStyle},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
        MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    style::Print,
    terminal::{Clear as TerminalClear, ClearType},
};
use ratatui::{DefaultTerminal, layout::Rect};
use unicode_width::UnicodeWidthStr;

mod client;
mod clipboard;
mod commands;
mod completion;
mod context;
mod dialog;
mod editor;
mod freehand;
mod fuzzy;
mod headless;
mod herdr;
mod history;
mod keybindings;
mod logging;
mod models_dev;
pub mod session_store;
mod settings;
mod skills;
mod ui;
mod widget;

use chrono::{DateTime, Local, Utc};
use client::{Client, ClientEvent, Notice};
use commands::SlashSuggest;
use headless::OutputFormat;
use history::PromptHistory;
use keybindings::{
    KeyBindings, KeyCommand, KeyContext, KeyHints, KeyStroke, SequenceResolution,
    format_key_sequence,
};
use logging::SessionLogger;
use session_store::{
    ExportFormat, ListFilter, LoadedSession, SearchHit, SearchQuery, SessionStore,
    SessionStoreConfig, SessionSummary,
};
use settings::{CompletionSettings, Settings};
use skills::{Skill, SkillCatalog, skill_prompt};
use ui::symbols::Symbols;
use ui::theme::{self, Theme};
use widget::{
    Browser, BrowserColumn, BrowserItem, BrowserMode, InteractiveWidget, LogsWidget, McpServerItem,
    McpToolItem, McpWidget, Picker, PickerItem, Popup, PopupRow, QueueItem, QueueWidget,
    WidgetEvent, WidgetLoad, WidgetTarget, WidgetUpdate,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContextUsageDirection {
    Used,
    Remaining,
}

impl ContextUsageDirection {
    fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "used" | "usage" | "ascending" | "forward" | "0-100" | "0..100" | "0_to_100" => {
                Ok(Self::Used)
            }
            "remaining" | "free" | "left" | "descending" | "backward" | "100-0" | "100..0"
            | "100_to_0" => Ok(Self::Remaining),
            other => bail!(
                "unknown context_usage_direction '{other}'; expected 'used' (0% to 100%) or 'remaining' (100% to 0%)"
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputMode {
    Standard,
    Focus,
    Full,
}

impl OutputMode {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "standard" | "default" | "compact" | "normal" => Ok(Self::Standard),
            "focus" | "minimal" | "min" => Ok(Self::Focus),
            "full" | "expand" | "expanded" | "verbose" => Ok(Self::Full),
            other => {
                bail!("unknown output_mode '{other}'; expected 'standard', 'focus', or 'full'")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunState {
    Idle,
    Thinking,
    ExecutingTool,
    WaitingForTool,
    Completed,
    Failed,
    Interrupted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolStatus {
    Running,
    Completed,
    Failed,
}

#[derive(Clone, Debug)]
pub(crate) struct ToolEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) command: String,
    pub(crate) output: String,
    pub(crate) status: ToolStatus,
    pub(crate) duration: Option<Duration>,
    pub(crate) started: Option<Instant>,
    pub(crate) expanded: Option<bool>,
}

impl ToolEntry {
    pub(crate) fn is_expanded(&self, global: bool) -> bool {
        self.expanded.unwrap_or(global)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) kind: EntryKind,
}

#[derive(Clone, Debug)]
pub(crate) enum EntryKind {
    User(String),
    QueuedUser {
        id: u64,
        text: String,
    },
    Assistant(String),
    Thinking {
        text: String,
        duration: Option<Duration>,
    },
    Tool(ToolEntry),
    Info(String),
    Error(String),
}

enum Action {
    None,
    Quit,
    Send(Box<Op>),
    OpenEditor,
    Copy(String),
    CopyPopup(String),
    CopySelection(String),
    LoadWidget(WidgetLoad),
    RequestCompletion(completion::CompletionRequest),
    Shell {
        command: String,
        add_to_context: bool,
    },
    ShellDone(ShellResult),
}

struct ShellResult {
    command: String,
    add_to_context: bool,
    result: std::result::Result<String, String>,
}

impl Action {
    fn send(op: Op) -> Self {
        Self::Send(Box::new(op))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CellPos {
    pub(crate) row: u16,
    pub(crate) col: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextSelection {
    pub(crate) anchor: CellPos,
    pub(crate) focus: CellPos,
    pub(crate) dragging: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArchiveConfirm {
    id: Id,
    title: String,
    pub(crate) question: String,
}

#[derive(Clone, Debug)]
struct QueuedMessage {
    id: u64,
    text: String,
    op_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueueConfirm {
    id: Option<u64>,
    pub(crate) question: String,
}

const NEW_SESSION_VALUE: &str = "<new session>";

const QUEUE_CANCEL_STEER_PREFIX: &str = "\0kmet-cancel-steer:";
const MCP_DISCONNECT_PREFIX: &str = "\0kmet-mcp-disconnect:";

pub(crate) fn encode_mcp_disconnect(name: &str) -> String {
    format!("{MCP_DISCONNECT_PREFIX}{name}")
}

pub(crate) fn decode_mcp_disconnect(text: &str) -> Option<&str> {
    text.strip_prefix(MCP_DISCONNECT_PREFIX)
        .filter(|name| !name.is_empty())
}

pub(crate) fn encode_cancel_steer(ids: &[Id]) -> String {
    let ids = ids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    format!("{QUEUE_CANCEL_STEER_PREFIX}{ids}")
}

pub(crate) fn decode_cancel_steer(text: &str) -> Option<Vec<Id>> {
    let rest = text.strip_prefix(QUEUE_CANCEL_STEER_PREFIX)?;
    let ids: Vec<Id> = rest
        .split(',')
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<Id>().ok())
        .collect();
    (!ids.is_empty()).then_some(ids)
}

fn short_completion_preview(text: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let separator = if max_bytes > 3 { "..." } else { "" };
    if max_bytes <= 3 {
        return separator.chars().take(max_bytes).collect();
    }
    let budget = max_bytes - separator.len();
    let head_budget = budget / 2;
    let tail_budget = budget - head_budget;
    let head_end = text
        .char_indices()
        .map(|(index, _)| index)
        .take_while(|index| *index <= head_budget)
        .last()
        .unwrap_or(0);
    let tail_min = text.len().saturating_sub(tail_budget);
    let tail_start = text
        .char_indices()
        .map(|(index, _)| index)
        .find(|index| *index >= tail_min)
        .unwrap_or(text.len());
    if tail_start <= head_end {
        return format!("{}{separator}", &text[..head_end]);
    }
    format!("{}{separator}{}", &text[..head_end], &text[tail_start..])
}

fn recent_context_window(text: &str, max_bytes: usize) -> String {
    if max_bytes == 0 || text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

fn prompt_completion_indent(input: &str, token_start: usize, prompt_width: usize) -> u16 {
    let line_start = input[..token_start.min(input.len())]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let prompt_width = u16::try_from(prompt_width + 1).unwrap_or(u16::MAX);
    crate::ui::layout::HORIZONTAL_INSET
        .saturating_add(prompt_width)
        .saturating_add(
            u16::try_from(input[line_start..token_start.min(input.len())].width())
                .unwrap_or(u16::MAX),
        )
}

fn normalize_pasted_text(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(ch);
        }
    }
    normalized
}

fn placeholder_tokens(input: &str, pasted_texts: &[PastedText]) -> Vec<(usize, usize, u64)> {
    const PREFIX: &str = "[Pasted text #";
    let mut tokens = Vec::new();
    let mut search = 0;
    while let Some(relative) = input[search..].find(PREFIX) {
        let start = search + relative;
        let after = &input[start + PREFIX.len()..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            search = start + 1;
            continue;
        }
        let Ok(id) = after[..digits].parse::<u64>() else {
            search = start + 1;
            continue;
        };
        let rest = &after[digits..];
        let Some(meta) = rest.strip_prefix(" +") else {
            search = start + 1;
            continue;
        };
        let Some(close) = meta.find(']') else {
            break;
        };
        let meta = &meta[..close];
        let Some(rows) = meta.strip_suffix(" lines") else {
            search = start + 1;
            continue;
        };
        let end = start + PREFIX.len() + digits + 2 + close + 1;
        if !rows.is_empty()
            && rows.bytes().all(|byte| byte.is_ascii_digit())
            && pasted_texts.iter().any(|pasted| pasted.id == id)
        {
            tokens.push((start, end, id));
            search = end;
        } else {
            search = start + 1;
        }
    }
    tokens
}

fn queue_preview(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "(blank)".to_string();
    }
    let chars: Vec<char> = collapsed.chars().collect();
    if chars.len() <= 64 {
        collapsed
    } else {
        let head: String = chars.iter().take(48).copied().collect();
        let tail: String = chars.iter().skip(chars.len() - 14).copied().collect();
        format!("{head}…{tail}")
    }
}

fn queue_meta(text: &str) -> String {
    let lines = text.lines().count().max(1);
    let chars = text.chars().count();
    format!("{lines}L · {chars}c")
}

fn queue_prefix(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(24)
        .collect()
}

/// One collapsed large paste stored for expansion on submit.
#[derive(Clone, Debug)]
struct PastedText {
    id: u64,
    text: String,
}

const PASTE_PLACEHOLDER_MIN_ROWS: usize = 5;
const PASTE_PLACEHOLDER_MIN_CHARS: usize = 300;
const LOGS_PREVIEW_HISTORY: usize = 200;
const FLASH_NOTICE_TTL: Duration = Duration::from_secs(2);

#[derive(Debug)]
struct FlashNotice {
    text: String,
    expires_at: Instant,
}

#[derive(Clone, Debug)]
struct CompletionPending {
    id: u64,
    input: String,
    cursor: usize,
    token_start: usize,
    automatic: bool,
}

#[derive(Clone, Debug)]
struct CompletionPreview {
    base_input: String,
    base_cursor: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionTitleSource {
    None,
    FirstPrompt,
    Explicit,
}

#[allow(clippy::struct_excessive_bools)]
pub(crate) struct App {
    base_request: SessionRequest,
    project_path: PathBuf,
    store: Option<Arc<SessionStore>>,
    pub(crate) entries: Vec<Entry>,
    pub(crate) session_name: Option<String>,
    session_title_source: SessionTitleSource,
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    pub(crate) project_name: String,
    pub(crate) branch: String,
    pub(crate) context: Option<ContextWindow>,
    restored_estimate_tokens: Option<u32>,
    pub(crate) context_limit: Option<u32>,
    context_usage_direction: ContextUsageDirection,
    pub(crate) usage: Option<Usage>,
    pub(crate) state: RunState,
    pub(crate) streaming: bool,
    configured_output_mode: OutputMode,
    pub(crate) expanded_output: bool,
    pub(crate) input: String,
    pub(crate) cursor: usize,
    queued_messages: VecDeque<QueuedMessage>,
    next_queued_id: u64,
    awaiting_queue_id: Option<u64>,
    pasted_texts: Vec<PastedText>,
    next_pasted_id: u64,
    pub(crate) queue_confirm: Option<QueueConfirm>,
    pending_keys: Vec<KeyStroke>,
    pending_context: Option<KeyContext>,
    mcp_servers: Vec<McpServerItem>,
    pub(crate) scroll: usize,
    pub(crate) follow_tail: bool,
    pub(crate) max_scroll: usize,
    pub(crate) conversation_area: Rect,
    pub(crate) entry_bounds: Vec<(usize, u16, u16)>,
    pub(crate) selection: Option<TextSelection>,
    pub(crate) conversation_cells: Vec<Vec<String>>,
    pub(crate) conversation_rows: Vec<Option<(usize, usize)>>,
    pub(crate) entry_heights: Vec<Option<(u16, OutputMode, u64, usize)>>,
    pub(crate) symbols: Symbols,
    themes: Vec<Theme>,
    theme_index: usize,
    thinking_index: Option<usize>,
    thinking_started: Option<Instant>,
    turn_started: Option<Instant>,
    flash_notice: Option<FlashNotice>,
    active_session: Option<Id>,
    pub(crate) session_read_only: Option<Id>,
    pub(crate) archive_confirm: Option<ArchiveConfirm>,
    pub(crate) widget: Option<InteractiveWidget>,
    pub(crate) dialog: Option<dialog::Dialog>,
    pub(crate) suggest: SlashSuggest,
    history: PromptHistory,
    available_models: Vec<ModelSpec>,
    catalog_base_url: Option<String>,
    keybindings: KeyBindings,
    pub(crate) skills: Arc<SkillCatalog>,
    completion_request_id: u64,
    completion_pending: Option<CompletionPending>,
    completion_preview: Option<CompletionPreview>,
    completion_settings: CompletionSettings,
    completion_auto_paused: bool,
    skip_next_auto_completion: bool,
    logger: SessionLogger,
}

impl App {
    #[allow(clippy::too_many_lines)]
    fn new(project_path: &Path, settings: &Settings, base_request: SessionRequest) -> Self {
        let branch = git_branch_label(project_path);
        let project_name = project_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("-")
            .to_string();
        let (themes, theme_error) = match theme::available_themes(&settings.theme) {
            Ok(themes) => (themes, None),
            Err(error) => (
                vec![Theme::dark(), Theme::midnight(), Theme::light()],
                Some(error),
            ),
        };
        let (keybindings, keybindings_error) = match KeyBindings::from_settings(&settings.keys) {
            Ok(bindings) => (bindings, None),
            Err(error) => (KeyBindings::defaults(), Some(error)),
        };
        let (context_usage_direction, context_usage_direction_error) =
            match ContextUsageDirection::parse(&settings.context_usage_direction) {
                Ok(direction) => (direction, None),
                Err(error) => (ContextUsageDirection::Used, Some(error)),
            };
        let (configured_output_mode, output_mode_error) =
            match OutputMode::parse(&settings.output_mode) {
                Ok(mode) => (mode, None),
                Err(error) => (OutputMode::Standard, Some(error)),
            };
        let mut app = Self {
            base_request,
            project_path: project_path.to_path_buf(),
            store: None,
            entries: Vec::new(),
            session_name: None,
            session_title_source: SessionTitleSource::None,
            provider_id: settings.provider.clone(),
            model_id: settings.model.clone(),
            project_name,
            branch,
            context: None,
            restored_estimate_tokens: None,
            context_limit: Some(settings.context_limit).filter(|limit| *limit > 0),
            context_usage_direction,
            usage: None,
            state: RunState::Idle,
            streaming: false,
            configured_output_mode,
            expanded_output: configured_output_mode == OutputMode::Full,
            input: String::new(),
            cursor: 0,
            queued_messages: VecDeque::new(),
            next_queued_id: 1,
            awaiting_queue_id: None,
            pasted_texts: Vec::new(),
            next_pasted_id: 1,
            queue_confirm: None,
            pending_keys: Vec::new(),
            pending_context: None,
            mcp_servers: Vec::new(),
            scroll: 0,
            follow_tail: true,
            max_scroll: 0,
            conversation_area: Rect::default(),
            entry_bounds: Vec::new(),
            selection: None,
            conversation_cells: Vec::new(),
            conversation_rows: Vec::new(),
            entry_heights: Vec::new(),
            symbols: Symbols::from_settings(settings),
            themes,
            theme_index: 0,
            thinking_index: None,
            thinking_started: None,
            turn_started: None,
            flash_notice: None,
            active_session: None,
            session_read_only: None,
            archive_confirm: None,
            widget: None,
            dialog: None,
            suggest: SlashSuggest::default(),
            history: PromptHistory::new(),
            available_models: Vec::new(),
            catalog_base_url: settings.compatible_base_url(),
            keybindings,
            skills: Arc::new(SkillCatalog::default()),
            completion_request_id: 0,
            completion_pending: None,
            completion_preview: None,
            completion_settings: settings.completion.clone(),
            completion_auto_paused: false,
            skip_next_auto_completion: false,
            logger: SessionLogger::new(),
        };
        if let Some(error) = theme_error {
            app.push_entry(EntryKind::Error(format!("Theme configuration: {error}")));
        }
        if let Some(error) = keybindings_error {
            app.push_entry(EntryKind::Error(format!(
                "Keybindings configuration: {error}"
            )));
        }
        if let Some(error) = context_usage_direction_error {
            app.push_entry(EntryKind::Error(format!(
                "Context usage direction configuration: {error}"
            )));
        }
        if let Some(error) = output_mode_error {
            app.push_entry(EntryKind::Error(format!(
                "Output mode configuration: {error}"
            )));
        }
        app
    }

    fn with_store(mut self, store: Option<Arc<SessionStore>>) -> Self {
        self.store = store;
        self
    }

    fn with_logger(mut self, logger: SessionLogger) -> Self {
        self.logger = logger;
        self
    }

    fn with_history(mut self, history: PromptHistory) -> Self {
        self.history = history;
        self
    }

    fn with_skills(mut self, skills: Arc<SkillCatalog>) -> Self {
        for warning in skills.warnings() {
            self.push_entry(EntryKind::Error(warning.clone()));
        }
        self.skills = skills;
        self
    }

    fn restore_session(&mut self, session: &LoadedSession) {
        self.active_session = Some(session.meta.id);
        self.session_read_only = None;
        self.model_id.clone_from(&session.meta.model);
        self.base_request.model = Some(session.meta.model.clone());
        self.base_request.effort = session.meta.effort;
        self.session_name = session.title.clone().or_else(|| {
            session.messages.iter().find_map(|message| {
                if message.role != Role::User {
                    return None;
                }
                let text = message.content.as_text();
                let first = text.lines().map(str::trim).find(|line| !line.is_empty())?;
                Some(first.to_string())
            })
        });
        self.session_title_source = if self.session_name.is_some() {
            SessionTitleSource::Explicit
        } else {
            SessionTitleSource::None
        };
        self.entries = entries_from_messages(&session.messages);
        if let Some(error) = &session.last_error {
            self.entries.push(Entry {
                kind: EntryKind::Error(error.clone()),
            });
        }
        self.queued_messages.clear();
        self.awaiting_queue_id = None;
        self.queue_confirm = None;
        self.clear_pending_keys();
        if matches!(self.widget, Some(InteractiveWidget::Queue(_))) {
            self.widget = None;
        }
        let estimated = u32::try_from(freehand::estimate_messages_tokens(&session.messages))
            .unwrap_or(u32::MAX);
        self.restored_estimate_tokens = Some(estimated);
        self.context = self
            .context_limit
            .filter(|limit| *limit > 0)
            .map(|limit_tokens| ContextWindow {
                used_tokens: estimated,
                limit_tokens,
            });
        self.usage = None;
        self.state = RunState::Idle;
        self.streaming = false;
        self.scroll = 0;
        self.follow_tail = true;
        self.max_scroll = 0;
        self.conversation_area = Rect::default();
        self.entry_bounds.clear();
        self.selection = None;
        self.conversation_cells.clear();
        self.conversation_rows.clear();
        self.entry_heights.clear();
        self.thinking_index = None;
        self.thinking_started = None;
        self.turn_started = None;
        self.history.seed(
            session
                .messages
                .iter()
                .filter(|message| message.role == Role::User)
                .map(|message| message.content.as_text()),
        );
    }

    pub(crate) fn theme(&self) -> &Theme {
        &self.themes[self.theme_index]
    }

    fn next_theme(&mut self) {
        if !self.themes.is_empty() {
            self.theme_index = (self.theme_index + 1) % self.themes.len();
        }
    }

    fn adjust_effort(&mut self, increase: bool) -> Action {
        if self.reject_if_read_only() {
            return Action::None;
        }
        let levels = self
            .available_models
            .iter()
            .find(|model| model.id == self.model_id)
            .and_then(|model| model.supported_efforts.as_deref())
            .map_or_else(
                || Effort::ALL.to_vec(),
                |levels| {
                    let mut levels = levels.to_vec();
                    levels.sort();
                    levels.dedup();
                    levels
                },
            );
        if levels.is_empty() {
            return Action::None;
        }
        let current = self
            .base_request
            .effort
            .or_else(|| {
                self.available_models
                    .iter()
                    .find(|model| model.id == self.model_id)
                    .and_then(|model| model.effort)
            })
            .unwrap_or(Effort::Medium);
        let index = levels
            .iter()
            .rposition(|level| *level <= current)
            .unwrap_or(0);
        let next_index = if increase {
            (index + 1).min(levels.len() - 1)
        } else {
            index.saturating_sub(1)
        };
        let next = levels[next_index];
        if self.base_request.effort == Some(next) {
            return Action::None;
        }
        self.base_request.effort = Some(next);
        let context_limit = self
            .available_models
            .iter()
            .find(|model| model.id == self.model_id)
            .and_then(|model| model.context_limit)
            .or_else(|| self.context.map(|context| context.limit_tokens));
        self.push_entry(EntryKind::Info(format!("Effort changed to {next}")));
        Action::send(Op::UpdateSession(SessionUpdate {
            model: Some(ModelSpec {
                id: self.model_id.clone(),
                context_limit,
                effort: Some(next),
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    pub(crate) fn context_percent(&self) -> u32 {
        let used_percent = self.context.map_or(0, |context| {
            context
                .used_tokens
                .saturating_mul(100)
                .checked_div(context.limit_tokens)
                .unwrap_or(0)
        });
        match self.context_usage_direction {
            ContextUsageDirection::Used => used_percent,
            ContextUsageDirection::Remaining => 100u32.saturating_sub(used_percent),
        }
    }

    pub(crate) fn effort(&self) -> Option<Effort> {
        self.base_request.effort
    }

    pub(crate) fn queued_message_count(&self) -> usize {
        self.queued_messages.len()
    }

    fn show_flash_notice(&mut self, text: impl Into<String>) {
        self.flash_notice = Some(FlashNotice {
            text: text.into(),
            expires_at: Instant::now() + FLASH_NOTICE_TTL,
        });
    }

    fn active_flash_notice(&self) -> Option<&str> {
        self.flash_notice
            .as_ref()
            .filter(|notice| Instant::now() < notice.expires_at)
            .map(|notice| notice.text.as_str())
    }

    fn clear_expired_flash_notice(&mut self) {
        if self
            .flash_notice
            .as_ref()
            .is_some_and(|notice| Instant::now() >= notice.expires_at)
        {
            self.flash_notice = None;
        }
    }

    pub(crate) fn is_busy(&self) -> bool {
        matches!(
            self.state,
            RunState::Thinking | RunState::ExecutingTool | RunState::WaitingForTool
        )
    }

    pub(crate) fn active_action_name(&self) -> Option<&'static str> {
        match self.state {
            RunState::Thinking => {
                if self.streaming {
                    Some("Responding")
                } else {
                    Some("Thinking")
                }
            }
            RunState::ExecutingTool => {
                let running = self
                    .entries
                    .iter()
                    .rev()
                    .find_map(|entry| match &entry.kind {
                        EntryKind::Tool(tool) if tool.status == ToolStatus::Running => {
                            Some(tool.name.as_str())
                        }
                        _ => None,
                    });
                match running {
                    Some("Bash") => Some("Running Bash"),
                    Some(_) => Some("Running tool"),
                    None => Some("Executing tool"),
                }
            }
            RunState::WaitingForTool => Some("Thinking"),
            RunState::Idle | RunState::Completed | RunState::Failed | RunState::Interrupted => None,
        }
    }

    pub(crate) fn turn_elapsed(&self) -> Option<Duration> {
        self.is_busy().then(|| {
            self.turn_started
                .map_or(Duration::ZERO, |started| started.elapsed())
        })
    }

    pub(crate) fn live_thinking_elapsed(&self, index: usize) -> Option<Duration> {
        if self.thinking_index != Some(index) || index + 1 != self.entries.len() {
            return None;
        }
        self.thinking_started.map(|started| started.elapsed())
    }

    fn push_entry(&mut self, kind: EntryKind) {
        self.entries.push(Entry { kind });
    }

    fn prune_empty_assistant_entries(&mut self) {
        let old_thinking = self.thinking_index;
        let mut new_thinking = None;
        let mut entries = Vec::with_capacity(self.entries.len());
        for (index, entry) in self.entries.drain(..).enumerate() {
            if matches!(&entry.kind, EntryKind::Assistant(text) if text.trim().is_empty()) {
                continue;
            }
            if old_thinking == Some(index) {
                new_thinking = Some(entries.len());
            }
            entries.push(entry);
        }
        self.entries = entries;
        self.thinking_index = new_thinking;
    }

    fn set_input(&mut self, text: String) {
        self.cursor = text.len();
        self.input = text;
        self.reset_paste_state();
        self.history.stop_browsing();
        self.suggest.reset();
    }

    fn reset_paste_state(&mut self) {
        self.pasted_texts.clear();
        self.next_pasted_id = 1;
    }

    fn clear_input(&mut self) {
        let expanded = self.expanded_input();
        if !self.history.is_browsing() && !expanded.trim().is_empty() {
            self.history.push(&expanded);
        }
        self.input.clear();
        self.cursor = 0;
        self.reset_paste_state();
        self.history.stop_browsing();
        self.suggest.reset();
    }

    fn recall_history_prev(&mut self) -> bool {
        let Some(text) = self.history.prev(&self.input) else {
            return false;
        };
        self.input = text;
        self.cursor = self.input.len();
        self.suggest.dismiss();
        true
    }

    fn recall_history_next(&mut self) -> bool {
        let Some(text) = self.history.next() else {
            return false;
        };
        self.input = text;
        self.cursor = self.input.len();
        self.suggest.dismiss();
        true
    }

    pub(crate) fn inline_slash_hint(&self) -> Option<String> {
        if self.widget.is_some() || self.cursor != self.input.len() {
            return None;
        }
        self.suggest.inline_hint(&self.input, &self.skills)
    }

    fn read_only_message(&self) -> String {
        self.session_read_only.map_or_else(String::new, |id| {
            format!("Session {id} is read-only because another Kmet instance has it active.")
        })
    }

    fn reject_if_read_only(&mut self) -> bool {
        if self.session_read_only.is_none() {
            return false;
        }
        let message = self.read_only_message();
        self.push_entry(EntryKind::Error(message));
        true
    }

    fn begin_turn(&mut self) {
        self.thinking_index = None;
        self.thinking_started = None;
        self.turn_started = Some(Instant::now());
        self.state = RunState::Thinking;
        self.streaming = false;
        self.usage = None;
    }

    fn pause_thinking(&mut self) {
        let Some(index) = self.thinking_index else {
            self.thinking_started = None;
            return;
        };
        let Some(started) = self.thinking_started.take() else {
            return;
        };
        if let Some(Entry {
            kind: EntryKind::Thinking { duration, .. },
        }) = self.entries.get_mut(index)
        {
            let total = duration
                .unwrap_or_default()
                .saturating_add(started.elapsed());
            *duration = Some(total);
        }
    }

    fn finish_turn_thinking(&mut self) {
        self.pause_thinking();
        self.thinking_index = None;
    }

    fn add_thinking_delta(&mut self, delta: &str) {
        let index = if let Some(index) = self.thinking_index {
            if self.thinking_started.is_none() {
                if let Some(Entry {
                    kind: EntryKind::Thinking { text, .. },
                }) = self.entries.get_mut(index)
                    && !text.is_empty()
                {
                    text.push_str("\n\n");
                }
                self.thinking_started = Some(Instant::now());
            }
            index
        } else {
            self.entries.push(Entry {
                kind: EntryKind::Thinking {
                    text: String::new(),
                    duration: None,
                },
            });
            let index = self.entries.len() - 1;
            self.thinking_index = Some(index);
            self.thinking_started = Some(Instant::now());
            index
        };
        if let Some(Entry {
            kind: EntryKind::Thinking { text, .. },
        }) = self.entries.get_mut(index)
        {
            text.push_str(delta);
        }
        self.state = RunState::Thinking;
    }

    fn start_tool(&mut self, tool: ToolUse) {
        self.pause_thinking();
        let command = tool_command(&tool);
        let name = self.display_tool_name(&tool.name);
        self.push_entry(EntryKind::Tool(ToolEntry {
            id: tool.id,
            name,
            command,
            output: String::new(),
            status: ToolStatus::Running,
            duration: None,
            started: Some(Instant::now()),
            expanded: None,
        }));
        self.state = RunState::ExecutingTool;
    }

    fn update_tool(&mut self, update: &ToolUpdate) {
        if let Some(Entry {
            kind: EntryKind::Tool(tool),
        }) = self.entries.iter_mut().find(|entry| {
            matches!(
                &entry.kind,
                EntryKind::Tool(tool) if tool.id.as_str() == update.tool_use_id.as_str()
            )
        }) {
            if !tool.output.is_empty() {
                tool.output.push('\n');
            }
            tool.output.push_str(&update.message);
        }
        self.state = RunState::ExecutingTool;
    }

    fn end_tool(&mut self, end: &ToolEnd) {
        let output = result_text(&end.result_json);
        let failed = end.status.is_error();
        if let Some(Entry {
            kind: EntryKind::Tool(tool),
        }) = self.entries.iter_mut().find(|entry| {
            matches!(
                &entry.kind,
                EntryKind::Tool(tool) if tool.id.as_str() == end.tool_use_id.as_str()
            )
        }) {
            tool.output = output;
            tool.status = if failed {
                ToolStatus::Failed
            } else {
                ToolStatus::Completed
            };
            tool.duration = tool.started.take().map(|started| started.elapsed());
        }
        self.state = RunState::WaitingForTool;
    }

    fn finish_running_tools(&mut self, interrupted: bool) {
        for entry in &mut self.entries {
            if let EntryKind::Tool(tool) = &mut entry.kind
                && tool.status == ToolStatus::Running
            {
                tool.status = ToolStatus::Failed;
                tool.duration = tool.started.take().map(|started| started.elapsed());
                if interrupted && tool.output.is_empty() {
                    tool.output = "interrupted".to_string();
                }
            }
        }
    }

    const MOUSE_SCROLL_LINES: usize = 3;

    pub(crate) fn output_mode(&self) -> OutputMode {
        if self.expanded_output {
            OutputMode::Full
        } else {
            match self.configured_output_mode {
                OutputMode::Full => OutputMode::Standard,
                mode => mode,
            }
        }
    }

    fn toggle_all_output(&mut self) {
        self.expanded_output = !self.expanded_output;
        for entry in &mut self.entries {
            if let EntryKind::Tool(tool) = &mut entry.kind {
                tool.expanded = None;
            }
        }
    }

    fn toggle_tool_entry(&mut self, index: usize) {
        if self.output_mode() == OutputMode::Focus {
            self.toggle_all_output();
            return;
        }
        let global = self.expanded_output;
        if let Some(Entry {
            kind: EntryKind::Tool(tool),
        }) = self.entries.get_mut(index)
        {
            tool.expanded = Some(!tool.is_expanded(global));
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) -> Action {
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if let Some(
                    widget @ (InteractiveWidget::Popup(_)
                    | InteractiveWidget::Logs(_)
                    | InteractiveWidget::Browser(_)
                    | InteractiveWidget::Queue(_)),
                ) = self.widget.as_mut()
                {
                    widget.scroll_up(Self::MOUSE_SCROLL_LINES);
                } else {
                    self.scroll_up(Self::MOUSE_SCROLL_LINES);
                }
                Action::None
            }
            MouseEventKind::ScrollDown => {
                if let Some(
                    widget @ (InteractiveWidget::Popup(_)
                    | InteractiveWidget::Logs(_)
                    | InteractiveWidget::Browser(_)),
                ) = self.widget.as_mut()
                {
                    widget.scroll_down(Self::MOUSE_SCROLL_LINES);
                } else {
                    self.scroll_down(Self::MOUSE_SCROLL_LINES);
                }
                Action::None
            }
            MouseEventKind::Moved => {
                if let Some(InteractiveWidget::Browser(browser)) = self.widget.as_mut() {
                    browser.update_hover(mouse.column, mouse.row);
                }
                Action::None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if matches!(
                    self.widget,
                    Some(
                        InteractiveWidget::Popup(_)
                            | InteractiveWidget::Logs(_)
                            | InteractiveWidget::Browser(_)
                            | InteractiveWidget::Queue(_),
                    )
                ) {
                    return Action::None;
                }
                if let Some(pos) = self.conversation_point(mouse.column, mouse.row) {
                    self.selection = Some(TextSelection {
                        anchor: pos,
                        focus: pos,
                        dragging: true,
                    });
                } else {
                    self.selection = None;
                }
                Action::None
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self
                    .selection
                    .as_ref()
                    .is_some_and(|selection| selection.dragging)
                {
                    let focus = self.clamped_conversation_point(mouse.column, mouse.row);
                    if let Some(selection) = self.selection.as_mut() {
                        selection.focus = focus;
                    }
                }
                Action::None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(mut selection) = self.selection.take() else {
                    return Action::None;
                };
                if !selection.dragging {
                    self.selection = Some(selection);
                    return Action::None;
                }
                selection.dragging = false;
                if selection.anchor == selection.focus {
                    if let Some(&(index, _, _)) = self
                        .entry_bounds
                        .iter()
                        .find(|&&(_, top, bottom)| mouse.row >= top && mouse.row < bottom)
                    {
                        self.toggle_tool_entry(index);
                    }
                    return Action::None;
                }
                let text = self.selected_conversation_text(&selection);
                if text.is_empty() {
                    return Action::None;
                }
                self.selection = Some(selection);
                Action::CopySelection(text)
            }
            _ => Action::None,
        }
    }

    fn conversation_point(&self, column: u16, row: u16) -> Option<CellPos> {
        let area = self.conversation_area;
        if area.width == 0 || area.height == 0 {
            return None;
        }
        (column >= area.x && column < area.right() && row >= area.y && row < area.bottom())
            .then_some(CellPos { row, col: column })
    }

    fn clamped_conversation_point(&self, column: u16, row: u16) -> CellPos {
        let area = self.conversation_area;
        let max_col = area.right().saturating_sub(1);
        let max_row = area.bottom().saturating_sub(1);
        CellPos {
            row: row.clamp(area.y, max_row),
            col: column.clamp(area.x, max_col),
        }
    }

    fn selected_conversation_text(&self, selection: &TextSelection) -> String {
        let area = self.conversation_area;
        let start = selection.anchor.min(selection.focus);
        let end = selection.anchor.max(selection.focus);
        let mut rows = (start.row..=end.row).peekable();
        let mut segments = Vec::new();

        while let Some(row) = rows.next() {
            let rel_row = usize::from(row.saturating_sub(area.y));
            let Some((index, local_line)) = self.conversation_rows.get(rel_row).copied().flatten()
            else {
                segments.push(String::new());
                continue;
            };
            if let Some(Entry {
                kind: EntryKind::Assistant(text),
            }) = self.entries.get(index)
            {
                let mut last_row = row;
                let mut last_line = local_line;
                while let Some(&next) = rows.peek() {
                    let next_rel = usize::from(next.saturating_sub(area.y));
                    match self.conversation_rows.get(next_rel).copied().flatten() {
                        Some((next_index, line)) if next_index == index => {
                            rows.next();
                            last_row = next;
                            last_line = line;
                        }
                        _ => break,
                    }
                }
                let columns = ui::components::markdown::source_columns(
                    text,
                    area.width,
                    &self.symbols,
                    ui::styles::Styles::new(self.theme().palette),
                );
                let first_col = if row == start.row {
                    start.col.saturating_sub(area.x)
                } else {
                    0
                };
                let last_col = if last_row == end.row {
                    end.col.saturating_sub(area.x)
                } else {
                    area.width.saturating_sub(1)
                };
                if let Some(source) = exact_markdown_selection(
                    text,
                    &columns,
                    (local_line, first_col),
                    (last_line, last_col),
                ) {
                    segments.push(source.to_string());
                } else {
                    segments.extend(
                        (row..=last_row).map(|row| self.selected_rendered_row(row, start, end, 2)),
                    );
                }
            } else {
                segments.push(self.selected_rendered_row(row, start, end, 0));
            }
        }
        segments.join("\n").trim_end().to_string()
    }

    fn selected_rendered_row(&self, row: u16, start: CellPos, end: CellPos, gutter: u16) -> String {
        let area = self.conversation_area;
        let first = if row == start.row {
            start.col.saturating_sub(area.x)
        } else {
            0
        };
        let last = if row == end.row {
            end.col.saturating_sub(area.x)
        } else {
            area.width.saturating_sub(1)
        };
        self.conversation_cells
            .get(usize::from(row.saturating_sub(area.y)))
            .into_iter()
            .flat_map(|cells| {
                cells
                    .iter()
                    .take(usize::from(last) + 1)
                    .skip(usize::from(first.max(gutter)))
            })
            .map(String::as_str)
            .collect::<String>()
            .trim_end()
            .to_string()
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

    fn clear_pending_keys(&mut self) {
        self.pending_keys.clear();
        self.pending_context = None;
    }

    fn active_key_context(&self) -> Option<KeyContext> {
        if self.archive_confirm.is_some() || self.queue_confirm.is_some() {
            return None;
        }
        if let Some(widget) = self.widget.as_ref() {
            Some(widget.context())
        } else {
            Some(KeyContext::Composer)
        }
    }

    pub(crate) fn pending_key_hints(&self) -> Option<KeyHints> {
        if self.pending_keys.is_empty() {
            return None;
        }
        let context = self.active_key_context()?;
        if self.pending_context != Some(context) {
            return None;
        }
        let entries = self.keybindings.pending_hints(context, &self.pending_keys);
        if entries.is_empty() {
            None
        } else {
            Some(KeyHints {
                prefix: format_key_sequence(&self.pending_keys),
                entries,
            })
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Action {
        self.selection = None;
        if let Some(dialog) = self.dialog.as_mut() {
            if dialog.is_closed() {
                self.dialog = None;
            } else if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
                return Action::send(Op::Interrupt);
            } else if let Some(reply) = dialog.key(key)
                && let Some(dialog) = self.dialog.take()
            {
                dialog.finish(reply);
            }
            return Action::None;
        }
        if self.archive_confirm.is_some() {
            self.clear_pending_keys();
            return self.handle_archive_confirm_key(key);
        }
        if self.queue_confirm.is_some() {
            self.clear_pending_keys();
            return self.handle_queue_confirm_key(key);
        }
        if matches!(
            self.widget.as_ref(),
            Some(InteractiveWidget::Picker(picker)) if picker.target == WidgetTarget::PromptCompletion
        ) {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let shift = key.modifiers.contains(KeyModifiers::SHIFT);
            let alt = key.modifiers.contains(KeyModifiers::ALT);
            let forward = (key.code == KeyCode::Tab && !ctrl && !alt && !shift)
                || (key.code == KeyCode::Down && !ctrl && !alt)
                || (ctrl && matches!(key.code, KeyCode::Char('n' | 'j')));
            let backward = key.code == KeyCode::BackTab
                || (key.code == KeyCode::Tab && shift && !ctrl && !alt)
                || (key.code == KeyCode::Up && !ctrl && !alt)
                || (ctrl && matches!(key.code, KeyCode::Char('p' | 'k')));
            if forward {
                self.move_prompt_completion(true);
                return Action::None;
            }
            if backward {
                self.move_prompt_completion(false);
                return Action::None;
            }
            if key.code == KeyCode::Enter && !ctrl && !alt {
                if self.completion_preview.is_some() {
                    self.completion_preview = None;
                    self.widget = None;
                    self.skip_next_auto_completion = true;
                } else {
                    self.widget = None;
                    self.insert('\n');
                }
                return Action::None;
            }
            if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('c')) {
                self.cancel_prompt_completion();
                return Action::None;
            }
            if !ctrl
                && !alt
                && matches!(
                    key.code,
                    KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
                )
            {
                self.completion_preview = None;
                self.widget = None;
                self.skip_next_auto_completion = false;
            }
        }
        if self.widget.is_some() {
            return self.handle_widget_key(key);
        }
        let had_pending = !self.pending_keys.is_empty();
        if !had_pending && let Some(action) = self.handle_suggest_key(key) {
            return action;
        }
        if let Some(action) = self.dispatch_sequence_key(key, KeyContext::Composer) {
            return action;
        }
        if had_pending && let Some(action) = self.handle_suggest_key(key) {
            return action;
        }
        if !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && let KeyCode::Char(ch) = key.code
        {
            self.insert(ch);
        }
        Action::None
    }

    fn handle_widget_key(&mut self, key: KeyEvent) -> Action {
        let Some(context) = self.widget.as_ref().map(InteractiveWidget::context) else {
            self.clear_pending_keys();
            return Action::None;
        };
        if let Some(action) = self.dispatch_sequence_key(key, context) {
            return action;
        }
        if self
            .widget
            .as_ref()
            .is_some_and(InteractiveWidget::accepts_text_input)
        {
            let event = match self.widget.as_mut() {
                Some(widget) => widget.handle_text_input(key),
                None => WidgetEvent::None,
            };
            return self.apply_widget_event(event);
        }
        Action::None
    }

    fn dispatch_sequence_key(&mut self, key: KeyEvent, context: KeyContext) -> Option<Action> {
        enum Outcome {
            Complete(Vec<KeyCommand>, KeyContext),
            CompleteAndPending(Vec<KeyCommand>, KeyContext),
            Pending,
            None,
        }

        if self
            .pending_context
            .is_some_and(|pending| pending != context)
        {
            self.clear_pending_keys();
        }
        let stroke = KeyStroke::from_key_event(key);
        let had_pending = !self.pending_keys.is_empty();
        let mut candidate = self.pending_keys.clone();
        candidate.push(stroke);
        let mut retried = false;
        loop {
            let outcome = match self.keybindings.resolve_sequence(context, &candidate) {
                SequenceResolution::Complete(resolved) => {
                    Outcome::Complete(resolved.commands.to_vec(), resolved.context)
                }
                SequenceResolution::CompleteAndPending(resolved) => {
                    Outcome::CompleteAndPending(resolved.commands.to_vec(), resolved.context)
                }
                SequenceResolution::Pending => Outcome::Pending,
                SequenceResolution::None => Outcome::None,
            };
            match outcome {
                Outcome::Complete(commands, source) => {
                    self.clear_pending_keys();
                    return Some(self.execute_resolved_sequence(context, source, &commands));
                }
                Outcome::CompleteAndPending(commands, source) => {
                    self.pending_keys = candidate;
                    self.pending_context = Some(context);
                    return Some(self.execute_resolved_sequence(context, source, &commands));
                }
                Outcome::Pending => {
                    self.pending_keys = candidate;
                    self.pending_context = Some(context);
                    return Some(Action::None);
                }
                Outcome::None => {
                    if had_pending && !retried {
                        self.clear_pending_keys();
                        retried = true;
                        candidate = vec![stroke];
                        continue;
                    }
                    self.clear_pending_keys();
                    return None;
                }
            }
        }
    }

    fn execute_resolved_sequence(
        &mut self,
        context: KeyContext,
        source: KeyContext,
        commands: &[KeyCommand],
    ) -> Action {
        if context == KeyContext::Composer || source == KeyContext::Global {
            return self.execute_key_commands(commands);
        }
        let event = match self.widget.as_mut() {
            Some(widget) => widget.apply_commands(commands),
            None => WidgetEvent::None,
        };
        self.apply_widget_event(event)
    }

    fn execute_key_commands(&mut self, commands: &[KeyCommand]) -> Action {
        let mut action = Action::None;
        for command in commands {
            let next = self.execute_key_command(command);
            if !matches!(next, Action::None) {
                action = next;
                if matches!(action, Action::Quit) {
                    return action;
                }
            }
        }
        action
    }

    fn apply_widget_event(&mut self, event: WidgetEvent) -> Action {
        match event {
            WidgetEvent::None => Action::None,
            WidgetEvent::Cancel => {
                self.widget = None;
                Action::None
            }
            WidgetEvent::Select {
                target,
                value,
                effort,
            } => {
                if target == WidgetTarget::PromptCompletion {
                    let before = self.input.clone();
                    let range = self.selected_insert_range();
                    if let Some(range) = range
                        && self.input.get(range.clone()).is_some()
                    {
                        self.cursor = range.start + value.len();
                        self.input.replace_range(range, &value);
                    }
                    self.skip_next_auto_completion = self.input != before;
                    self.completion_preview = None;
                    self.widget = None;
                    return Action::None;
                }
                self.widget = None;
                self.apply_widget_selection(target, &value, effort)
            }
            WidgetEvent::Archive { target, value } => {
                self.begin_archive(target, &value);
                Action::None
            }
            WidgetEvent::QueueRemove { id } => self.request_queue_remove(id),
            WidgetEvent::QueueRemoveAll => self.request_queue_remove_all(),
            WidgetEvent::McpDisconnect { name } => self.request_mcp_disconnect(&name),
            WidgetEvent::Search { target, query } => self.start_widget_search(target, &query),
            WidgetEvent::CopyPopup(text) => Action::CopyPopup(text),
        }
    }

    fn handle_suggest_key(&mut self, key: KeyEvent) -> Option<Action> {
        let catalog = Arc::clone(&self.skills);
        let matches = self.suggest.matches(&self.input, &catalog);
        if matches.is_empty() {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        if ctrl && !alt {
            match key.code {
                KeyCode::Char('p') => {
                    self.suggest.move_up(matches.len());
                    return Some(Action::None);
                }
                KeyCode::Char('n') => {
                    self.suggest.move_down(matches.len());
                    return Some(Action::None);
                }
                _ => return None,
            }
        }
        if alt {
            return None;
        }

        match key.code {
            KeyCode::Up if !shift => {
                self.suggest.move_up(matches.len());
                Some(Action::None)
            }
            KeyCode::Down if !shift => {
                self.suggest.move_down(matches.len());
                Some(Action::None)
            }
            KeyCode::Esc => {
                self.suggest.dismiss();
                Some(Action::None)
            }
            KeyCode::Tab if !shift => {
                if let Some(choice) = self.suggest.selected_match(&self.input, &catalog) {
                    self.apply_slash_completion(choice);
                }
                Some(Action::None)
            }
            KeyCode::Right if !shift && self.cursor == self.input.len() => {
                if let Some(choice) = self.suggest.selected_match(&self.input, &catalog) {
                    self.apply_slash_completion(choice);
                    return Some(Action::None);
                }
                None
            }
            KeyCode::Enter if !shift => {
                let query = self.input.strip_prefix('/').unwrap_or_default();
                if commands::find_command(query).is_some() {
                    return None;
                }
                let choice = self.suggest.selected_match(&self.input, &catalog)?;
                if choice.is_skill() && choice.name().eq_ignore_ascii_case(query) {
                    self.input = format!("/{}", choice.name());
                    self.cursor = self.input.len();
                    self.suggest.reset();
                    return Some(self.submit_input());
                }
                if choice.takes_args() {
                    self.apply_slash_completion(choice);
                    Some(Action::None)
                } else {
                    self.input = format!("/{}", choice.name());
                    self.cursor = self.input.len();
                    self.suggest.reset();
                    Some(self.submit_input())
                }
            }
            _ => None,
        }
    }

    fn apply_slash_completion(&mut self, choice: commands::SlashChoice<'_>) {
        if choice.takes_args() {
            self.input = format!("/{} ", choice.name());
            self.cursor = self.input.len();
            self.suggest.reset();
        } else {
            self.input = format!("/{}", choice.name());
            self.cursor = self.input.len();
            self.suggest.dismiss();
        }
    }

    fn execute_key_command(&mut self, command: &KeyCommand) -> Action {
        match command {
            KeyCommand::Submit => return self.submit_input(),
            KeyCommand::InsertNewline => self.insert('\n'),
            KeyCommand::Interrupt => {
                return if self.is_busy() {
                    Action::send(Op::Interrupt)
                } else {
                    Action::None
                };
            }
            KeyCommand::InterruptOrClear => {
                if self.is_busy() {
                    return Action::send(Op::Interrupt);
                }
                self.clear_input();
            }
            KeyCommand::Quit => return Action::Quit,
            KeyCommand::QuitIfEmpty if self.input.is_empty() && !self.is_busy() => {
                return Action::Quit;
            }
            KeyCommand::QuitIfEmpty
            | KeyCommand::NoOp
            | KeyCommand::MoveUp
            | KeyCommand::MoveDown
            | KeyCommand::PageUp
            | KeyCommand::PageDown
            | KeyCommand::Home
            | KeyCommand::End
            | KeyCommand::Accept
            | KeyCommand::Cancel
            | KeyCommand::ClearQuery
            | KeyCommand::DeleteQueryChar
            | KeyCommand::ToggleSearch
            | KeyCommand::Archive
            | KeyCommand::DeleteSelected
            | KeyCommand::QueueRemove
            | KeyCommand::QueueRemoveAll
            | KeyCommand::ShowDetails
            | KeyCommand::Disconnect
            | KeyCommand::CopyPopup => {}
            KeyCommand::OpenEditor => return Action::OpenEditor,
            KeyCommand::CompletePrompt => return self.request_prompt_completion(false),
            KeyCommand::ToggleOutput => self.toggle_all_output(),
            KeyCommand::NextTheme => self.next_theme(),
            KeyCommand::IncreaseEffort => return self.adjust_effort(true),
            KeyCommand::DecreaseEffort => return self.adjust_effort(false),
            KeyCommand::MoveLineStart => self.cursor = 0,
            KeyCommand::MoveLineEnd => self.cursor = self.input.len(),
            KeyCommand::MoveLeft => self.move_left(),
            KeyCommand::MoveRight => self.move_right(),
            KeyCommand::MoveUpOrScrollUp => {
                if !self.move_vertical(true) && !self.recall_history_prev() {
                    self.scroll_up(1);
                }
            }
            KeyCommand::MoveDownOrScrollDown => {
                if !self.move_vertical(false) && !self.recall_history_next() {
                    self.scroll_down(1);
                }
            }
            KeyCommand::HistoryPrev => {
                let _ = self.recall_history_prev();
            }
            KeyCommand::HistoryNext => {
                let _ = self.recall_history_next();
            }
            KeyCommand::DeleteCharBackward => self.delete_before_cursor(),
            KeyCommand::DeleteCharForward => self.delete_at_cursor(),
            KeyCommand::ScrollUpPage => self.scroll_up(4),
            KeyCommand::ScrollDownPage => self.scroll_down(4),
            KeyCommand::ScrollUp => self.scroll_up(1),
            KeyCommand::ScrollDown => self.scroll_down(1),
            KeyCommand::ClearInput => self.clear_input(),
            KeyCommand::ShowKeybindings => self.command_keybindings(),
            KeyCommand::ShowQueue => return self.command_queue(),
            KeyCommand::CopyLastOutput => return self.command_copy(),
            KeyCommand::Slash(cmd) => return self.handle_slash_command(cmd),
        }
        Action::None
    }

    fn submit_input(&mut self) -> Action {
        let original = self.expanded_input();
        let trimmed = original.trim();
        if trimmed.is_empty() {
            return Action::None;
        }
        if !trimmed.starts_with('/') && self.reject_if_read_only() {
            return Action::None;
        }
        if self.is_busy() && trimmed.starts_with('/') {
            let command = trimmed
                .strip_prefix('/')
                .unwrap_or_default()
                .split_whitespace()
                .next()
                .unwrap_or_default();
            if !matches!(
                command,
                "queue"
                    | "queued"
                    | "mcp"
                    | "info"
                    | "logs"
                    | "log"
                    | "rename"
                    | "name"
                    | "keybindings"
                    | "keys"
                    | "exit"
                    | "quit"
            ) {
                self.push_entry(EntryKind::Info(
                    "Commands are not available while a turn is running.".into(),
                ));
                return Action::None;
            }
        }
        if let Some(command) = trimmed.strip_prefix("!!") {
            return self.shell_action(command, false, "!!<bash command>");
        }
        if let Some(command) = trimmed.strip_prefix('!') {
            return self.shell_action(command, true, "!<bash command>");
        }
        self.history.push(&original);
        if let Some(slash) = trimmed.strip_prefix('/') {
            self.input.clear();
            self.cursor = 0;
            self.reset_paste_state();
            self.suggest.reset();
            return self.handle_slash_command(slash);
        }
        if self.session_name.is_none() {
            let first_line = trimmed.lines().next().unwrap_or_default().trim();
            if !first_line.is_empty() {
                self.session_name = Some(first_line.to_string());
                self.session_title_source = SessionTitleSource::FirstPrompt;
            }
        }
        self.input.clear();
        self.cursor = 0;
        self.reset_paste_state();
        self.suggest.reset();
        self.scroll = 0;
        self.follow_tail = true;
        if self.is_busy() {
            let id = self.next_queued_id;
            self.next_queued_id = self.next_queued_id.saturating_add(1);
            self.queued_messages.push_back(QueuedMessage {
                id,
                text: original.clone(),
                op_id: None,
            });
            self.awaiting_queue_id = Some(id);
            self.push_entry(EntryKind::QueuedUser {
                id,
                text: original.clone(),
            });
            self.refresh_queue_widget();
            Action::send(Op::Steer(original))
        } else {
            self.push_entry(EntryKind::User(original.clone()));
            self.begin_turn();
            Action::send(Op::UserInput(original))
        }
    }

    fn shell_action(&mut self, command: &str, add_to_context: bool, usage: &str) -> Action {
        let command = command.trim();
        if command.is_empty() {
            self.push_entry(EntryKind::Error(format!("Usage: {usage}")));
            return Action::None;
        }
        if add_to_context && self.is_busy() {
            self.push_entry(EntryKind::Info(
                "Shell context commands are not available while a turn is running.".into(),
            ));
            return Action::None;
        }
        self.input.clear();
        self.cursor = 0;
        self.reset_paste_state();
        self.suggest.reset();
        Action::Shell {
            command: command.to_owned(),
            add_to_context,
        }
    }

    fn start_new_session(&mut self) -> Action {
        self.entries.clear();
        self.queued_messages.clear();
        self.awaiting_queue_id = None;
        self.queue_confirm = None;
        self.clear_pending_keys();
        self.widget = None;
        self.session_name = None;
        self.session_title_source = SessionTitleSource::None;
        self.context = None;
        self.usage = None;
        self.streaming = false;
        self.state = RunState::Idle;
        self.scroll = 0;
        self.follow_tail = true;
        self.max_scroll = 0;
        self.selection = None;
        self.conversation_cells.clear();
        self.conversation_rows.clear();
        self.thinking_index = None;
        self.thinking_started = None;
        self.turn_started = None;
        self.active_session = None;
        self.session_read_only = None;
        Action::send(Op::StartSession(self.base_request.clone()))
    }

    fn handle_slash_command(&mut self, slash: &str) -> Action {
        let mut parts = slash.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or_default().trim();
        let rest = parts.next().unwrap_or_default().trim();
        if self.session_read_only.is_some() && !slash_command_allowed_read_only(name) {
            let message = self.read_only_message();
            self.push_entry(EntryKind::Error(message));
            return Action::None;
        }
        match name {
            "exit" | "quit" => Action::Quit,
            "clear" | "new" => self.start_new_session(),
            "editor" | "edit" => Action::OpenEditor,
            "copy" => self.command_copy(),
            "model" | "models" => self.command_model(rest),
            "session" | "sessions" => self.command_sessions(rest),
            "queue" | "queued" => self.command_queue(),
            "mcp" => self.command_mcp(),
            "rename" | "name" => self.command_rename(rest),
            "resume" => self.command_resume(rest),
            "info" => {
                self.command_info();
                Action::None
            }
            "logs" | "log" => {
                self.command_logs();
                Action::None
            }
            "search" => self.command_search(rest),
            "delete" => {
                self.command_delete(rest);
                Action::None
            }
            "export" => {
                self.command_export(rest);
                Action::None
            }
            "keybindings" | "keys" => {
                self.command_keybindings();
                Action::None
            }
            "skill" => self.command_skill(rest),
            "skills" => {
                self.command_skills();
                Action::None
            }
            "help" => {
                self.command_help();
                Action::None
            }
            other => {
                let catalog = Arc::clone(&self.skills);
                let Some(skill) = catalog.get(other) else {
                    self.push_entry(EntryKind::Info(format!("Unknown command: /{other}")));
                    return Action::None;
                };
                self.invoke_skill(skill, rest)
            }
        }
    }

    fn command_model(&mut self, rest: &str) -> Action {
        let model_id = rest.trim();
        if !model_id.is_empty() {
            let context_limit = self
                .available_models
                .iter()
                .find(|model| model.id == model_id)
                .and_then(|model| model.context_limit);
            return self.select_model(model_id, context_limit, None);
        }
        self.widget = Some(InteractiveWidget::Picker(
            Picker::loading(
                WidgetTarget::Model,
                format!("Select model ({})", self.provider_id),
                "No models matched. Use /model <id> to set one.",
                "Loading models...",
            )
            .with_effort_slider(self.base_request.effort),
        ));
        Action::LoadWidget(WidgetLoad::Models)
    }

    fn select_model(
        &mut self,
        model_id: &str,
        context_limit: Option<u32>,
        effort: Option<Effort>,
    ) -> Action {
        if self.reject_if_read_only() {
            return Action::None;
        }
        let model_id = model_id.trim();
        if model_id.is_empty() {
            self.push_entry(EntryKind::Error("Model id must not be empty.".into()));
            return Action::None;
        }
        if self.model_id != model_id {
            self.model_id = model_id.to_string();
            self.context = None;
            self.restored_estimate_tokens = None;
        }
        let unsupported_effort = self
            .available_models
            .iter()
            .find(|model| model.id == model_id)
            .and_then(|model| model.supported_efforts.as_deref())
            .is_some_and(<[Effort]>::is_empty);
        let effective_effort = if let Some(effort) = effort {
            Some(effort)
        } else if unsupported_effort {
            None
        } else {
            self.base_request.effort
        };
        self.base_request.effort = effective_effort;
        self.base_request.model = Some(model_id.to_string());
        let effort_note =
            effective_effort.map_or_else(String::new, |effort| format!(" · effort {effort}"));
        self.push_entry(EntryKind::Info(format!(
            "Model changed to {model_id}{effort_note}"
        )));
        Action::send(Op::UpdateSession(SessionUpdate {
            model: Some(ModelSpec {
                id: model_id.to_string(),
                context_limit,
                effort: effective_effort,
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    fn completion_context(&self) -> String {
        let mut parts = Vec::new();
        for entry in &self.entries {
            match &entry.kind {
                EntryKind::User(text) | EntryKind::Assistant(text) => parts.push(text.clone()),
                EntryKind::Tool(tool)
                    if self.completion_settings.include_bash && tool.name == "Bash" =>
                {
                    let preview = short_completion_preview(
                        &tool.output,
                        self.completion_settings.bash_preview_bytes,
                    );
                    parts.push(format!("$ {}\n{preview}", tool.command));
                }
                _ => {}
            }
        }
        recent_context_window(
            &parts.join("\n"),
            self.completion_settings.recent_context_bytes,
        )
    }

    fn request_prompt_completion(&mut self, automatic: bool) -> Action {
        if !self.completion_settings.enabled || self.input.starts_with('/') {
            return Action::None;
        }
        let Some(token) = completion::prompt_completion_token(&self.input, self.cursor) else {
            return Action::None;
        };
        self.completion_request_id = self.completion_request_id.saturating_add(1);
        let id = self.completion_request_id;
        self.completion_pending = Some(CompletionPending {
            id,
            input: self.input.clone(),
            cursor: self.cursor,
            token_start: token.start,
            automatic,
        });
        let context = self.completion_context();
        Action::RequestCompletion(completion::CompletionRequest {
            id,
            text: self.input.clone(),
            cursor: self.cursor,
            token,
            context,
        })
    }

    fn apply_completion_result(&mut self, response: completion::CompletionResponse) {
        let Some(pending) = self.completion_pending.as_ref() else {
            return;
        };
        if pending.id != response.id {
            return;
        }
        let Some(pending) = self.completion_pending.take() else {
            return;
        };
        if pending.input != self.input || pending.cursor != self.cursor {
            return;
        }
        if self.widget.is_some() {
            return;
        }
        self.completion_auto_paused = response.result.is_err();
        match response.result {
            Ok(items) if items.is_empty() => {}
            Ok(items) => {
                let prompt_indent = prompt_completion_indent(
                    &self.input,
                    pending.token_start,
                    self.symbols.prompt.width(),
                );
                let items = items
                    .into_iter()
                    .map(|item| PickerItem {
                        value: item.insert_text,
                        label: item.label,
                        detail: item.detail,
                        active: false,
                        supported_efforts: None,
                        effort: None,
                        insert_range: Some(item.replace),
                    })
                    .collect();
                self.completion_preview = None;
                self.widget = Some(InteractiveWidget::Picker(
                    Picker::ready(
                        WidgetTarget::PromptCompletion,
                        "Complete prompt",
                        "No matches",
                        items,
                    )
                    .with_prompt_indent(prompt_indent)
                    .without_initial_selection(),
                ));
            }
            Err(error) => self.push_entry(EntryKind::Error(format!(
                "Prompt completion failed: {error}"
            ))),
        }
    }

    fn fail_pending_completion(&mut self, message: &str) {
        let Some(pending) = self.completion_pending.take() else {
            return;
        };
        if pending.automatic {
            self.completion_auto_paused = true;
        }
        self.push_entry(EntryKind::Error(format!(
            "Prompt completion failed: {message}"
        )));
    }

    fn move_prompt_completion(&mut self, forward: bool) {
        let selected = {
            let Some(InteractiveWidget::Picker(picker)) = self.widget.as_mut() else {
                return;
            };
            let count = picker.filtered.len();
            if count == 0 {
                return;
            }
            let next = if !picker.selection_active {
                if forward { 0 } else { count - 1 }
            } else if forward {
                (picker.selected + 1) % count
            } else {
                (picker.selected + count - 1) % count
            };
            picker.selected = next;
            picker.selection_active = true;
            picker.selected_item().cloned()
        };
        let Some(item) = selected else {
            return;
        };
        if self.completion_preview.is_none() {
            self.completion_preview = Some(CompletionPreview {
                base_input: self.input.clone(),
                base_cursor: self.cursor,
            });
        }
        let Some(preview) = self.completion_preview.as_ref() else {
            return;
        };
        let mut input = preview.base_input.clone();
        let range = item
            .insert_range
            .or_else(|| completion::prompt_completion_token(&input, preview.base_cursor));
        if let Some(range) = range
            && input.get(range.clone()).is_some()
        {
            input.replace_range(range.clone(), &item.value);
            self.input = input;
            self.cursor = range.start + item.value.len();
        }
    }

    fn cancel_prompt_completion(&mut self) {
        if let Some(preview) = self.completion_preview.take() {
            self.input = preview.base_input;
            self.cursor = preview.base_cursor;
        }
        self.widget = None;
        self.skip_next_auto_completion = true;
    }

    fn selected_insert_range(&self) -> Option<std::ops::Range<usize>> {
        match self.widget.as_ref()? {
            InteractiveWidget::Picker(picker) => picker.selected_item()?.insert_range.clone(),
            _ => None,
        }
    }

    fn apply_widget_selection(
        &mut self,
        target: WidgetTarget,
        value: &str,
        effort: Option<Effort>,
    ) -> Action {
        match target {
            WidgetTarget::PromptCompletion => Action::None,
            WidgetTarget::Model => {
                let context_limit = self
                    .available_models
                    .iter()
                    .find(|model| model.id == value)
                    .and_then(|model| model.context_limit);
                self.select_model(value, context_limit, effort)
            }
            WidgetTarget::Session => {
                if value == NEW_SESSION_VALUE {
                    return self.start_new_session();
                }
                if let Ok(id) = value.parse::<Id>()
                    && self.active_session == Some(id)
                {
                    return Action::None;
                }
                self.command_resume(value)
            }
        }
    }

    fn handle_archive_confirm_key(&mut self, key: KeyEvent) -> Action {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('y' | 'Y') | KeyCode::Enter if !control && !alt => {
                if let Some(confirm) = self.archive_confirm.take() {
                    return self.archive_confirmed(&confirm);
                }
            }
            KeyCode::Char('n' | 'N') | KeyCode::Esc => self.archive_confirm = None,
            KeyCode::Char('c' | 'C') if control => self.archive_confirm = None,
            _ => {}
        }
        Action::None
    }

    fn begin_archive(&mut self, target: WidgetTarget, value: &str) {
        if target != WidgetTarget::Session || value == NEW_SESSION_VALUE {
            return;
        }
        let id = match value.parse::<Id>() {
            Ok(id) => id,
            Err(error) => {
                self.push_entry(EntryKind::Error(format!("Invalid session id: {error}")));
                return;
            }
        };
        if self.active_session == Some(id) {
            self.push_entry(EntryKind::Error(
                "Cannot archive the active session. Use /clear first.".into(),
            ));
            return;
        }
        let title = self
            .widget
            .as_ref()
            .and_then(|widget| match widget {
                InteractiveWidget::Browser(browser) => browser
                    .selected_item()
                    .filter(|item| item.value == value)
                    .and_then(|item| item.cells.first())
                    .cloned(),
                InteractiveWidget::Picker(_)
                | InteractiveWidget::Popup(_)
                | InteractiveWidget::Logs(_)
                | InteractiveWidget::Queue(_)
                | InteractiveWidget::Mcp(_) => None,
            })
            .unwrap_or_else(|| id.to_string());
        let name = if title == "(untitled)" {
            id.to_string()
        } else {
            format!("\"{}\" ({id})", title.trim())
        };
        let question = format!("Archive session {name}?");
        self.archive_confirm = Some(ArchiveConfirm {
            id,
            title,
            question,
        });
    }

    fn archive_confirmed(&mut self, confirm: &ArchiveConfirm) -> Action {
        let Some(store) = self.store.clone() else {
            self.push_entry(EntryKind::Error("Session store is disabled.".into()));
            return Action::None;
        };
        if self.active_session == Some(confirm.id) {
            self.push_entry(EntryKind::Error(
                "Cannot archive the active session. Use /clear first.".into(),
            ));
            return Action::None;
        }
        let label = if confirm.title == "(untitled)" {
            confirm.id.to_string()
        } else {
            format!("\"{}\" ({})", confirm.title.trim(), confirm.id)
        };
        match store.archive(&confirm.id) {
            Ok(()) => {
                self.push_entry(EntryKind::Info(format!("Archived session {label}")));
                self.refresh_session_browser()
            }
            Err(error) => {
                self.push_entry(EntryKind::Error(format!(
                    "Failed to archive session: {error}"
                )));
                Action::None
            }
        }
    }

    fn refresh_session_browser(&mut self) -> Action {
        if self.store.is_none() {
            return Action::None;
        }
        if let Some(InteractiveWidget::Browser(browser)) = self.widget.as_mut()
            && browser.target == WidgetTarget::Session
        {
            browser.set_loading("Refreshing sessions...");
            return Action::LoadWidget(WidgetLoad::Sessions);
        }
        Action::None
    }

    fn session_search_query(&self, query: &str) -> SearchQuery {
        SearchQuery {
            pattern: query.to_string(),
            cwd: Some(self.project_path.clone()),
            limit: 100,
            ..SearchQuery::default()
        }
    }

    fn start_widget_search(&mut self, target: WidgetTarget, query: &str) -> Action {
        match target {
            WidgetTarget::Model | WidgetTarget::PromptCompletion => Action::None,
            WidgetTarget::Session => {
                if self.store.is_none() {
                    if let Some(InteractiveWidget::Browser(browser)) = self.widget.as_mut() {
                        browser.set_search_error("Session store is disabled.");
                    }
                    return Action::None;
                }
                Action::LoadWidget(WidgetLoad::SessionSearch(self.session_search_query(query)))
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn apply_widget_update(
        &mut self,
        update: WidgetUpdate,
        catalog: Option<&models_dev::Catalog>,
    ) -> Action {
        match update {
            WidgetUpdate::Models(Ok(mut models)) => {
                let prices = catalog.map_or_else(HashMap::new, |catalog| {
                    catalog.enrich_models(
                        &self.provider_id,
                        self.catalog_base_url.as_deref(),
                        &mut models,
                    )
                });
                self.available_models = models;
                let items: Vec<PickerItem> = self
                    .available_models
                    .iter()
                    .map(|model| PickerItem {
                        value: model.id.clone(),
                        label: model.id.clone(),
                        detail: model_detail(model, prices.get(&model.id).map(String::as_str)),
                        active: model.id == self.model_id,
                        supported_efforts: model.supported_efforts.clone(),
                        effort: model.effort,
                        insert_range: None,
                    })
                    .collect();
                if let Some(InteractiveWidget::Picker(picker)) = self.widget.as_mut()
                    && picker.target == WidgetTarget::Model
                {
                    if items.is_empty() {
                        picker.empty_message =
                            "No models returned by provider. Use /model <id> to set one.".into();
                    }
                    picker.set_items(items);
                }
                Action::None
            }
            WidgetUpdate::Models(Err(error)) => {
                if let Some(InteractiveWidget::Picker(picker)) = self.widget.as_mut()
                    && picker.target == WidgetTarget::Model
                {
                    picker.set_error(format!("{error} (use /model <id> to set manually)"));
                }
                Action::None
            }
            WidgetUpdate::Sessions(Ok(mut sessions)) => {
                sort_session_summaries(&mut sessions);
                let active_session = self.active_session;
                let mut items = vec![new_session_browser_item()];
                items.extend(
                    sessions
                        .iter()
                        .map(|summary| session_browser_item(summary, active_session, None)),
                );
                let search_query = match self.widget.as_mut() {
                    Some(InteractiveWidget::Browser(browser))
                        if browser.target == WidgetTarget::Session =>
                    {
                        browser.set_items(items);
                        browser
                            .is_showing_search_results()
                            .then(|| browser.query.clone())
                    }
                    _ => None,
                };
                if let Some(query) = search_query {
                    Action::LoadWidget(WidgetLoad::SessionSearch(self.session_search_query(&query)))
                } else {
                    Action::None
                }
            }
            WidgetUpdate::Sessions(Err(error)) => {
                if let Some(InteractiveWidget::Browser(browser)) = self.widget.as_mut()
                    && browser.target == WidgetTarget::Session
                {
                    browser.set_error(format!("Failed to load sessions: {error}"));
                }
                Action::None
            }
            WidgetUpdate::SessionSearch { query, result } => {
                let active_session = self.active_session;
                if let Some(InteractiveWidget::Browser(browser)) = self.widget.as_mut()
                    && browser.target == WidgetTarget::Session
                    && browser.mode == BrowserMode::Search
                    && browser.query == query
                {
                    match result {
                        Ok(hits) => {
                            let items = session_search_browser_items(&hits, active_session);
                            browser.set_search_results(items);
                        }
                        Err(error) => browser.set_search_error(error),
                    }
                }
                Action::None
            }
            WidgetUpdate::CommandSearch(result) => {
                match result {
                    Ok(hits) if hits.is_empty() => {
                        self.push_entry(EntryKind::Info("No sessions matched.".into()));
                    }
                    Ok(hits) => {
                        let lines: Vec<String> = hits
                            .iter()
                            .map(|hit| {
                                let title = hit.summary.title.as_deref().unwrap_or("(untitled)");
                                format!("{} · {title} · {}", hit.summary.id, hit.snippet)
                            })
                            .collect();
                        self.push_entry(EntryKind::Info(lines.join("\n")));
                    }
                    Err(error) => self.push_entry(EntryKind::Error(error)),
                }
                Action::None
            }
        }
    }

    fn command_sessions(&mut self, rest: &str) -> Action {
        if self.store.is_none() {
            self.push_entry(EntryKind::Error("Session store is disabled.".into()));
            return Action::None;
        }
        let browser = Browser::loading(
            WidgetTarget::Session,
            "Sessions",
            "No sessions for this directory.",
            "No sessions matched that content.",
            session_browser_columns(),
            true,
            "Loading sessions...",
        )
        .with_initial_query(rest.trim());
        self.widget = Some(InteractiveWidget::Browser(browser));
        Action::LoadWidget(WidgetLoad::Sessions)
    }

    fn last_assistant_output(&self) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.kind {
                EntryKind::Assistant(text) if !text.trim().is_empty() => Some(text.as_str()),
                _ => None,
            })
    }

    fn command_copy(&mut self) -> Action {
        let Some(text) = self.last_assistant_output() else {
            self.push_entry(EntryKind::Info("No model output to copy.".into()));
            return Action::None;
        };
        Action::Copy(text.to_string())
    }

    fn command_keybindings(&mut self) {
        let mut rows = Vec::new();
        for section in self.keybindings.documentation_sections() {
            rows.push(PopupRow {
                cells: vec![
                    format!("── {} ──", section.context.title()),
                    String::new(),
                    String::new(),
                    String::new(),
                ],
                custom: false,
            });
            for entry in section.entries {
                rows.push(PopupRow {
                    cells: vec![
                        entry.key,
                        if entry.custom {
                            format!("{} *", entry.command)
                        } else {
                            entry.command
                        },
                        entry.context,
                        entry.description,
                    ],
                    custom: entry.custom,
                });
            }
        }
        let columns = vec![
            BrowserColumn::fixed("Key", 14),
            BrowserColumn::fixed("Action", 26),
            BrowserColumn::fixed("Context", 10),
            BrowserColumn::fill("Description"),
        ];
        self.widget = Some(InteractiveWidget::Popup(
            Popup::new(
                "Keybindings · Esc/q close",
                "No active keybindings.",
                columns,
                rows,
            )
            .with_footer_hint(
                "widget→shared→global · Global Composer Picker Browser Queue MCP Popup · * custom",
            ),
        ));
    }

    #[allow(clippy::too_many_lines)]
    fn command_info(&mut self) {
        let mut rows = Vec::new();
        let mut add = |field: &str, value: String| {
            rows.push(PopupRow {
                cells: vec![field.to_string(), value],
                custom: false,
            });
        };
        add(
            "Session ID",
            self.active_session
                .map_or_else(|| "(not started)".to_string(), |id| id.to_string()),
        );
        add(
            "Name",
            self.session_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "(untitled)".to_string()),
        );
        add("Provider", self.provider_id.clone());
        add("Model", self.model_id.clone());
        add(
            "Effort",
            self.effort()
                .map_or_else(|| "(default)".to_string(), |effort| effort.to_string()),
        );
        add(
            "Context",
            self.context.map_or_else(
                || "unknown".to_string(),
                |context| {
                    format!(
                        "{} / {} tokens ({}%)",
                        context.used_tokens,
                        context.limit_tokens,
                        self.context_percent()
                    )
                },
            ),
        );
        add(
            "Last usage",
            self.usage.map_or_else(
                || "unknown".to_string(),
                |usage| {
                    format!(
                        "input {} · output {} · cached {}",
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.cache_read_tokens.unwrap_or(0)
                    )
                },
            ),
        );
        add("Project", self.project_name.clone());
        add("Directory", self.project_path.display().to_string());
        add("Branch", self.branch.clone());
        add("Skills", self.skills.len().to_string());
        let connected_servers: Vec<&str> = self
            .mcp_servers
            .iter()
            .filter(|server| server.connected)
            .map(|server| server.name.as_str())
            .collect();
        add(
            "MCP servers",
            if connected_servers.is_empty() {
                "(none)".to_string()
            } else {
                connected_servers.join(", ")
            },
        );
        add(
            "Session store",
            self.store.as_ref().map_or_else(
                || "disabled".to_string(),
                |store| store.root().display().to_string(),
            ),
        );
        let columns = vec![
            BrowserColumn::fixed("Field", 14),
            BrowserColumn::fill("Value"),
        ];
        self.widget = Some(InteractiveWidget::Popup(
            Popup::new(
                "Session info",
                "No session information available.",
                columns,
                rows,
            )
            .with_footer_hint(
                "↑↓/jk scroll · PgUp/PgDn page · g/G top/bottom · y copy · Esc/q close",
            ),
        ));
    }

    fn resolved_log_path(&self) -> Option<PathBuf> {
        if let Some(path) = self.logger.path() {
            return Some(path);
        }
        let store = self.store.as_ref()?;
        let session_id = self.active_session?;
        store
            .log_path(&session_id)
            .ok()
            .map(|path| logging::absolute_path(&path))
    }

    fn command_logs(&mut self) {
        let Some(path) = self.resolved_log_path() else {
            self.push_entry(EntryKind::Info("No session log file available yet.".into()));
            return;
        };
        let lines = match logging::read_tail_lines(&path, LOGS_PREVIEW_HISTORY) {
            Ok(lines) => lines,
            Err(error) => {
                self.push_entry(EntryKind::Error(format!(
                    "Failed to read log file {}: {error}",
                    path.display()
                )));
                return;
            }
        };
        self.widget = Some(InteractiveWidget::Logs(LogsWidget::new(
            path.display().to_string(),
            lines,
        )));
    }

    fn command_help(&mut self) {
        let rows = commands::COMMANDS
            .iter()
            .map(|spec| PopupRow {
                cells: vec![
                    commands::command_label(spec),
                    spec.args_hint.to_string(),
                    spec.description.to_string(),
                ],
                custom: false,
            })
            .collect();
        let columns = vec![
            BrowserColumn::fixed("Command", 20),
            BrowserColumn::fixed("Arguments", 24),
            BrowserColumn::fill("Description"),
        ];
        self.widget = Some(InteractiveWidget::Popup(Popup::new(
            "Help",
            "No slash commands available.",
            columns,
            rows,
        )));
    }

    fn command_skills(&mut self) {
        let rows = self
            .skills
            .skills()
            .iter()
            .map(|skill| PopupRow {
                cells: vec![
                    skill.name.clone(),
                    skill.description.clone(),
                    skill.path.display().to_string(),
                ],
                custom: false,
            })
            .collect();
        let name_width = self
            .skills
            .skills()
            .iter()
            .map(|skill| skill.name.chars().count())
            .max()
            .unwrap_or(0)
            .max("Name".len())
            .min(64);
        let columns = vec![
            BrowserColumn::fixed("Name", name_width),
            BrowserColumn::fill("Description"),
            BrowserColumn::fill("Path"),
        ];
        self.widget = Some(InteractiveWidget::Popup(Popup::new(
            "Skills",
            "No skills loaded.",
            columns,
            rows,
        )));
    }

    fn command_skill(&mut self, rest: &str) -> Action {
        let trimmed = rest.trim();
        if trimmed.is_empty() {
            self.push_entry(EntryKind::Info("Usage: /skill <name> [arguments]".into()));
            return Action::None;
        }
        let (name, args) = match trimmed.find(char::is_whitespace) {
            Some(index) => (&trimmed[..index], trimmed[index..].trim()),
            None => (trimmed, ""),
        };
        let catalog = Arc::clone(&self.skills);
        let Some(skill) = catalog.get(name) else {
            self.push_entry(EntryKind::Error(format!(
                "Unknown skill: {name}. Use /skills to list loaded skills."
            )));
            return Action::None;
        };
        self.invoke_skill(skill, args)
    }

    fn invoke_skill(&mut self, skill: &Skill, args: &str) -> Action {
        let prompt = skill_prompt(skill, args);
        self.push_entry(EntryKind::User(prompt.clone()));
        self.input.clear();
        self.cursor = 0;
        self.suggest.reset();
        self.scroll = 0;
        self.follow_tail = true;
        self.begin_turn();
        Action::send(Op::UserInput(prompt))
    }

    fn command_queue(&mut self) -> Action {
        if self.queued_messages.is_empty() {
            self.push_entry(EntryKind::Info("No queued messages.".into()));
            return Action::None;
        }
        let items = self.queue_items();
        self.widget = Some(InteractiveWidget::Queue(QueueWidget::new(items)));
        Action::None
    }

    fn command_mcp(&mut self) -> Action {
        if self.mcp_servers.is_empty() {
            self.push_entry(EntryKind::Info("No MCP servers configured.".into()));
            return Action::None;
        }
        let items = self.mcp_servers.clone();
        self.widget = Some(InteractiveWidget::Mcp(McpWidget::new(items)));
        Action::None
    }

    fn apply_mcp_refreshed(&mut self, servers: &[McpServerInfo]) {
        self.mcp_servers = servers
            .iter()
            .map(|server| McpServerItem {
                name: server.name.clone(),
                connected: !server.tools.is_empty(),
                tools: server
                    .tools
                    .iter()
                    .map(|tool| {
                        let qualified_name = if tool.qualified_name.is_empty() {
                            tool.name.clone()
                        } else {
                            tool.qualified_name.clone()
                        };
                        let name = if tool.name.trim().is_empty() {
                            kmet_mcp::display_tool_name(&qualified_name)
                        } else {
                            tool.name.trim().to_owned()
                        };
                        McpToolItem {
                            name,
                            qualified_name,
                            description: tool.description.clone(),
                        }
                    })
                    .collect(),
            })
            .collect();
        self.refresh_mcp_widget();
    }

    fn display_tool_name(&self, name: &str) -> String {
        if !name.starts_with("mcp__") {
            return name.to_owned();
        }
        self.mcp_servers
            .iter()
            .flat_map(|server| &server.tools)
            .find(|tool| tool.qualified_name == name)
            .map_or_else(
                || kmet_mcp::display_tool_name(name),
                |tool| tool.name.clone(),
            )
    }

    fn refresh_mcp_widget(&mut self) {
        if !matches!(self.widget, Some(InteractiveWidget::Mcp(_))) {
            return;
        }
        if self.mcp_servers.is_empty() {
            self.widget = None;
            return;
        }
        let items = self.mcp_servers.clone();
        if let Some(InteractiveWidget::Mcp(mcp)) = self.widget.as_mut() {
            mcp.set_items(items);
        }
    }

    fn request_mcp_disconnect(&mut self, name: &str) -> Action {
        let Some(server) = self
            .mcp_servers
            .iter_mut()
            .find(|server| server.name == name)
        else {
            return Action::None;
        };
        if !server.connected {
            self.push_entry(EntryKind::Info(format!(
                "MCP server '{name}' is already disconnected."
            )));
            return Action::None;
        }
        server.connected = false;
        self.refresh_mcp_widget();
        Action::send(Op::Steer(encode_mcp_disconnect(name)))
    }

    fn attach_sent_op(&mut self, op_id: Id) {
        let Some(queue_id) = self.awaiting_queue_id.take() else {
            return;
        };
        if let Some(item) = self
            .queued_messages
            .iter_mut()
            .find(|queued| queued.id == queue_id)
        {
            item.op_id = Some(op_id);
        }
    }

    fn clear_awaiting_queue(&mut self) {
        self.awaiting_queue_id = None;
    }

    fn queue_items(&self) -> Vec<QueueItem> {
        self.queued_messages
            .iter()
            .enumerate()
            .map(|(index, queued)| QueueItem {
                id: queued.id,
                position: index + 1,
                preview: queue_preview(&queued.text),
                meta: queue_meta(&queued.text),
                detail: queued.text.clone(),
            })
            .collect()
    }

    fn refresh_queue_widget(&mut self) {
        if self.queued_messages.is_empty() {
            if matches!(self.widget, Some(InteractiveWidget::Queue(_))) {
                self.widget = None;
                self.queue_confirm = None;
            }
            return;
        }
        let items = self.queue_items();
        if let Some(InteractiveWidget::Queue(queue)) = self.widget.as_mut() {
            queue.set_items(items);
        }
    }

    fn request_queue_remove(&mut self, id: u64) -> Action {
        let Some(item) = self.queued_messages.iter().find(|queued| queued.id == id) else {
            self.refresh_queue_widget();
            return Action::None;
        };
        if self.queue_needs_confirmation(item) {
            let position = self
                .queued_messages
                .iter()
                .position(|queued| queued.id == id)
                .unwrap_or(0)
                + 1;
            let preview = queue_preview(&item.text);
            let question = if item.text.contains(['\n', '\r']) {
                let lines = item.text.lines().count().max(1);
                format!("Remove multiline queued message #{position} ({lines} lines)?\n{preview}")
            } else {
                format!("Remove queued message #{position}?\n{preview}")
            };
            self.queue_confirm = Some(QueueConfirm {
                id: Some(id),
                question,
            });
            Action::None
        } else {
            self.remove_queued_item(id)
        }
    }

    fn request_queue_remove_all(&mut self) -> Action {
        if self.queued_messages.is_empty() {
            return Action::None;
        }
        let count = self.queued_messages.len();
        self.queue_confirm = Some(QueueConfirm {
            id: None,
            question: format!("Remove all {count} queued messages?"),
        });
        Action::None
    }

    fn queue_needs_confirmation(&self, item: &QueuedMessage) -> bool {
        if item.text.contains(['\n', '\r']) || item.text.chars().count() > 80 {
            return true;
        }
        let duplicate = self
            .queued_messages
            .iter()
            .filter(|queued| queued.text == item.text)
            .count()
            > 1;
        let prefix = queue_prefix(&item.text);
        let similar_prefix = self.queued_messages.iter().any(|queued| {
            queued.id != item.id && !prefix.is_empty() && queue_prefix(&queued.text) == prefix
        });
        duplicate || similar_prefix
    }

    fn handle_queue_confirm_key(&mut self, key: KeyEvent) -> Action {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('y' | 'Y') | KeyCode::Enter if !control && !alt => {
                if let Some(confirm) = self.queue_confirm.take() {
                    return match confirm.id {
                        Some(id) => self.remove_queued_item(id),
                        None => self.remove_all_queued(),
                    };
                }
            }
            KeyCode::Char('n' | 'N') | KeyCode::Esc => self.queue_confirm = None,
            KeyCode::Char('c' | 'C') if control => self.queue_confirm = None,
            _ => {}
        }
        Action::None
    }

    fn remove_queued_item(&mut self, id: u64) -> Action {
        let Some(position) = self
            .queued_messages
            .iter()
            .position(|queued| queued.id == id)
        else {
            self.refresh_queue_widget();
            return Action::None;
        };
        let Some(item) = self.queued_messages.remove(position) else {
            return Action::None;
        };
        self.entries.retain(|entry| {
            !matches!(&entry.kind, EntryKind::QueuedUser { id: entry_id, .. } if *entry_id == id)
        });
        self.refresh_queue_widget();
        match item.op_id {
            Some(op_id) => Action::send(Op::Steer(encode_cancel_steer(&[op_id]))),
            None => Action::None,
        }
    }

    fn remove_all_queued(&mut self) -> Action {
        let op_ids: Vec<Id> = self
            .queued_messages
            .iter()
            .filter_map(|queued| queued.op_id)
            .collect();
        self.queued_messages.clear();
        self.queue_confirm = None;
        self.entries
            .retain(|entry| !matches!(&entry.kind, EntryKind::QueuedUser { .. }));
        if matches!(self.widget, Some(InteractiveWidget::Queue(_))) {
            self.widget = None;
        }
        if op_ids.is_empty() {
            Action::None
        } else {
            Action::send(Op::Steer(encode_cancel_steer(&op_ids)))
        }
    }

    fn command_rename(&mut self, rest: &str) -> Action {
        let title = rest.trim().replace(['\r', '\n'], " ");
        let title = title.trim().to_string();
        if title.is_empty() {
            self.push_entry(EntryKind::Info("Usage: /rename <name>".into()));
            return Action::None;
        }
        self.session_name = Some(title.clone());
        self.session_title_source = SessionTitleSource::Explicit;
        self.push_entry(EntryKind::Info(format!("Session renamed to {title}")));
        Action::send(Op::UpdateSession(SessionUpdate {
            title: Some(title),
            ..Default::default()
        }))
    }

    fn command_resume(&mut self, rest: &str) -> Action {
        if rest.trim().is_empty() {
            return self.command_sessions("");
        }
        let Some(store) = &self.store else {
            self.push_entry(EntryKind::Error("Session store is disabled.".into()));
            return Action::None;
        };
        let id = match rest.trim().parse::<Id>() {
            Ok(id) => id,
            Err(error) => {
                self.push_entry(EntryKind::Error(format!("Invalid session id: {error}")));
                return Action::None;
            }
        };
        match store.load_transcript(&id) {
            Ok(session) => {
                self.restore_session(&session);
                Action::send(resume_op(&self.base_request, id, true))
            }
            Err(error) => {
                self.push_entry(EntryKind::Error(error.to_string()));
                Action::None
            }
        }
    }

    fn command_search(&mut self, rest: &str) -> Action {
        if self.store.is_none() {
            self.push_entry(EntryKind::Error("Session store is disabled.".into()));
            return Action::None;
        }
        let query = SearchQuery {
            pattern: rest.to_string(),
            cwd: Some(self.project_path.clone()),
            ..SearchQuery::default()
        };
        Action::LoadWidget(WidgetLoad::CommandSearch(query))
    }

    fn command_delete(&mut self, rest: &str) {
        let Some(store) = &self.store else {
            self.push_entry(EntryKind::Error("Session store is disabled.".into()));
            return;
        };
        let id = match rest.parse::<Id>() {
            Ok(id) => id,
            Err(error) => {
                self.push_entry(EntryKind::Error(format!("Invalid session id: {error}")));
                return;
            }
        };
        if self.active_session == Some(id) {
            self.push_entry(EntryKind::Error(
                "Cannot delete the active session. Use /clear first.".into(),
            ));
            return;
        }
        match store.delete(&id) {
            Ok(()) => self.push_entry(EntryKind::Info(format!("Deleted session {id}"))),
            Err(error) => self.push_entry(EntryKind::Error(error.to_string())),
        }
    }

    fn command_export(&mut self, rest: &str) {
        let Some(store) = &self.store else {
            self.push_entry(EntryKind::Error("Session store is disabled.".into()));
            return;
        };
        let args = match parse_export_args(rest) {
            Ok(args) => args,
            Err(error) => {
                self.push_entry(EntryKind::Error(error));
                return;
            }
        };
        let Some(id) = args.id.or(self.active_session) else {
            self.push_entry(EntryKind::Error("No active session to export.".into()));
            return;
        };
        let format = args.format.unwrap_or(ExportFormat::Markdown);
        let mut output = Vec::new();
        if let Err(error) = store.export(&id, format, &mut output) {
            self.push_entry(EntryKind::Error(error.to_string()));
            return;
        }
        if let Some(path) = args.path {
            match fs::write(&path, &output) {
                Ok(()) => self.push_entry(EntryKind::Info(format!("Exported {id} to {path}"))),
                Err(error) => self.push_entry(EntryKind::Error(format!("Export failed: {error}"))),
            }
        } else {
            self.push_entry(EntryKind::Info(String::from_utf8_lossy(&output).into()));
        }
    }

    fn accept_queued_user_input(&mut self, text: &str, parent: Option<Id>) {
        let position = if let Some(parent) = parent {
            self.queued_messages
                .iter()
                .position(|queued| queued.op_id == Some(parent))
        } else {
            self.queued_messages
                .iter()
                .position(|queued| queued.text == text)
        };
        let Some(position) = position else {
            return;
        };
        let Some(item) = self.queued_messages.remove(position) else {
            return;
        };
        if let Some(entry) = self.entries.iter_mut().find(|entry| {
            matches!(
                &entry.kind,
                EntryKind::QueuedUser { id, .. } if *id == item.id
            )
        }) {
            entry.kind = EntryKind::User(text.to_string());
        }
        self.refresh_queue_widget();
        if self.is_busy() {
            self.state = RunState::Thinking;
            self.streaming = false;
            self.thinking_index = None;
            self.thinking_started = None;
        }
    }

    #[cfg(test)]
    fn on_event(&mut self, event: Evt) {
        self.on_event_with_parent(event, None);
    }

    fn on_notice(&mut self, notice: &Notice) -> Action {
        match notice {
            Notice::SessionMode {
                session_id,
                read_only,
            } => {
                if self.active_session == Some(*session_id) {
                    self.session_read_only = read_only.then_some(*session_id);
                }
                Action::None
            }
        }
    }

    pub(crate) fn set_branch(&mut self, branch: String) -> bool {
        if self.branch == branch {
            return false;
        }
        self.branch = branch;
        true
    }

    pub(crate) fn refresh_branch(&mut self) -> bool {
        let branch = git_branch_label(&self.project_path);
        self.set_branch(branch)
    }

    fn on_event_with_parent(&mut self, event: Evt, parent: Option<Id>) {
        match event {
            Evt::SessionStart(info) => self.apply_session_info(&info, true),
            Evt::SessionUpdated(info) => self.apply_session_info(&info, false),
            Evt::UserInput(text) => self.accept_queued_user_input(&text, parent),
            Evt::TurnStart { .. } => {
                self.turn_started.get_or_insert_with(Instant::now);
                self.state = RunState::Thinking;
            }
            Evt::ThinkingDelta(delta) => self.add_thinking_delta(&delta),
            Evt::Thinking(text) => {
                self.add_thinking_delta(&text);
                self.pause_thinking();
                self.state = RunState::Thinking;
            }
            Evt::MessageDelta(delta) => {
                let streaming_last = self.streaming
                    && matches!(
                        self.entries.last(),
                        Some(Entry {
                            kind: EntryKind::Assistant(_),
                        })
                    );
                if delta.is_empty() || (delta.trim().is_empty() && !streaming_last) {
                    return;
                }
                self.pause_thinking();
                self.state = RunState::Thinking;
                if streaming_last {
                    if let Some(Entry {
                        kind: EntryKind::Assistant(text),
                    }) = self.entries.last_mut()
                    {
                        text.push_str(&delta);
                    }
                } else {
                    self.push_entry(EntryKind::Assistant(delta));
                    self.streaming = true;
                }
            }
            Evt::AgentMessage(text) => {
                self.pause_thinking();
                self.state = RunState::Thinking;
                let streaming_last = self.streaming
                    && matches!(
                        self.entries.last(),
                        Some(Entry {
                            kind: EntryKind::Assistant(_),
                        })
                    );
                if text.trim().is_empty() {
                    if streaming_last {
                        self.entries.pop();
                    }
                } else if streaming_last {
                    if let Some(Entry {
                        kind: EntryKind::Assistant(current),
                    }) = self.entries.last_mut()
                    {
                        *current = text;
                    }
                } else {
                    self.push_entry(EntryKind::Assistant(text));
                }
                self.streaming = false;
                self.prune_empty_assistant_entries();
            }
            Evt::ToolStart(tool) => self.start_tool(tool),
            Evt::ToolUpdate(update) => self.update_tool(&update),
            Evt::ToolEnd(end) => {
                self.end_tool(&end);
                self.refresh_branch();
            }
            Evt::Info(notice) => {
                if self.session_name.is_some() {
                    self.push_entry(EntryKind::Info(notice.to_string()));
                }
            }
            Evt::Error(notice) => {
                self.pause_thinking();
                self.push_entry(EntryKind::Error(notice.to_string()));
                if !self.is_busy() {
                    self.state = RunState::Failed;
                }
            }
            Evt::TurnEnd { status, .. } => self.finish_turn(&status),
            Evt::UsageUpdate { usage, context } => {
                self.usage = Some(usage);
                if let Some(context) = context {
                    self.context = Some(context);
                }
            }
            Evt::ExtensionRefreshed(refreshed) => {
                self.apply_mcp_refreshed(&refreshed.mcp_servers);
            }
            _ => {}
        }
    }

    fn finish_turn(&mut self, status: &TurnEndStatus) {
        self.finish_turn_thinking();
        self.finish_running_tools(matches!(status, TurnEndStatus::Interrupted { .. }));
        self.state = match status {
            TurnEndStatus::Completed => RunState::Completed,
            TurnEndStatus::Interrupted { .. } => RunState::Interrupted,
            TurnEndStatus::Error(notice) => {
                self.push_entry(EntryKind::Error(notice.to_string()));
                RunState::Failed
            }
        };
        self.turn_started = None;
        self.streaming = false;
        self.prune_empty_assistant_entries();
    }

    fn apply_session_info(&mut self, info: &SessionInfo, session_start: bool) {
        if info.session_id != Id::default() {
            self.active_session = Some(info.session_id);
        }
        if let Some(title) = info
            .title
            .as_deref()
            .filter(|title| !title.trim().is_empty())
        {
            self.session_name = Some(title.to_string());
            self.session_title_source = SessionTitleSource::Explicit;
        }
        if !info.provider.id.is_empty() {
            self.provider_id.clone_from(&info.provider.id);
        }
        if !info.model.id.is_empty() {
            if self.model_id != info.model.id {
                let keep_restored = session_start && self.restored_estimate_tokens.is_some();
                if !keep_restored {
                    self.context = None;
                    self.restored_estimate_tokens = None;
                }
            }
            self.model_id.clone_from(&info.model.id);
            self.base_request.model = Some(info.model.id.clone());
        }
        if let Some(limit) = info.model.context_limit.filter(|limit| *limit > 0) {
            self.context_limit = Some(limit);
            if let Some(context) = self.context.as_mut() {
                context.limit_tokens = limit;
            } else if let Some(used_tokens) = self.restored_estimate_tokens {
                self.context = Some(ContextWindow {
                    used_tokens,
                    limit_tokens: limit,
                });
            }
        }
        if let Some(effort) = info.model.effort {
            self.base_request.effort = Some(effort);
        }
    }

    /// Insert terminal bracketed-paste text. Large multiline pastes collapse to a token.
    pub(crate) fn handle_paste(&mut self, text: &str) -> Action {
        if self.dialog.is_some() {
            return Action::None;
        }
        self.clear_pending_keys();
        if text.is_empty() || self.widget.is_some() {
            return Action::None;
        }
        let normalized = normalize_pasted_text(text);
        if normalized.is_empty() {
            return Action::None;
        }
        if let Some((_, end, _)) = self
            .placeholder_tokens()
            .into_iter()
            .find(|(start, end, _)| *start < self.cursor && self.cursor < *end)
        {
            self.cursor = end;
        }
        let rows = normalized.split('\n').count();
        if rows >= PASTE_PLACEHOLDER_MIN_ROWS
            || normalized.chars().count() >= PASTE_PLACEHOLDER_MIN_CHARS
        {
            let id = self.next_pasted_id;
            self.next_pasted_id = self.next_pasted_id.saturating_add(1);
            let token = format!("[Pasted text #{id} +{rows} lines]");
            self.input.insert_str(self.cursor, &token);
            self.cursor += token.len();
            self.pasted_texts.push(PastedText {
                id,
                text: normalized,
            });
        } else {
            self.input.insert_str(self.cursor, &normalized);
            self.cursor += normalized.len();
        }
        self.history.stop_browsing();
        self.suggest.reset();
        Action::None
    }

    fn placeholder_tokens(&self) -> Vec<(usize, usize, u64)> {
        placeholder_tokens(&self.input, &self.pasted_texts)
    }

    /// Expand all valid paste placeholders in the current input.
    pub(crate) fn expanded_input(&self) -> String {
        let tokens = self.placeholder_tokens();
        if tokens.is_empty() {
            return self.input.clone();
        }
        let mut expanded = String::with_capacity(self.input.len());
        let mut position = 0;
        for (start, end, id) in tokens {
            if start < position {
                continue;
            }
            expanded.push_str(&self.input[position..start]);
            if let Some(pasted) = self.pasted_texts.iter().find(|pasted| pasted.id == id) {
                expanded.push_str(&pasted.text);
            }
            position = end;
        }
        expanded.push_str(&self.input[position..]);
        expanded
    }

    fn remove_pasted(&mut self, id: u64) {
        self.pasted_texts.retain(|pasted| pasted.id != id);
    }

    fn insert(&mut self, ch: char) {
        if let Some((_, end, _)) = self
            .placeholder_tokens()
            .into_iter()
            .find(|(start, end, _)| *start < self.cursor && self.cursor < *end)
        {
            self.cursor = end;
        }
        self.input.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
        self.history.stop_browsing();
        self.suggest.reset();
    }

    fn delete_before_cursor(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some((start, end, id)) = self
            .placeholder_tokens()
            .into_iter()
            .find(|(start, end, _)| *start < self.cursor && self.cursor <= *end)
        {
            self.input.drain(start..end);
            self.cursor = start;
            self.remove_pasted(id);
        } else {
            let previous = self.input[..self.cursor]
                .char_indices()
                .last()
                .map_or(0, |(index, _)| index);
            self.input.drain(previous..self.cursor);
            self.cursor = previous;
        }
        self.history.stop_browsing();
        self.suggest.reset();
    }

    fn delete_at_cursor(&mut self) {
        if let Some((start, end, id)) = self
            .placeholder_tokens()
            .into_iter()
            .find(|(start, end, _)| *start <= self.cursor && self.cursor < *end)
        {
            self.input.drain(start..end);
            self.cursor = start;
            self.remove_pasted(id);
        } else {
            let Some(ch) = self.input[self.cursor..].chars().next() else {
                return;
            };
            let next = self.cursor + ch.len_utf8();
            self.input.drain(self.cursor..next);
        }
        self.history.stop_browsing();
        self.suggest.reset();
    }

    fn move_left(&mut self) {
        if let Some((start, _, _)) = self
            .placeholder_tokens()
            .into_iter()
            .find(|(start, end, _)| *start < self.cursor && self.cursor <= *end)
        {
            self.cursor = start;
            return;
        }
        self.cursor = self.input[..self.cursor]
            .char_indices()
            .last()
            .map_or(0, |(index, _)| index);
    }

    fn move_right(&mut self) {
        if let Some((_, end, _)) = self
            .placeholder_tokens()
            .into_iter()
            .find(|(start, end, _)| *start <= self.cursor && self.cursor < *end)
        {
            self.cursor = end;
            return;
        }
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn snap_cursor_out_of_placeholder(&mut self) {
        if let Some((start, _, _)) = self
            .placeholder_tokens()
            .into_iter()
            .find(|(start, end, _)| *start < self.cursor && self.cursor < *end)
        {
            self.cursor = start;
        }
    }

    fn move_vertical(&mut self, up: bool) -> bool {
        let cursor = self.cursor;
        let line_start = self.input[..cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        let column = self.input[line_start..cursor].chars().count();
        if up {
            if line_start == 0 {
                return false;
            }
            let previous_end = line_start - 1;
            let previous_start = self.input[..previous_end]
                .rfind('\n')
                .map_or(0, |index| index + 1);
            let previous_line = &self.input[previous_start..previous_end];
            let target = column.min(previous_line.chars().count());
            let byte = previous_line
                .char_indices()
                .nth(target)
                .map_or(previous_line.len(), |(index, _)| index);
            self.cursor = previous_start + byte;
            self.snap_cursor_out_of_placeholder();
            true
        } else {
            let line_end = self.input[cursor..]
                .find('\n')
                .map_or(self.input.len(), |index| cursor + index);
            if line_end == self.input.len() {
                return false;
            }
            let next_start = line_end + 1;
            let next_end = self.input[next_start..]
                .find('\n')
                .map_or(self.input.len(), |index| next_start + index);
            let next_line = &self.input[next_start..next_end];
            let target = column.min(next_line.chars().count());
            let byte = next_line
                .char_indices()
                .nth(target)
                .map_or(next_line.len(), |(index, _)| index);
            self.cursor = next_start + byte;
            self.snap_cursor_out_of_placeholder();
            true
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

const BRANCH_POLL_INTERVAL: Duration = Duration::from_millis(500);

struct BranchWatcher {
    handle: tokio::task::JoinHandle<()>,
    receiver: tokio::sync::mpsc::UnboundedReceiver<String>,
}

impl BranchWatcher {
    fn spawn(project_path: PathBuf, initial: String, interval: Duration) -> Self {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let handle = tokio::spawn(async move {
            let mut last = initial;
            let mut head_path: Option<PathBuf> = None;
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let project_path = project_path.clone();
                let cached_head = head_path.clone();
                let (current, next_head) = tokio::task::spawn_blocking(move || {
                    if let Some(head) = cached_head
                        && let Some(branch) = git_branch_at_head(&head)
                    {
                        return (branch, Some(head));
                    }
                    if let Some(head) = resolve_git_dir(&project_path).map(|dir| dir.join("HEAD"))
                        && let Some(branch) = git_branch_at_head(&head)
                    {
                        return (branch, Some(head));
                    }
                    ("-".to_string(), None)
                })
                .await
                .unwrap_or_else(|_| ("-".to_string(), None));
                head_path = next_head;
                if current != last {
                    last.clone_from(&current);
                    if sender.send(current).is_err() {
                        break;
                    }
                }
            }
        });
        Self { handle, receiver }
    }

    fn shutdown(self) {
        self.handle.abort();
    }
}

const HELP: &str = "\
Kmet - terminal coding agent

Usage:
  kmet [options] [prompt]
  kmet -p [options] [prompt]
  kmet dialog                  Read a dialog request as JSON from stdin

Options:
  -p, --print                  Run one prompt without the TUI
  --output-format <text|json>  Output format for --print (default: text)
  --provider <name>            Select a provider or named provider profile
  --model <id>                 Select a model for this process
  --resume <id>                Resume a saved session
  --continue                   Resume the latest session for this directory
  --no-sessions                Disable session persistence
  -V, --version                Show the version
  -h, --help                   Show this help
";

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Default, PartialEq, Eq)]
struct Cli {
    resume: Option<String>,
    continue_latest: bool,
    no_sessions: bool,
    print: bool,
    prompt: Option<String>,
    output_format: OutputFormat,
    provider: Option<String>,
    model: Option<String>,
    version: bool,
    help: bool,
}

fn set_prompt(cli: &mut Cli, value: String) -> Result<()> {
    if cli.prompt.is_some() {
        bail!("Unexpected argument: {value}");
    }
    cli.prompt = Some(value);
    Ok(())
}

fn parse_cli(args: impl IntoIterator<Item = String>) -> Result<Cli> {
    let mut cli = Cli::default();
    let mut args = args.into_iter().peekable();
    let mut positional_only = false;
    while let Some(arg) = args.next() {
        if positional_only {
            set_prompt(&mut cli, arg)?;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--output-format=") {
            cli.output_format = OutputFormat::parse(value)?;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--provider=") {
            if value.trim().is_empty() {
                bail!("--provider needs a provider name");
            }
            cli.provider = Some(value.to_owned());
            continue;
        }
        if let Some(value) = arg.strip_prefix("--model=") {
            if value.trim().is_empty() {
                bail!("--model needs a model id");
            }
            cli.model = Some(value.to_owned());
            continue;
        }
        match arg.as_str() {
            "--no-sessions" => cli.no_sessions = true,
            "--continue" => cli.continue_latest = true,
            "--resume" => {
                let Some(id) = args.next() else {
                    bail!("--resume needs a session id");
                };
                cli.resume = Some(id);
            }
            "-p" | "--print" => cli.print = true,
            "--output-format" => {
                let Some(value) = args.next() else {
                    bail!("--output-format needs text or json");
                };
                cli.output_format = OutputFormat::parse(&value)?;
            }
            "--provider" => {
                let Some(value) = args.next() else {
                    bail!("--provider needs a provider name");
                };
                if value.trim().is_empty() {
                    bail!("--provider needs a provider name");
                }
                cli.provider = Some(value);
            }
            "--model" => {
                let Some(value) = args.next() else {
                    bail!("--model needs a model id");
                };
                if value.trim().is_empty() {
                    bail!("--model needs a model id");
                }
                cli.model = Some(value);
            }
            "-h" | "--help" => cli.help = true,
            "-V" | "--version" => cli.version = true,
            "--" => positional_only = true,
            other if other.starts_with('-') && other != "-" => {
                bail!("Unknown argument: {other}");
            }
            other => set_prompt(&mut cli, other.to_string())?,
        }
    }
    if cli.resume.is_some() && cli.continue_latest {
        bail!("--resume and --continue cannot be combined");
    }
    Ok(cli)
}

fn combine_prompt(argument: Option<&str>, stdin: &str) -> String {
    let has_argument = argument.is_some_and(|argument| !argument.trim().is_empty());
    let has_stdin = !stdin.trim().is_empty();
    match (argument, has_argument, has_stdin) {
        (Some(argument), true, true) => format!("{argument}\n\n{stdin}"),
        (Some(argument), true, false) => argument.to_string(),
        (_, _, true) => stdin.to_string(),
        _ => String::new(),
    }
}

fn read_noninteractive_prompt(argument: Option<&str>) -> Result<String> {
    let stdin = std::io::stdin();
    let mut piped = String::new();
    if !stdin.is_terminal() {
        stdin
            .lock()
            .read_to_string(&mut piped)
            .context("read prompt from stdin")?;
    }
    let prompt = combine_prompt(argument, &piped);
    if prompt.trim().is_empty() {
        bail!("No prompt provided for non-interactive mode; pass a prompt or pipe text to stdin");
    }
    Ok(prompt)
}

fn resume_op(base: &SessionRequest, session_id: Id, interactive: bool) -> Op {
    Op::ResumeSession {
        session_id,
        unattended: !interactive,
        terminal: interactive,
        tools: base.tools.clone(),
        include_tools: None,
        exclude_tools: None,
        credential: None,
        permission_mode: None,
        max_steps_per_turn: base.max_steps_per_turn,
    }
}

fn slash_command_allowed_read_only(name: &str) -> bool {
    matches!(
        name,
        "info"
            | "logs"
            | "log"
            | "help"
            | "keybindings"
            | "keys"
            | "skills"
            | "export"
            | "session"
            | "sessions"
            | "resume"
            | "search"
            | "copy"
            | "exit"
            | "quit"
            | "queue"
            | "queued"
            | "mcp"
    )
}

struct ExportArgs {
    id: Option<Id>,
    format: Option<ExportFormat>,
    path: Option<String>,
}

fn export_format_from_name(raw: &str) -> Option<ExportFormat> {
    match raw.to_ascii_lowercase().as_str() {
        "md" | "markdown" => Some(ExportFormat::Markdown),
        "json" => Some(ExportFormat::Json),
        "jsonl" => Some(ExportFormat::Jsonl),
        _ => None,
    }
}

fn export_format_from_path(path: &str) -> Option<ExportFormat> {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .and_then(export_format_from_name)
}

fn split_export_word(text: &str) -> (&str, &str) {
    let text = text.trim();
    match text.split_once(char::is_whitespace) {
        Some((word, rest)) => (word, rest.trim_start()),
        None => (text, ""),
    }
}

fn parse_export_args(rest: &str) -> std::result::Result<ExportArgs, String> {
    let mut rest = rest.trim();
    let mut id = None;
    let mut format = None;
    let mut path = None;
    if !rest.is_empty() {
        let (word, after) = split_export_word(rest);
        if let Ok(parsed) = word.parse::<Id>() {
            id = Some(parsed);
            rest = after;
        }
    }
    if !rest.is_empty() {
        let (word, after) = split_export_word(rest);
        if let Some(parsed) = export_format_from_name(word) {
            format = Some(parsed);
            let after = after.trim();
            if !after.is_empty() {
                path = Some(after.to_string());
            }
        } else {
            path = Some(rest.trim().to_string());
        }
    }
    if format.is_none() {
        if let Some(raw_path) = path.as_deref() {
            format = export_format_from_path(raw_path);
            if format.is_none() {
                return Err(format!(
                    "Cannot infer export format from path '{raw_path}': use .md, .json, or .jsonl, or pass md|json|jsonl"
                ));
            }
        } else {
            format = Some(ExportFormat::Markdown);
        }
    }
    Ok(ExportArgs { id, format, path })
}

fn exact_markdown_selection<'a>(
    text: &'a str,
    columns: &[Vec<Option<ui::components::markdown::SourceRange>>],
    start: (usize, u16),
    end: (usize, u16),
) -> Option<&'a str> {
    let cells = || {
        columns.iter().enumerate().flat_map(|(row, columns)| {
            columns
                .iter()
                .enumerate()
                .filter_map(move |(col, range)| range.as_ref().map(|range| ((row, col + 2), range)))
        })
    };
    let selected = |(row, col)| {
        (start.0, usize::from(start.1)) <= (row, col) && (row, col) <= (end.0, usize::from(end.1))
    };
    let mut ranges = cells()
        .filter(|(cell, _)| selected(*cell))
        .map(|(_, range)| range);
    let slice = ranges.next()?.clone();
    let slice = ranges.fold(slice, |slice, range| {
        slice.start.min(range.start)..slice.end.max(range.end)
    });
    // Some rendered cells share a source range, such as lines in a fenced code block.
    if cells()
        .any(|(cell, range)| !selected(cell) && range.start < slice.end && slice.start < range.end)
    {
        return None;
    }
    text.get(slice)
}

fn entries_from_messages(messages: &[Message]) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut tool_indices: HashMap<String, usize> = HashMap::new();
    let mut pending_text = String::new();
    for message in messages {
        match message.role {
            Role::User => {
                for part in message.content.as_parts().iter() {
                    match part {
                        ContentPart::Text(text) if !text.trim().is_empty() => {
                            entries.push(Entry {
                                kind: EntryKind::User(text.clone()),
                            });
                        }
                        ContentPart::ToolResult(result) => {
                            let output = result.content.as_text();
                            let status = if result.is_error {
                                ToolStatus::Failed
                            } else {
                                ToolStatus::Completed
                            };
                            if let Some(&index) = tool_indices.get(&result.tool_use_id)
                                && let EntryKind::Tool(tool) = &mut entries[index].kind
                            {
                                tool.output = output;
                                tool.status = status;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Role::Model => {
                pending_text.clear();
                for part in message.content.as_parts().iter() {
                    match part {
                        ContentPart::Thinking { text, .. } if !text.trim().is_empty() => {
                            flush_assistant_text(&mut entries, &mut pending_text);
                            entries.push(Entry {
                                kind: EntryKind::Thinking {
                                    text: text.clone(),
                                    duration: None,
                                },
                            });
                        }
                        ContentPart::Text(text) => {
                            if !pending_text.is_empty() {
                                pending_text.push('\n');
                            }
                            pending_text.push_str(text);
                        }
                        ContentPart::ToolUse(call) => {
                            flush_assistant_text(&mut entries, &mut pending_text);
                            let command = call
                                .args
                                .get("command")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let index = entries.len();
                            entries.push(Entry {
                                kind: EntryKind::Tool(ToolEntry {
                                    id: call.id.clone(),
                                    name: if call.name.starts_with("mcp__") {
                                        kmet_mcp::display_tool_name(&call.name)
                                    } else {
                                        call.name.clone()
                                    },
                                    command,
                                    output: String::new(),
                                    status: ToolStatus::Completed,
                                    duration: None,
                                    started: None,
                                    expanded: None,
                                }),
                            });
                            tool_indices.insert(call.id.clone(), index);
                        }
                        _ => {}
                    }
                }
                flush_assistant_text(&mut entries, &mut pending_text);
            }
            _ => {}
        }
    }
    entries
}

fn flush_assistant_text(entries: &mut Vec<Entry>, pending: &mut String) {
    if pending.trim().is_empty() {
        pending.clear();
        return;
    }
    entries.push(Entry {
        kind: EntryKind::Assistant(std::mem::take(pending)),
    });
}

fn session_request(
    settings: &Settings,
    cwd: &Path,
    model: String,
    effort: Option<Effort>,
    interactive: bool,
) -> SessionRequest {
    SessionRequest {
        provider: Some(settings.provider.clone()),
        model: Some(model),
        effort,
        system_prompt: Some(settings.system_prompt.clone()),
        tools: Some(vec!["Bash".to_string()]),
        cwd: Some(cwd.to_path_buf()),
        max_steps_per_turn: Some(settings.max_steps),
        terminal: Some(interactive),
        ..Default::default()
    }
}

/// Run Kmet, using the TUI by default or one-shot mode with `-p`/`--print`.
#[allow(clippy::too_many_lines)]
pub async fn run() -> Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().is_some_and(|arg| arg == "dialog") {
        ensure!(args.count() == 1, "kmet dialog takes no arguments");
        return dialog::run_cli();
    }
    let cli = parse_cli(args)?;
    if cli.version {
        let mut stdout = std::io::stdout();
        writeln!(stdout, "kmet {}", env!("CARGO_PKG_VERSION"))?;
        stdout.flush()?;
        return Ok(());
    }
    if cli.help {
        let mut stdout = std::io::stdout();
        stdout.write_all(HELP.as_bytes())?;
        stdout.flush()?;
        return Ok(());
    }
    let noninteractive = cli.print || cli.prompt.is_some();
    let raw_prompt = if noninteractive {
        Some(read_noninteractive_prompt(cli.prompt.as_deref())?)
    } else {
        None
    };
    let mut settings = Settings::load().context("load settings")?;
    if let Some(provider) = cli.provider {
        settings.provider = provider;
    }
    if let Some(model) = cli.model {
        settings.model = model;
    }
    let project_path = std::env::current_dir().context("read current directory")?;
    let skills = Arc::new(SkillCatalog::load(&settings.skills, &project_path));
    let prompt = match raw_prompt {
        Some(prompt) => Some(
            skills::expand_skill_invocation(skills.as_ref(), &prompt)
                .map_err(anyhow::Error::msg)?
                .unwrap_or(prompt),
        ),
        None => None,
    };
    let model = settings.model_id()?;
    let effort = settings.effort_level()?;
    let request = session_request(&settings, &project_path, model, effort, !noninteractive);
    let store = if settings.sessions.enabled && !cli.no_sessions {
        Some(Arc::new(SessionStore::open(
            SessionStoreConfig::from_settings(&settings),
        )?))
    } else {
        None
    };
    let resume_id = if let Some(raw) = &cli.resume {
        if store.is_none() {
            bail!("--resume needs the session store; remove --no-sessions");
        }
        Some(raw.parse::<Id>().context("parse --resume session id")?)
    } else if cli.continue_latest {
        let store = store
            .as_ref()
            .context("--continue needs the session store; remove --no-sessions")?;
        store
            .list_sessions(&ListFilter {
                cwd: Some(project_path.clone()),
            })?
            .first()
            .map(|session| session.id)
    } else {
        None
    };
    let model_catalog = models_dev::shared_catalog();
    let catalog_target = model_catalog.clone();
    tokio::spawn(async move {
        let _ = models_dev::load_shared(&catalog_target).await;
    });
    let logger = SessionLogger::new();
    let (dialog_tx, dialog_rx) = tokio::sync::mpsc::channel(1);
    let mut client = freehand::start(
        &request,
        &settings,
        store.clone(),
        Arc::clone(&skills),
        model_catalog.clone(),
        logger.clone(),
        (!noninteractive).then_some(dialog_tx),
    )?;
    let initial_session = match async {
        if let Some(id) = resume_id {
            let loaded = store
                .as_ref()
                .context("Session store is disabled")?
                .load_transcript(&id)?;
            client
                .send(resume_op(&request, id, !noninteractive))
                .await?;
            Ok(Some(loaded))
        } else {
            client.send(Op::StartSession(request.clone())).await?;
            Ok(None)
        }
    }
    .await
    {
        Ok(initial_session) => initial_session,
        Err(error) => {
            client.close().await;
            return Err(error);
        }
    };

    if let Some(prompt) = prompt {
        let result = headless::run(&mut client, &prompt, cli.output_format).await;
        client.close().await;
        return result;
    }

    let mut terminal = ratatui::init();
    execute!(std::io::stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    let _ = execute!(
        std::io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    let result = run_ui(
        &mut terminal,
        &mut client,
        App::new(&project_path, &settings, request)
            .with_store(store)
            .with_skills(skills)
            .with_logger(logger),
        &settings,
        initial_session,
        model_catalog,
        dialog_rx,
    )
    .await;
    let _ = execute!(
        std::io::stdout(),
        PopKeyboardEnhancementFlags,
        DisableBracketedPaste,
        DisableMouseCapture
    );
    ratatui::restore();
    reset_cursor_theme();
    client.close().await;
    result
}

async fn open_external_editor(
    terminal: &mut DefaultTerminal,
    keys: KeyReader,
    app: &mut App,
    cursor_theme: &mut String,
) -> Result<KeyReader> {
    keys.shutdown().await;
    reset_cursor_theme();
    let _ = execute!(
        std::io::stdout(),
        PopKeyboardEnhancementFlags,
        DisableBracketedPaste,
        DisableMouseCapture
    );
    ratatui::restore();
    let edited = editor::edit_in_external_editor(&app.expanded_input());
    *terminal = ratatui::init();
    execute!(
        std::io::stdout(),
        EnableMouseCapture,
        EnableBracketedPaste,
        TerminalClear(ClearType::All),
        MoveTo(0, 0)
    )?;
    let _ = execute!(
        std::io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    let keys = KeyReader::spawn();
    apply_cursor_theme(app.theme())?;
    cursor_theme.clone_from(&app.theme().name);

    match edited {
        Ok(text) => app.set_input(text),
        Err(error) => app.push_entry(EntryKind::Error(error)),
    }
    Ok(keys)
}

fn handle_client_event(app: &mut App, event: ClientEvent) -> Action {
    match event {
        ClientEvent::Agent(message) => handle_agent_event(app, message),
        ClientEvent::Notice(notice) => app.on_notice(&notice),
    }
}

fn handle_agent_event(app: &mut App, message: Option<EventMsg>) -> Action {
    if let Some(message) = message {
        app.on_event_with_parent(message.event, message.parent);
        Action::None
    } else {
        app.push_entry(EntryKind::Error(
            "Agent event channel closed unexpectedly.".into(),
        ));
        Action::Quit
    }
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn run_ui(
    terminal: &mut DefaultTerminal,
    client: &mut Client,
    mut app: App,
    settings: &Settings,
    initial_session: Option<LoadedSession>,
    model_catalog: models_dev::SharedCatalog,
    mut dialog_rx: tokio::sync::mpsc::Receiver<dialog::Dialog>,
) -> Result<()> {
    let history =
        PromptHistory::default_path().map_or_else(PromptHistory::new, PromptHistory::load);
    app = app.with_history(history);
    if let Some(session) = &initial_session {
        app.restore_session(session);
    }
    let mut keys = KeyReader::spawn();
    let mut branch_watcher = BranchWatcher::spawn(
        app.project_path.clone(),
        app.branch.clone(),
        BRANCH_POLL_INTERVAL,
    );
    let (widget_tx, mut widget_rx) = tokio::sync::mpsc::unbounded_channel::<WidgetUpdate>();
    open_startup_session_list(
        &mut app,
        settings,
        initial_session.as_ref(),
        client,
        &widget_tx,
        model_catalog.clone(),
    );
    let mut completion_service = settings.completion.enabled.then(|| {
        completion::CompletionService::spawn(&settings.completion, app.project_path.clone())
    });
    let (shell_tx, mut shell_rx) = tokio::sync::mpsc::unbounded_channel::<ShellResult>();
    let mut herdr = herdr::Herdr::start(settings.herdr);
    let mut herdr_state = Some(herdr::State::Idle);
    herdr.report(herdr::State::Idle);
    apply_cursor_theme(app.theme())?;
    let mut cursor_theme = app.theme().name.clone();
    let mut auto_completion_due: Option<Instant> = None;

    loop {
        if app.dialog.as_ref().is_some_and(dialog::Dialog::is_closed) {
            app.dialog = None;
        }
        let previous_input = app.input.clone();
        app.clear_expired_flash_notice();
        terminal.draw(|frame| ui::draw(frame, &mut app))?;

        let busy = app.is_busy();
        let has_flash_notice = app.active_flash_notice().is_some();
        let tick = tokio::time::sleep(Duration::from_millis(100));
        tokio::pin!(tick);
        let auto_completion_deadline = auto_completion_due;
        let auto_completion_tick = async {
            if let Some(due) = auto_completion_deadline {
                tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(auto_completion_tick);
        let action = tokio::select! {
            event = client.next_ui_event() => handle_client_event(&mut app, event),
            Some(dialog) = dialog_rx.recv() => {
                if !dialog.is_closed() {
                    if app.dialog.is_some() || app.widget.is_some()
                        || app.archive_confirm.is_some() || app.queue_confirm.is_some()
                    {
                        dialog.reject();
                    } else {
                        app.clear_pending_keys();
                        app.dialog = Some(dialog);
                    }
                }
                Action::None
            }
            Some(branch) = branch_watcher.receiver.recv() => {
                app.set_branch(branch);
                Action::None
            }
            Some(update) = widget_rx.recv() => {
                let catalog = model_catalog.cached();
                app.apply_widget_update(update, catalog.as_deref())
            }
            response = next_completion_response(&mut completion_service) => {
                if let Some(response) = response {
                    app.apply_completion_result(response);
                } else {
                    completion_service = None;
                    app.fail_pending_completion("completion worker stopped");
                }
                Action::None
            }
            Some(event) = keys.receiver.recv() => match event {
                Event::Key(key) if key.kind == KeyEventKind::Press => app.handle_key(key),
                Event::Mouse(mouse) if app.dialog.is_none() => app.handle_mouse(mouse),
                Event::Paste(text) => app.handle_paste(&text),
                _ => Action::None,
            },
            Some(shell_result) = shell_rx.recv() => Action::ShellDone(shell_result),
            () = &mut tick, if busy || has_flash_notice || app.dialog.is_some() => Action::None,
            () = &mut auto_completion_tick, if auto_completion_due.is_some() => {
                auto_completion_due = None;
                if app.widget.is_none() && app.dialog.is_none() && !app.completion_auto_paused {
                    app.request_prompt_completion(true)
                } else {
                    Action::None
                }
            }
            else => break,
        };

        match action {
            Action::None => {}
            Action::Quit => break,
            Action::Send(op) => {
                if let Ok(op_id) = client.send(*op).await {
                    app.attach_sent_op(op_id);
                } else {
                    app.clear_awaiting_queue();
                    app.push_entry(EntryKind::Error("connection to the agent closed".into()));
                    break;
                }
            }
            Action::OpenEditor => {
                keys = open_external_editor(terminal, keys, &mut app, &mut cursor_theme).await?;
                app.refresh_branch();
            }
            Action::Copy(text) => {
                copy_text_feedback(&mut app, &text, "last model output");
            }
            Action::CopyPopup(text) => {
                copy_text_feedback(&mut app, &text, "popup content");
            }
            Action::CopySelection(text) => {
                copy_text_feedback(&mut app, &text, "selection");
            }
            Action::RequestCompletion(request) => {
                let id = request.id;
                if let Some(service) = completion_service.as_ref() {
                    if service.request(request).is_err() {
                        app.apply_completion_result(completion::CompletionResponse {
                            id,
                            result: Err("completion worker stopped".into()),
                        });
                    }
                } else {
                    app.apply_completion_result(completion::CompletionResponse {
                        id,
                        result: Err("prompt completion is disabled".into()),
                    });
                }
            }
            Action::Shell {
                command,
                add_to_context,
            } => {
                let tx = shell_tx.clone();
                let cwd = app.project_path.clone();
                let timeout = settings.bash_timeout;
                let max_output_bytes = settings.bash_output_bytes;
                tokio::spawn(async move {
                    let result = run_shell_command(&cwd, &command, timeout, max_output_bytes)
                        .await
                        .map_err(|error| error.to_string());
                    let _ = tx.send(ShellResult {
                        command,
                        add_to_context,
                        result,
                    });
                });
            }
            Action::ShellDone(shell_result) => {
                handle_shell_result(&mut app, client, shell_result).await;
            }
            Action::LoadWidget(load) => {
                spawn_widget_load(
                    load,
                    client,
                    &widget_tx,
                    model_catalog.clone(),
                    app.store.clone(),
                    app.project_path.clone(),
                );
            }
        }

        if app.input != previous_input {
            let token_len = completion::prompt_completion_token(&app.input, app.cursor)
                .map_or(0, |range| {
                    app.input[range.start..app.cursor].chars().count()
                });
            let skip = app.skip_next_auto_completion;
            app.skip_next_auto_completion = false;
            let should_schedule = settings.completion.enabled
                && settings.completion.completion_trigger_len > 0
                && !app.input.starts_with('/')
                && app.widget.is_none()
                && !app.completion_auto_paused
                && !skip
                && token_len >= settings.completion.completion_trigger_len;
            auto_completion_due =
                should_schedule.then(|| Instant::now() + settings.completion.completion_timeout);
        }

        sync_ui_effects(&app, &mut cursor_theme, &mut herdr, &mut herdr_state)?;
    }

    herdr.release();
    branch_watcher.shutdown();
    keys.shutdown().await;
    Ok(())
}

async fn next_completion_response(
    service: &mut Option<completion::CompletionService>,
) -> Option<completion::CompletionResponse> {
    match service {
        Some(service) => service.recv().await,
        None => std::future::pending().await,
    }
}

async fn handle_shell_result(app: &mut App, client: &mut Client, shell: ShellResult) {
    match shell.result {
        Ok(output) if shell.add_to_context => {
            send_shell_result_to_agent(app, client, &shell.command, output).await;
        }
        Ok(output) => app.push_entry(EntryKind::Info(output)),
        Err(error) if shell.add_to_context => {
            send_shell_result_to_agent(
                app,
                client,
                &shell.command,
                format!("Shell command failed: {error}"),
            )
            .await;
        }
        Err(error) => app.push_entry(EntryKind::Error(format!("Shell command failed: {error}"))),
    }
}

async fn send_shell_result_to_agent(
    app: &mut App,
    client: &mut Client,
    command: &str,
    output: String,
) {
    let message = format!("$ {command}\n{output}");
    if app.is_busy() {
        let id = app.next_queued_id;
        app.next_queued_id = app.next_queued_id.saturating_add(1);
        app.queued_messages.push_back(QueuedMessage {
            id,
            text: message.clone(),
            op_id: None,
        });
        app.awaiting_queue_id = Some(id);
        app.push_entry(EntryKind::QueuedUser {
            id,
            text: message.clone(),
        });
        app.refresh_queue_widget();
        if let Ok(op_id) = client.send(Op::Steer(message)).await {
            app.attach_sent_op(op_id);
        } else {
            app.clear_awaiting_queue();
            app.push_entry(EntryKind::Error("connection to the agent closed".into()));
        }
        return;
    }
    app.push_entry(EntryKind::User(message.clone()));
    app.begin_turn();
    match client.send(Op::UserInput(message)).await {
        Ok(op_id) => app.attach_sent_op(op_id),
        Err(_) => app.push_entry(EntryKind::Error("connection to the agent closed".into())),
    }
}

fn shell_stream_text(bytes: &[u8], head_bytes: usize, omitted_bytes: usize) -> String {
    let head = head_bytes.min(bytes.len());
    if omitted_bytes == 0 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    format!(
        "{}\n...[truncated {omitted_bytes} bytes]...\n{}",
        String::from_utf8_lossy(&bytes[..head]),
        String::from_utf8_lossy(&bytes[head..])
    )
}

async fn run_shell_command(
    cwd: &Path,
    command: &str,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<String> {
    let output = run_with_timeout(
        CommandOptions::new("bash", cwd)
            .args(["-c", command])
            .no_stdin(),
        timeout,
        max_output_bytes,
    )
    .await
    .context("run bash")?;
    let stdout = shell_stream_text(
        &output.stdout,
        output.stdout_head_bytes,
        output.stdout_omitted_bytes,
    );
    let stderr = shell_stream_text(
        &output.stderr,
        output.stderr_head_bytes,
        output.stderr_omitted_bytes,
    );
    let mut result = String::new();
    if !stdout.is_empty() {
        result.push_str(&stdout);
    }
    if !stderr.is_empty() {
        if !result.is_empty() && !result.ends_with('\n') {
            result.push('\n');
        }
        result.push_str(&stderr);
    }
    let result = result.trim_end();
    if output.timed_out {
        return Ok(format!(
            "command timed out after {}s\n{result}",
            timeout.as_secs()
        ));
    }
    if output.exit_code != Some(0) {
        return Ok(format!(
            "command exited with {:?}\n{result}",
            output.exit_code
        ));
    }
    Ok(result.to_owned())
}

fn sync_ui_effects(
    app: &App,
    cursor_theme: &mut String,
    herdr: &mut herdr::Herdr,
    herdr_state: &mut Option<herdr::State>,
) -> Result<()> {
    if app.theme().name != *cursor_theme {
        apply_cursor_theme(app.theme())?;
        cursor_theme.clone_from(&app.theme().name);
    }

    let state = if app.is_busy() {
        herdr::State::Working
    } else {
        herdr::State::Idle
    };
    if *herdr_state != Some(state) {
        herdr.report(state);
        *herdr_state = Some(state);
    }
    Ok(())
}

fn copy_text_feedback(app: &mut App, text: &str, label: &str) {
    match clipboard::copy_text(text) {
        Ok(method) => app.show_flash_notice(format!(
            "Copied {label} ({} chars) via {method}",
            text.chars().count()
        )),
        Err(error) => app.push_entry(EntryKind::Error(format!("Failed to copy {label}: {error}"))),
    }
}

fn open_startup_session_list(
    app: &mut App,
    settings: &Settings,
    initial_session: Option<&LoadedSession>,
    client: &Client,
    tx: &tokio::sync::mpsc::UnboundedSender<WidgetUpdate>,
    catalog: models_dev::SharedCatalog,
) {
    if initial_session.is_some() || app.store.is_none() || !settings.sessions.show_list_on_startup {
        return;
    }
    if let Action::LoadWidget(load) = app.command_sessions("") {
        spawn_widget_load(
            load,
            client,
            tx,
            catalog,
            app.store.clone(),
            app.project_path.clone(),
        );
    }
}

fn spawn_widget_load(
    load: WidgetLoad,
    client: &Client,
    tx: &tokio::sync::mpsc::UnboundedSender<WidgetUpdate>,
    catalog: models_dev::SharedCatalog,
    store: Option<Arc<SessionStore>>,
    project_path: PathBuf,
) {
    match load {
        WidgetLoad::Models => {
            let Some(backend) = client.backend() else {
                let _ = tx.send(WidgetUpdate::Models(Err(
                    "Model listing is unavailable.".into()
                )));
                return;
            };
            let tx = tx.clone();
            tokio::spawn(async move {
                let (models, _) = tokio::join!(
                    tokio::time::timeout(Duration::from_secs(10), backend.list_models()),
                    models_dev::load_shared(&catalog),
                );
                let result = match models {
                    Ok(Ok(models)) => Ok(models),
                    Ok(Err(error)) => Err(error.to_string()),
                    Err(_) => Err("Timed out while loading models.".into()),
                };
                let _ = tx.send(WidgetUpdate::Models(result));
            });
        }
        WidgetLoad::Sessions => {
            let Some(store) = store else {
                let _ = tx.send(WidgetUpdate::Sessions(Err(
                    "Session store is disabled.".into()
                )));
                return;
            };
            let tx = tx.clone();
            tokio::spawn(async move {
                let result = match tokio::task::spawn_blocking(move || {
                    store
                        .list_sessions(&ListFilter {
                            cwd: Some(project_path),
                        })
                        .map_err(|error| error.to_string())
                })
                .await
                {
                    Ok(result) => result,
                    Err(error) => Err(format!("Session listing failed: {error}")),
                };
                let _ = tx.send(WidgetUpdate::Sessions(result));
            });
        }
        WidgetLoad::SessionSearch(query) => {
            let query_text = query.pattern.clone();
            let Some(store) = store else {
                let _ = tx.send(WidgetUpdate::SessionSearch {
                    query: query_text,
                    result: Err("Session store is disabled.".into()),
                });
                return;
            };
            let tx = tx.clone();
            tokio::spawn(async move {
                let result = match tokio::task::spawn_blocking(move || {
                    store.search(&query).map_err(|error| error.to_string())
                })
                .await
                {
                    Ok(result) => result,
                    Err(error) => Err(format!("Session search failed: {error}")),
                };
                let _ = tx.send(WidgetUpdate::SessionSearch {
                    query: query_text,
                    result,
                });
            });
        }
        WidgetLoad::CommandSearch(query) => {
            let Some(store) = store else {
                let _ = tx.send(WidgetUpdate::CommandSearch(Err(
                    "Session store is disabled.".into(),
                )));
                return;
            };
            let tx = tx.clone();
            tokio::spawn(async move {
                let result = match tokio::task::spawn_blocking(move || {
                    store.search(&query).map_err(|error| error.to_string())
                })
                .await
                {
                    Ok(result) => result,
                    Err(error) => Err(format!("Session search failed: {error}")),
                };
                let _ = tx.send(WidgetUpdate::CommandSearch(result));
            });
        }
    }
}

fn session_browser_columns() -> Vec<BrowserColumn> {
    vec![
        BrowserColumn::fill("Name"),
        BrowserColumn::fixed("Created", 8),
        BrowserColumn::fixed("Last turn", 10),
        BrowserColumn::fixed("Model", 32),
    ]
}

fn format_session_time(timestamp: DateTime<Utc>) -> String {
    timestamp
        .with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

fn format_human_session_time(timestamp: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let duration = now
        .signed_duration_since(timestamp)
        .to_std()
        .or_else(|_| timestamp.signed_duration_since(now).to_std())
        .unwrap_or(Duration::ZERO);
    format_rough_duration(duration)
}

fn format_rough_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        let rounded =
            u64::try_from((duration.as_millis().saturating_add(500)) / 1000).unwrap_or(u64::MAX);
        if rounded >= 60 {
            "1m".to_string()
        } else {
            format!("{rounded}s")
        }
    } else if secs < 3_600 {
        let minutes = (secs + 30) / 60;
        if minutes >= 60 {
            "1h".to_string()
        } else {
            format!("{minutes}m")
        }
    } else if secs < 86_400 {
        let hours = (secs + 1_800) / 3_600;
        if hours >= 24 {
            "1d".to_string()
        } else {
            format!("{hours}h")
        }
    } else {
        let days = (secs + 43_200) / 86_400;
        format!("{days}d")
    }
}

fn new_session_browser_item() -> BrowserItem {
    BrowserItem {
        value: NEW_SESSION_VALUE.into(),
        cells: vec![
            "<new session>".into(),
            String::new(),
            String::new(),
            String::new(),
        ],
        subtitle: None,
        detail: Some("Start a new conversation".into()),
        hover_detail: Some("Start a new conversation".into()),
        search_text: "new session".into(),
        active: false,
    }
}

fn session_browser_item(
    summary: &SessionSummary,
    active_session: Option<Id>,
    subtitle: Option<String>,
) -> BrowserItem {
    let title = summary
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or("(untitled)")
        .to_string();
    let now = Utc::now();
    let created = format_human_session_time(summary.created_at, now);
    let last_turn = format_human_session_time(summary.last_turn_at, now);
    let mut detail_parts = vec![format!("{}/{}", summary.provider, summary.model)];
    if let Some(branch) = summary
        .git_branch
        .as_deref()
        .filter(|branch| !branch.trim().is_empty())
    {
        detail_parts.push(branch.to_string());
    }
    let detail_tail = detail_parts.join(" · ");
    let created_abs = format_session_time(summary.created_at);
    let last_turn_abs = format_session_time(summary.last_turn_at);
    let detail = Some(format!("{} · {detail_tail}", summary.id));
    let hover_detail = Some(format!(
        "{} · Created {created_abs} · Last turn {last_turn_abs} · {detail_tail}",
        summary.id
    ));
    let search_text = format!(
        "{} {} {} {}",
        summary.id,
        summary.provider,
        summary.model,
        summary.git_branch.as_deref().unwrap_or("")
    );
    BrowserItem {
        value: summary.id.to_string(),
        cells: vec![title, created, last_turn, summary.model.clone()],
        subtitle,
        detail,
        hover_detail,
        search_text,
        active: active_session == Some(summary.id),
    }
}

fn session_search_browser_items(
    hits: &[SearchHit],
    active_session: Option<Id>,
) -> Vec<BrowserItem> {
    let mut grouped: Vec<(&SessionSummary, String, usize)> = Vec::new();
    for hit in hits {
        if let Some(entry) = grouped
            .iter_mut()
            .find(|(summary, _, _)| summary.id == hit.summary.id)
        {
            entry.2 += 1;
        } else {
            let role = match &hit.role {
                Role::User => "user",
                Role::Model => "assistant",
                Role::System => "system",
                Role::Custom(name) => name.as_str(),
            };
            grouped.push((&hit.summary, format!("{role}: {}", hit.snippet), 1));
        }
    }
    grouped.sort_by(|(left, _, _), (right, _, _)| {
        right
            .last_turn_at
            .cmp(&left.last_turn_at)
            .then_with(|| right.created_at.cmp(&left.created_at))
    });
    grouped
        .into_iter()
        .map(|(summary, first_match, count)| {
            let subtitle = if count > 1 {
                format!("[{count} matches] {first_match}")
            } else {
                first_match
            };
            session_browser_item(summary, active_session, Some(subtitle))
        })
        .collect()
}

fn sort_session_summaries(sessions: &mut [SessionSummary]) {
    sessions.sort_by(|left, right| {
        right
            .last_turn_at
            .cmp(&left.last_turn_at)
            .then_with(|| right.created_at.cmp(&left.created_at))
    });
}

fn model_detail(model: &ModelSpec, price: Option<&str>) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(price) = price {
        parts.push(price.to_string());
    }
    if let Some(name) = model
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty() && *name != model.id)
    {
        parts.push(name.to_string());
    }
    if let Some(limit) = model.context_limit.filter(|limit| *limit > 0) {
        parts.push(format_context_limit(limit));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

fn format_context_limit(limit: u32) -> String {
    if limit >= 1_000_000 && limit.is_multiple_of(1_000_000) {
        format!("{}M ctx", limit / 1_000_000)
    } else if limit >= 1_000 {
        format!("{}k ctx", limit / 1_000)
    } else {
        format!("{limit} ctx")
    }
}

fn osc_cursor_color(color: ratatui::style::Color) -> Option<String> {
    use ratatui::style::Color;
    match color {
        Color::Rgb(red, green, blue) => Some(format!("#{red:02x}{green:02x}{blue:02x}")),
        Color::Black => Some("black".into()),
        Color::Red => Some("red".into()),
        Color::Green => Some("green".into()),
        Color::Yellow => Some("yellow".into()),
        Color::Blue => Some("blue".into()),
        Color::Magenta => Some("magenta".into()),
        Color::Cyan => Some("cyan".into()),
        Color::Gray => Some("gray".into()),
        Color::DarkGray => Some("darkgray".into()),
        Color::LightRed => Some("#ff5555".into()),
        Color::LightGreen => Some("#55ff55".into()),
        Color::LightYellow => Some("#ffff55".into()),
        Color::LightBlue => Some("#5555ff".into()),
        Color::LightMagenta => Some("#ff55ff".into()),
        Color::LightCyan => Some("#55ffff".into()),
        Color::White => Some("white".into()),
        _ => None,
    }
}

fn apply_cursor_theme(theme: &Theme) -> std::io::Result<()> {
    execute!(std::io::stdout(), SetCursorStyle::SteadyBar)?;
    match theme.palette.cursor {
        ratatui::style::Color::Rgb(red, green, blue) => execute!(
            std::io::stdout(),
            Print(format!(
                "\x1b]12;rgb:{red:02x}{red:02x}/{green:02x}{green:02x}/{blue:02x}{blue:02x}\x1b\\"
            )),
            Print(format!("\x1b]12;#{red:02x}{green:02x}{blue:02x}\x1b\\"))
        )?,
        other => match osc_cursor_color(other) {
            Some(name) => execute!(std::io::stdout(), Print(format!("\x1b]12;{name}\x1b\\")))?,
            None => execute!(std::io::stdout(), Print("\x1b]112\x1b\\"))?,
        },
    }
    Ok(())
}

fn reset_cursor_theme() {
    let _ = execute!(
        std::io::stdout(),
        Print("\x1b]112\x1b\\"),
        SetCursorStyle::DefaultUserShape
    );
}

fn resolve_git_dir(path: &Path) -> Option<PathBuf> {
    let resolved: std::borrow::Cow<'_, Path> = if path.is_absolute() {
        std::borrow::Cow::Borrowed(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        std::borrow::Cow::Owned(cwd.join(path))
    } else {
        std::borrow::Cow::Borrowed(path)
    };
    for dir in resolved.ancestors() {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file() {
            let content = std::fs::read_to_string(&dot_git).ok()?;
            let gitdir = content
                .lines()
                .find_map(|line| line.trim().strip_prefix("gitdir:"))?
                .trim();
            if gitdir.is_empty() {
                return None;
            }
            let gitdir_path = PathBuf::from(gitdir);
            return Some(if gitdir_path.is_absolute() {
                gitdir_path
            } else {
                dir.join(gitdir_path)
            });
        }
    }
    None
}

fn parse_git_head(contents: &str) -> Option<String> {
    let line = contents.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    if let Some(rest) = line.strip_prefix("ref:") {
        let target = rest.trim();
        if target.is_empty() {
            return None;
        }
        if let Some(branch) = target.strip_prefix("refs/heads/") {
            if branch.is_empty() {
                None
            } else {
                Some(branch.to_string())
            }
        } else {
            Some(target.strip_prefix("refs/").unwrap_or(target).to_string())
        }
    } else {
        Some("HEAD".to_string())
    }
}

fn git_branch_at_head(head: &Path) -> Option<String> {
    let contents = std::fs::read_to_string(head).ok()?;
    parse_git_head(&contents)
}

fn git_branch(path: &Path) -> Option<String> {
    let git_dir = resolve_git_dir(path)?;
    git_branch_at_head(&git_dir.join("HEAD"))
}

fn git_branch_label(path: &Path) -> String {
    git_branch(path).unwrap_or_else(|| "-".to_string())
}

pub(crate) fn tool_command(tool: &ToolUse) -> String {
    tool.args
        .get("command")
        .and_then(serde_json::Value::as_str)
        .map_or_else(|| tool.args.to_string(), str::to_string)
}

pub(crate) fn result_text(result_json: &serde_json::Value) -> String {
    match result_json {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::Skill;
    use ratatui::{Terminal, backend::TestBackend};

    fn test_app() -> App {
        App::new(
            Path::new("/tmp/project"),
            &Settings::default(),
            SessionRequest::default(),
        )
    }

    fn test_skill_catalog() -> Arc<SkillCatalog> {
        Arc::new(SkillCatalog::new(vec![
            Skill {
                name: "demo".into(),
                description: "Demo helper for testing".into(),
                path: PathBuf::from("/tmp/skills/demo/SKILL.md"),
                body: "Do the demo.".into(),
            },
            Skill {
                name: "model".into(),
                description: "Colliding model helper".into(),
                path: PathBuf::from("/tmp/skills/model/SKILL.md"),
                body: "Model skill body.".into(),
            },
        ]))
    }

    fn skill_app() -> App {
        test_app().with_skills(test_skill_catalog())
    }

    fn user_prompt(action: Action) -> Option<String> {
        match action {
            Action::Send(op) => match *op {
                Op::UserInput(text) => Some(text),
                _ => None,
            },
            _ => None,
        }
    }

    fn buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
        let mut text = String::new();
        for y in buffer.area.y..buffer.area.bottom() {
            for x in buffer.area.x..buffer.area.right() {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    fn queue_message_for_test(app: &mut App, text: &str) -> Id {
        app.set_input(text.into());
        let action = app.submit_input();
        assert!(
            matches!(action, Action::Send(op) if matches!(&*op, Op::Steer(queued) if queued == text))
        );
        let op_id = Id::op();
        app.attach_sent_op(op_id);
        op_id
    }

    fn busy_app_with_turn() -> App {
        let mut app = test_app();
        app.set_input("first turn".into());
        assert!(matches!(app.submit_input(), Action::Send(_)));
        app
    }

    fn queued_entry_count(app: &App) -> usize {
        app.entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::QueuedUser { .. }))
            .count()
    }

    #[test]
    fn cli_parses_resume_continue_and_no_sessions() -> Result<()> {
        let cli = parse_cli([
            "--resume".to_string(),
            "ses_01MA474C14M5BYSZ9VY0D6EWRR".to_string(),
            "--no-sessions".to_string(),
        ])?;
        assert_eq!(
            cli.resume.as_deref(),
            Some("ses_01MA474C14M5BYSZ9VY0D6EWRR")
        );
        assert!(!cli.continue_latest);
        assert!(cli.no_sessions);
        assert!(!cli.print);
        assert_eq!(cli.prompt, None);
        assert_eq!(cli.output_format, OutputFormat::Text);
        assert!(!cli.version);
        assert!(!cli.help);
        assert!(parse_cli(["--continue".to_string(), "--resume".to_string()]).is_err());
        Ok(())
    }

    #[test]
    fn cli_parses_provider_and_model_overrides() -> Result<()> {
        let cli = parse_cli(
            ["--provider=work", "--model", "company-model", "-p", "hello"].map(str::to_string),
        )?;
        assert_eq!(cli.provider.as_deref(), Some("work"));
        assert_eq!(cli.model.as_deref(), Some("company-model"));
        assert_eq!(cli.prompt.as_deref(), Some("hello"));
        assert!(parse_cli(["--provider"].map(str::to_string)).is_err());
        assert!(parse_cli(["--model="].map(str::to_string)).is_err());
        Ok(())
    }

    #[test]
    fn cli_parses_noninteractive_options_and_prompt_combinations() -> Result<()> {
        let cli = parse_cli(
            ["-p", "do it", "--output-format", "json", "--no-sessions"].map(str::to_string),
        )?;
        assert!(cli.print);
        assert_eq!(cli.prompt.as_deref(), Some("do it"));
        assert_eq!(cli.output_format, OutputFormat::Json);
        assert!(cli.no_sessions);

        let cli = parse_cli(
            [
                "--print",
                "--resume",
                "ses_01MA474C14M5BYSZ9VY0D6EWRR",
                "resume it",
            ]
            .map(str::to_string),
        )?;
        assert!(cli.print);
        assert_eq!(
            cli.resume.as_deref(),
            Some("ses_01MA474C14M5BYSZ9VY0D6EWRR")
        );
        assert_eq!(cli.prompt.as_deref(), Some("resume it"));

        let cli = parse_cli(["--continue", "-p", "--output-format=text"].map(str::to_string))?;
        assert!(cli.print);
        assert!(cli.continue_latest);
        assert_eq!(cli.output_format, OutputFormat::Text);
        assert_eq!(cli.prompt, None);

        let cli = parse_cli(["--help"].map(str::to_string))?;
        assert!(cli.help);
        let cli = parse_cli(["--version"].map(str::to_string))?;
        assert!(cli.version);
        let cli = parse_cli(["positional prompt"].map(str::to_string))?;
        assert_eq!(cli.prompt.as_deref(), Some("positional prompt"));
        assert!(!cli.print);
        let cli = parse_cli(["--", "-starts-with-dash"].map(str::to_string))?;
        assert_eq!(cli.prompt.as_deref(), Some("-starts-with-dash"));

        assert!(parse_cli(["--output-format", "yaml"].map(str::to_string)).is_err());
        assert!(parse_cli(["-p", "one", "two"].map(str::to_string)).is_err());

        assert_eq!(
            combine_prompt(Some("question"), "\n context \n"),
            "question\n\n\n context \n"
        );
        assert_eq!(combine_prompt(None, " context "), " context ");
        assert_eq!(combine_prompt(Some("  question  "), "  "), "  question  ");
        assert_eq!(combine_prompt(Some("  "), " context "), " context ");
        assert_eq!(combine_prompt(None, "  "), "");
        assert!(HELP.contains("-p, --print"));
        assert!(HELP.contains("--output-format"));
        assert!(HELP.contains("--version"));
        Ok(())
    }

    #[test]
    fn noninteractive_request_flags_and_resume_mode() -> Result<()> {
        let settings = Settings::default();
        let request = session_request(
            &settings,
            Path::new("/tmp/project"),
            "model".into(),
            None,
            false,
        );
        assert_eq!(request.terminal, Some(false));
        match resume_op(&request, Id::ses(), false) {
            Op::ResumeSession {
                unattended,
                terminal,
                ..
            } => {
                assert!(unattended);
                assert!(!terminal);
            }
            other => bail!("unexpected resume op: {other:?}"),
        }

        let request = session_request(
            &settings,
            Path::new("/tmp/project"),
            "model".into(),
            None,
            true,
        );
        assert_eq!(request.terminal, Some(true));
        match resume_op(&request, Id::ses(), true) {
            Op::ResumeSession {
                unattended,
                terminal,
                ..
            } => {
                assert!(!unattended);
                assert!(terminal);
            }
            other => bail!("unexpected resume op: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn noninteractive_skill_prompts_expand_from_catalog() -> Result<()> {
        let skills = test_skill_catalog();
        let skill = skills
            .get("demo")
            .ok_or_else(|| anyhow::anyhow!("missing demo skill"))?;
        let expected = skill_prompt(skill, "do thing");
        let slash_skill = crate::skills::expand_skill_invocation(&skills, "/skill demo do thing")
            .map_err(anyhow::Error::msg)?;
        assert_eq!(slash_skill.as_deref(), Some(expected.as_str()));
        let direct = crate::skills::expand_skill_invocation(&skills, "/demo do thing")
            .map_err(anyhow::Error::msg)?;
        assert_eq!(direct.as_deref(), Some(expected.as_str()));
        let plain = crate::skills::expand_skill_invocation(&skills, "plain prompt")
            .map_err(anyhow::Error::msg)?;
        assert_eq!(plain, None);
        assert!(crate::skills::expand_skill_invocation(&skills, "/skill missing").is_err());
        Ok(())
    }

    #[test]
    fn delete_rejects_the_active_session() -> Result<()> {
        use tempfile::TempDir;

        let temp = TempDir::new()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(temp.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1024 * 1024,
        })?);
        let id = Id::ses();
        let path = store.create_session(session_store::SessionMeta {
            id,
            created_at: chrono::Utc::now(),
            cwd: PathBuf::from("/tmp/project"),
            git_branch: None,
            provider: "p".into(),
            model: "m".into(),
            effort: None,
            title: None,
        })?;
        let loaded = store.load_transcript(&id)?;
        let mut app = test_app().with_store(Some(Arc::clone(&store)));
        app.restore_session(&loaded);
        let action = app.handle_slash_command(&format!("delete {id}"));
        assert!(matches!(action, Action::None));
        assert!(path.is_file());
        assert!(matches!(
            app.entries.last(),
            Some(Entry {
                kind: EntryKind::Error(text)
            }) if text.contains("Cannot delete the active session")
        ));
        Ok(())
    }

    #[test]
    fn resuming_session_shows_last_recorded_error() -> Result<()> {
        use tempfile::TempDir;

        let temp = TempDir::new()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(temp.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1024 * 1024,
        })?);
        let id = Id::ses();
        store.create_session(session_store::SessionMeta {
            id,
            created_at: Utc::now(),
            cwd: PathBuf::from("/tmp/project"),
            git_branch: None,
            provider: "p".into(),
            model: "m".into(),
            effort: None,
            title: None,
        })?;
        store.append_messages(&id, &[Message::user_text("hello".into())])?;
        store.record_error(&id, "provider unavailable")?;
        let loaded = store.load_transcript(&id)?;
        let mut app = test_app().with_store(Some(Arc::clone(&store)));
        app.restore_session(&loaded);
        assert!(matches!(
            app.entries.last(),
            Some(Entry {
                kind: EntryKind::Error(text)
            }) if text == "provider unavailable"
        ));
        Ok(())
    }

    #[test]
    fn export_preserves_path_spaces_and_does_not_create_on_error() -> Result<()> {
        use tempfile::TempDir;

        let temp = TempDir::new()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(temp.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1024 * 1024,
        })?);
        let id = Id::ses();
        store.create_session(session_store::SessionMeta {
            id,
            created_at: chrono::Utc::now(),
            cwd: PathBuf::from("/tmp/project"),
            git_branch: None,
            provider: "p".into(),
            model: "m".into(),
            effort: None,
            title: None,
        })?;
        store.append_messages(&id, &[Message::user_text("hello".into())])?;
        let mut app = test_app().with_store(Some(Arc::clone(&store)));
        let target = temp.path().join("my export file.md");
        let _ = app.handle_slash_command(&format!("export {id} md {}", target.display()));
        assert!(target.is_file());
        assert!(fs::read_to_string(&target)?.contains("hello"));

        let missing = Id::ses();
        let missing_target = temp.path().join("missing export.md");
        let _ =
            app.handle_slash_command(&format!("export {missing} md {}", missing_target.display()));
        assert!(!missing_target.exists());
        Ok(())
    }

    #[test]
    fn export_uses_current_session_and_infers_format_from_path() -> Result<()> {
        use tempfile::TempDir;

        let temp = TempDir::new()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(temp.path().join("sessions")),
            max_sessions: None,
            transcript_limit_bytes: 1024 * 1024,
        })?);
        let current = Id::ses();
        for (id, text) in [(current, "current hello"), (Id::ses(), "other hello")] {
            store.create_session(session_store::SessionMeta {
                id,
                created_at: chrono::Utc::now(),
                cwd: PathBuf::from("/tmp/project"),
                git_branch: None,
                provider: "p".into(),
                model: "m".into(),
                effort: None,
                title: None,
            })?;
            store.append_messages(&id, &[Message::user_text(text.into())])?;
        }
        let other = store
            .list_sessions(&ListFilter::default())?
            .into_iter()
            .map(|summary| summary.id)
            .find(|id| *id != current)
            .context("other session")?;
        let mut app = test_app().with_store(Some(Arc::clone(&store)));
        app.active_session = Some(current);

        let _ = app.handle_slash_command("export");
        assert!(matches!(
            app.entries.last(),
            Some(Entry { kind: EntryKind::Info(text) }) if text.contains("# Session") && text.contains("current hello")
        ));

        let _ = app.handle_slash_command("export json");
        assert!(matches!(
            app.entries.last(),
            Some(Entry { kind: EntryKind::Info(text) }) if text.contains("\"role\"") && text.contains("current hello")
        ));

        let md_path = temp.path().join("current.md");
        let _ = app.handle_slash_command(&format!("export {}", md_path.display()));
        assert!(md_path.is_file());
        assert!(fs::read_to_string(&md_path)?.contains("current hello"));

        let json_path = temp.path().join("other.json");
        let _ = app.handle_slash_command(&format!("export {other} {}", json_path.display()));
        assert!(json_path.is_file());
        assert!(fs::read_to_string(&json_path)?.contains("other hello"));

        let bad_path = temp.path().join("other.txt");
        let _ = app.handle_slash_command(&format!("export {other} {}", bad_path.display()));
        assert!(!bad_path.exists());
        assert!(matches!(
            app.entries.last(),
            Some(Entry { kind: EntryKind::Error(text) }) if text.contains("Cannot infer export format")
        ));

        let empty = test_app().with_store(Some(Arc::clone(&store)));
        let mut empty = empty;
        let _ = empty.handle_slash_command("export");
        assert!(matches!(
            empty.entries.last(),
            Some(Entry { kind: EntryKind::Error(text) }) if text == "No active session to export."
        ));
        Ok(())
    }

    #[test]
    fn large_paste_renders_placeholder_and_submits_original_text() -> Result<()> {
        let mut app = test_app();
        let pasted =
            "row one\nrow two\nrow three\nrow four\nrow five\nrow six\nrow seven\nrow eight";
        assert!(matches!(app.handle_paste(pasted), Action::None));
        assert_eq!(app.input, "[Pasted text #1 +8 lines]");
        assert_eq!(app.cursor, app.input.len());
        assert_eq!(app.expanded_input(), pasted);

        let mut terminal = Terminal::new(TestBackend::new(100, 24))?;
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains("[Pasted text #1 +8 lines]"));
        assert!(!rendered.contains("row eight"));

        let action = app.submit_input();
        assert!(matches!(
            action,
            Action::Send(op) if matches!(*op, Op::UserInput(ref text) if text == pasted)
        ));
        assert_eq!(app.input, "");
        assert_eq!(app.expanded_input(), "");
        assert!(matches!(
            app.entries.first(),
            Some(Entry {
                kind: EntryKind::User(text)
            }) if text == pasted
        ));
        Ok(())
    }

    #[test]
    fn small_paste_stays_inline_and_multiple_large_pastes_expand_in_order() -> Result<()> {
        let mut app = test_app();
        assert!(matches!(
            app.handle_paste("one\r\ntwo\r\nthree"),
            Action::None
        ));
        assert_eq!(app.input, "one\ntwo\nthree");
        assert_eq!(app.pasted_texts.len(), 0);
        let long = "x".repeat(300);
        assert!(matches!(app.handle_paste(&long), Action::None));
        assert_eq!(app.input, "one\ntwo\nthree[Pasted text #1 +1 lines]");
        assert_eq!(app.expanded_input(), format!("one\ntwo\nthree{long}"));

        let mut app = test_app();
        let first = "a1\na2\na3\na4\na5\na6\na7\na8";
        let second = "b1\nb2\nb3\nb4\nb5";
        app.handle_paste(first);
        app.input.push(' ');
        app.cursor += 1;
        app.handle_paste(second);
        assert_eq!(
            app.input,
            "[Pasted text #1 +8 lines] [Pasted text #2 +5 lines]"
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 24))?;
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains("[Pasted text #1 +8 lines]"));
        assert!(rendered.contains("[Pasted text #2 +5 lines]"));
        let action = app.submit_input();
        let expected = format!("{first} {second}");
        assert!(matches!(
            action,
            Action::Send(op) if matches!(*op, Op::UserInput(ref text) if *text == expected)
        ));
        Ok(())
    }

    #[test]
    fn paste_placeholders_are_atomic_for_movement_delete_and_history() {
        let mut app = test_app();
        app.handle_paste("one\ntwo\nthree\nfour\nfive");
        assert_eq!(app.input, "[Pasted text #1 +5 lines]");
        let token_len = app.input.len();
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.cursor, 0);
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.cursor, token_len);
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(app.input, "");
        assert_eq!(app.pasted_texts.len(), 0);

        let mut app = test_app();
        app.handle_paste("one\ntwo\nthree\nfour\nfive");
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(app.input, "");
        assert_eq!(app.pasted_texts.len(), 0);

        let mut app = test_app();
        let pasted = "line1\nline2\nline3\nline4\nline5";
        app.handle_paste(pasted);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.input, "");
        assert_eq!(app.pasted_texts.len(), 0);
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.input, pasted);
    }

    #[test]
    fn prompt_submission_preserves_original_whitespace() {
        let mut app = test_app();
        let input = "  indented first line\n\tsecond line  \n";
        app.set_input(input.into());
        let action = app.submit_input();
        assert!(matches!(
            action,
            Action::Send(op) if matches!(&*op, Op::UserInput(text) if text == input)
        ));
        assert!(matches!(
            &app.entries[0].kind,
            EntryKind::User(text) if text == input
        ));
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
        assert_eq!(app.entries.len(), 1);
        assert!(matches!(app.entries[0].kind, EntryKind::User(_)));
        assert_eq!(app.session_name.as_deref(), Some("hello"));
        assert_eq!(app.input, "");
        assert!(app.is_busy());
        assert_eq!(app.state, RunState::Thinking);
    }

    #[test]
    fn queued_prompts_are_steered_and_shown_until_consumed() {
        let mut app = test_app();
        app.set_input("first turn".into());
        assert!(
            matches!(app.submit_input(), Action::Send(op) if matches!(&*op, Op::UserInput(text) if text == "first turn"))
        );

        app.set_input("second turn".into());
        assert!(
            matches!(app.submit_input(), Action::Send(op) if matches!(&*op, Op::Steer(text) if text == "second turn"))
        );
        app.set_input("third turn".into());
        assert!(
            matches!(app.submit_input(), Action::Send(op) if matches!(&*op, Op::Steer(text) if text == "third turn"))
        );
        assert_eq!(app.queued_message_count(), 2);
        assert!(
            matches!(&app.entries[1].kind, EntryKind::QueuedUser { text, .. } if text == "second turn")
        );
        assert!(
            matches!(&app.entries[2].kind, EntryKind::QueuedUser { text, .. } if text == "third turn")
        );
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 24))
            .expect("test terminal");
        terminal
            .draw(|frame| ui::draw(frame, &mut app))
            .expect("draw queued prompts");
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("2 queued"));
        assert!(rendered.contains("second turn"));
        assert!(rendered.contains("third turn"));

        app.on_event(Evt::UserInput("second turn".into()));
        assert_eq!(app.queued_message_count(), 1);
        assert!(matches!(&app.entries[1].kind, EntryKind::User(text) if text == "second turn"));
        assert!(app.is_busy());
        assert_eq!(app.state, RunState::Thinking);

        app.on_event(Evt::TurnEnd {
            turn_id: Id::op(),
            status: TurnEndStatus::Completed,
            steps: 1,
        });
        assert_eq!(app.queued_message_count(), 1);

        app.on_event(Evt::UserInput("third turn".into()));
        assert_eq!(app.queued_message_count(), 0);
        assert!(matches!(&app.entries[2].kind, EntryKind::User(text) if text == "third turn"));
    }

    #[test]
    fn queue_command_and_keybinding_open_busy_queue() -> Result<()> {
        let mut app = test_app();
        app.set_input("/queue".into());
        app.cursor = app.input.len();
        assert!(matches!(app.submit_input(), Action::None));
        assert!(app.widget.is_none());
        assert!(matches!(
            app.entries.last(),
            Some(Entry {
                kind: EntryKind::Info(text)
            }) if text == "No queued messages."
        ));

        let mut app = busy_app_with_turn();
        let _ = queue_message_for_test(&mut app, "queued one");

        app.set_input("/new".into());
        app.cursor = app.input.len();
        assert!(matches!(app.submit_input(), Action::None));
        assert_eq!(app.input, "/new");
        assert!(app.widget.is_none());

        app.set_input("/queue".into());
        app.cursor = app.input.len();
        assert!(matches!(app.submit_input(), Action::None));
        assert!(matches!(app.widget, Some(InteractiveWidget::Queue(_))));
        let mut terminal = Terminal::new(TestBackend::new(100, 24))?;
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains("Queued messages (1)"));
        assert!(rendered.contains("queued one"));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.widget.is_none());

        let action = app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
        assert!(matches!(action, Action::None));
        assert!(matches!(app.widget, Some(InteractiveWidget::Queue(_))));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        let mut settings = Settings::default();
        settings
            .keys
            .insert("C-q".into(), settings::KeyActionSpec::One("no_op".into()));
        settings.keys.insert(
            "A-q".into(),
            settings::KeyActionSpec::One("show_queue".into()),
        );
        let mut custom = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        custom.set_input("first turn".into());
        let _ = custom.submit_input();
        let _ = queue_message_for_test(&mut custom, "custom queued");
        let _ = custom.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
        assert!(custom.widget.is_none());
        let _ = custom.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
        assert!(matches!(custom.widget, Some(InteractiveWidget::Queue(_))));
        Ok(())
    }

    #[test]
    fn queue_widget_navigates_shows_full_detail_and_cancels_without_changes() -> Result<()> {
        let mut app = busy_app_with_turn();
        let multiline = "first line\nsecond line";
        let _ = queue_message_for_test(&mut app, multiline);
        let _ = queue_message_for_test(&mut app, "unique single");

        app.set_input("/queue".into());
        app.cursor = app.input.len();
        let _ = app.submit_input();
        let mut terminal = Terminal::new(TestBackend::new(100, 24))?;
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains("Queued messages (2)"));
        assert!(rendered.contains("first line second line"));
        assert!(rendered.contains("2L"));
        assert!(rendered.contains("unique single"));

        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains("Message #"));
        assert!(rendered.contains("first line"));
        assert!(rendered.contains("second line"));
        let Some(InteractiveWidget::Queue(queue)) = app.widget.as_ref() else {
            bail!("queue widget should be open");
        };
        assert_eq!(
            queue.selected_item().map(|item| item.detail.as_str()),
            Some(multiline)
        );

        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let Some(InteractiveWidget::Queue(queue)) = app.widget.as_ref() else {
            bail!("first Esc only closes detail");
        };
        assert!(!queue.detail_open);

        let _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains("unique single"));
        let action = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(app.widget.is_none());
        assert_eq!(app.queued_message_count(), 2);
        assert_eq!(queued_entry_count(&app), 2);

        app.set_input("/queue".into());
        app.cursor = app.input.len();
        let _ = app.submit_input();
        let _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert!(matches!(action, Action::Send(op) if matches!(&*op, Op::Steer(_))));
        assert_eq!(app.queued_message_count(), 1);
        assert_eq!(queued_entry_count(&app), 1);
        assert!(app.queue_confirm.is_none());
        let Some(InteractiveWidget::Queue(queue)) = app.widget.as_ref() else {
            bail!("widget stays open while one message remains");
        };
        assert_eq!(queue.items.len(), 1);
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains("Queued messages (1)"));
        assert!(rendered.contains("first line second line"));

        let action = app.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(app.queue_confirm.is_some());
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert!(app.queue_confirm.is_none());
        assert_eq!(app.queued_message_count(), 1);
        assert!(matches!(app.widget, Some(InteractiveWidget::Queue(_))));
        Ok(())
    }

    #[test]
    fn queue_remove_confirms_multiline_duplicates_and_requires_confirmation_for_all() -> Result<()>
    {
        let mut app = busy_app_with_turn();
        let multiline = "line one\nline two";
        let _ = queue_message_for_test(&mut app, multiline);

        app.set_input("/queue".into());
        app.cursor = app.input.len();
        let _ = app.submit_input();
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        let Some(confirm) = app.queue_confirm.as_ref() else {
            bail!("multiline confirmation should be open");
        };
        assert!(confirm.question.contains("multiline queued message #1"));
        assert!(confirm.question.contains("2 lines"));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.queue_confirm.is_none());
        assert_eq!(app.queued_message_count(), 1);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(matches!(action, Action::Send(op) if matches!(&*op, Op::Steer(_))));
        assert_eq!(app.queued_message_count(), 0);
        assert_eq!(queued_entry_count(&app), 0);
        assert!(app.widget.is_none());

        let mut app = busy_app_with_turn();
        let first_op = queue_message_for_test(&mut app, "same prompt");
        let second_op = queue_message_for_test(&mut app, "same prompt");
        app.set_input("/queue".into());
        app.cursor = app.input.len();
        let _ = app.submit_input();
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        let Some(confirm) = app.queue_confirm.as_ref() else {
            bail!("duplicate confirmation should be open");
        };
        assert!(confirm.question.contains("Remove queued message #1?"));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.queued_message_count(), 2);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                &*op,
                Op::Steer(cancel) if decode_cancel_steer(cancel) == Some(vec![first_op])
            )
        ));
        assert_eq!(app.queued_message_count(), 1);
        assert_eq!(queued_entry_count(&app), 1);
        assert_eq!(app.queued_messages.front().map(|q| q.id), Some(2));
        assert_eq!(
            app.queued_messages.front().and_then(|q| q.op_id),
            Some(second_op)
        );

        let action = app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(matches!(action, Action::None));
        let Some(confirm) = app.queue_confirm.as_ref() else {
            bail!("remove all confirmation should be open");
        };
        assert_eq!(confirm.question, "Remove all 1 queued messages?");
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert_eq!(app.queued_message_count(), 1);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                &*op,
                Op::Steer(cancel) if decode_cancel_steer(cancel) == Some(vec![second_op])
            )
        ));
        assert_eq!(app.queued_message_count(), 0);
        assert_eq!(queued_entry_count(&app), 0);
        assert!(app.widget.is_none());
        assert!(app.queue_confirm.is_none());

        let mut app = busy_app_with_turn();
        let op1 = queue_message_for_test(&mut app, "same prompt");
        let op2 = queue_message_for_test(&mut app, "same prompt");
        app.set_input("/queue".into());
        app.cursor = app.input.len();
        let _ = app.submit_input();
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                &*op,
                Op::Steer(cancel) if decode_cancel_steer(cancel) == Some(vec![op1, op2])
            )
        ));
        assert!(app.widget.is_none());
        Ok(())
    }

    #[test]
    fn queued_identity_handles_duplicates_interrupt_clear_resume_and_handoff() {
        let mut app = busy_app_with_turn();
        let first_op = queue_message_for_test(&mut app, "dup");
        let second_op = queue_message_for_test(&mut app, "dup");
        let interrupt = app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(matches!(interrupt, Action::Send(op) if matches!(*op, Op::Interrupt)));
        assert_eq!(app.queued_message_count(), 2);
        assert_eq!(queued_entry_count(&app), 2);

        let first_id = app.queued_messages.front().map(|q| q.id);
        app.on_event_with_parent(Evt::UserInput("dup".into()), Some(second_op));
        assert_eq!(app.queued_message_count(), 1);
        assert_eq!(
            app.queued_messages.front().and_then(|q| q.op_id),
            Some(first_op)
        );
        assert_eq!(app.queued_messages.front().map(|q| q.id), first_id);
        assert_eq!(queued_entry_count(&app), 1);
        assert!(matches!(
            app.entries.iter().rev().find(|entry| matches!(entry.kind, EntryKind::User(_))),
            Some(Entry { kind: EntryKind::User(text) }) if text == "dup"
        ));

        let handed_id = app.next_queued_id.saturating_sub(1);
        let action = app.request_queue_remove(handed_id);
        assert!(matches!(action, Action::None));
        assert_eq!(app.queued_message_count(), 1);

        let action = app.request_queue_remove(first_id.unwrap_or_default());
        assert!(matches!(action, Action::Send(_)));
        assert_eq!(app.queued_message_count(), 0);
        assert!(app.widget.is_none());

        let mut app = busy_app_with_turn();
        let _ = queue_message_for_test(&mut app, "first queued");
        let _ = queue_message_for_test(&mut app, "second queued");
        let clear = app.handle_slash_command("clear");
        assert!(matches!(clear, Action::Send(op) if matches!(*op, Op::StartSession(_))));
        assert_eq!(app.queued_message_count(), 0);
        assert_eq!(queued_entry_count(&app), 0);
        assert!(app.entries.is_empty());
        assert!(app.widget.is_none());

        let mut app = busy_app_with_turn();
        let _ = queue_message_for_test(&mut app, "before resume");
        app.set_input("/queue".into());
        app.cursor = app.input.len();
        let _ = app.submit_input();
        assert!(matches!(app.widget, Some(InteractiveWidget::Queue(_))));
        let session_id = Id::ses();
        let loaded = session_store::LoadedSession {
            meta: session_store::SessionMeta {
                id: session_id,
                created_at: Utc::now(),
                cwd: PathBuf::from("/tmp/project"),
                git_branch: None,
                provider: "p".into(),
                model: "m".into(),
                effort: None,
                title: Some("Saved".into()),
            },
            last_turn_at: Utc::now(),
            title: Some("Saved".into()),
            messages: vec![Message::user_text("saved message".into())],
            last_error: None,
            path: PathBuf::from("/tmp/session.jsonl"),
        };
        app.restore_session(&loaded);
        assert_eq!(app.queued_message_count(), 0);
        assert_eq!(queued_entry_count(&app), 0);
        assert!(app.widget.is_none());
        assert!(app.queue_confirm.is_none());
        assert_eq!(app.active_session, Some(session_id));

        let mut app = busy_app_with_turn();
        let op = queue_message_for_test(&mut app, "line one\nline two");
        app.set_input("/queue".into());
        app.cursor = app.input.len();
        let _ = app.submit_input();
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert!(app.queue_confirm.is_some());
        app.on_event_with_parent(Evt::UserInput("line one\nline two".into()), Some(op));
        assert_eq!(app.queued_message_count(), 0);
        assert!(app.widget.is_none());
        assert!(app.queue_confirm.is_none());

        let op_a = Id::op();
        let op_b = Id::op();
        let encoded = encode_cancel_steer(&[op_a, op_b]);
        assert_eq!(decode_cancel_steer(&encoded), Some(vec![op_a, op_b]));
        assert_eq!(decode_cancel_steer("plain guidance"), None);
    }

    #[test]
    fn slash_commands_are_not_added_to_the_message_queue() {
        let mut app = test_app();
        app.set_input("first turn".into());
        let _ = app.submit_input();
        app.set_input("/new".into());
        assert!(matches!(app.submit_input(), Action::None));
        assert_eq!(app.queued_message_count(), 0);
        assert_eq!(app.input, "/new");
    }

    #[test]
    fn ctrl_c_interrupts_a_busy_turn() {
        let mut app = test_app();
        app.state = RunState::Thinking;
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(matches!(action, Action::Send(op) if matches!(*op, Op::Interrupt)));
    }

    #[test]
    fn default_ctrl_c_chain_exits_when_idle_or_after_interrupting_a_turn() {
        let ctrl_c = || KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let mut app = test_app();
        assert!(matches!(app.handle_key(ctrl_c()), Action::None));
        let hints = app.pending_key_hints().unwrap_or_else(|| KeyHints {
            prefix: String::new(),
            entries: Vec::new(),
        });
        assert_eq!(hints.prefix, "C-c");
        assert!(
            hints
                .entries
                .iter()
                .any(|entry| entry.key == "C-c" && entry.command == "exit")
        );
        let action = app.handle_key(ctrl_c());
        assert!(matches!(action, Action::Quit));
        assert!(app.pending_key_hints().is_none());

        let mut busy = busy_app_with_turn();
        let action = busy.handle_key(ctrl_c());
        assert!(matches!(action, Action::Send(op) if matches!(*op, Op::Interrupt)));
        assert!(busy.pending_key_hints().is_some());
        let action = busy.handle_key(ctrl_c());
        assert!(matches!(action, Action::Quit));
        assert!(busy.pending_key_hints().is_none());
    }

    #[test]
    fn exit_chain_requires_consecutive_strokes_and_resets_on_other_input() {
        let ctrl_c = || KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

        let mut app = test_app();
        assert!(matches!(app.handle_key(ctrl_c()), Action::None));
        assert!(matches!(
            app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            Action::None
        ));
        assert_eq!(app.input, "a");
        assert!(app.pending_key_hints().is_none());
        assert!(matches!(app.handle_key(ctrl_c()), Action::None));
        assert!(matches!(app.handle_key(ctrl_c()), Action::Quit));

        let mut app = test_app();
        let initial_theme = app.theme().name.clone();
        assert!(matches!(app.handle_key(ctrl_c()), Action::None));
        assert!(matches!(
            app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)),
            Action::None
        ));
        assert_ne!(app.theme().name, initial_theme);
        assert!(app.pending_key_hints().is_none());
        assert!(matches!(app.handle_key(ctrl_c()), Action::None));

        let mut app = test_app();
        assert!(matches!(app.handle_key(ctrl_c()), Action::None));
        let _ = app.handle_paste("pasted text");
        assert!(app.pending_key_hints().is_none());
        assert!(matches!(app.handle_key(ctrl_c()), Action::None));
        assert!(app.pending_key_hints().is_some());
        assert!(matches!(app.handle_key(ctrl_c()), Action::Quit));
    }

    #[test]
    fn exit_keybindings_are_configurable_with_chains_and_aliases() {
        let ctrl_c = || KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let ctrl_x = || KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);

        let mut settings = Settings::default();
        settings.keys.insert(
            "global:C-c".into(),
            settings::KeyActionSpec::One("no_op".into()),
        );
        settings.keys.insert(
            "global:C-c C-c".into(),
            settings::KeyActionSpec::One("no_op".into()),
        );
        settings.keys.insert(
            "global:C-x".into(),
            settings::KeyActionSpec::One("exit".into()),
        );
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        assert!(matches!(app.handle_key(ctrl_c()), Action::None));
        assert!(matches!(app.handle_key(ctrl_c()), Action::None));
        assert!(app.pending_key_hints().is_none());
        let action = app.handle_key(ctrl_x());
        assert!(matches!(action, Action::Quit));

        let mut settings = Settings::default();
        settings.keys.insert(
            "global:C-c C-x".into(),
            settings::KeyActionSpec::One("exit".into()),
        );
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        assert!(matches!(app.handle_key(ctrl_c()), Action::None));
        let hints = app.pending_key_hints();
        assert!(hints.is_some_and(|hints| {
            hints.entries.iter().any(|entry| {
                entry.key == "C-x" && entry.command == "exit" && !entry.description.is_empty()
            })
        }));
        let action = app.handle_key(ctrl_x());
        assert!(matches!(action, Action::Quit));
        assert!(app.pending_key_hints().is_none());

        let mut settings = Settings::default();
        settings.keys.insert(
            "composer:A-x".into(),
            settings::KeyActionSpec::One("interrupt_or_exit".into()),
        );
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        let alt_x = || KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT);
        assert!(matches!(app.handle_key(alt_x()), Action::None));
        assert!(matches!(app.handle_key(alt_x()), Action::None));
        assert!(app.pending_key_hints().is_none());
    }

    #[test]
    fn key_chain_hint_renders_bottom_right_in_secondary_color_and_runs_on_completion() -> Result<()>
    {
        let mut settings = Settings::default();
        settings.keys.insert(
            "composer:z z".into(),
            settings::KeyActionSpec::One("clear_input".into()),
        );
        settings.keys.insert(
            "composer:z t".into(),
            settings::KeyActionSpec::One("next_theme".into()),
        );
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        app.set_input("draft".into());
        let initial_theme = app.theme().name.clone();
        let palette = app.theme().palette;
        let z = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE);

        assert!(matches!(app.handle_key(z), Action::None));
        assert_eq!(app.input, "draft");
        let hints = app
            .pending_key_hints()
            .ok_or_else(|| anyhow::anyhow!("missing key chain hints"))?;
        assert_eq!(hints.prefix, "z");
        assert_eq!(hints.entries.len(), 2);
        assert!(hints.entries.iter().any(|entry| {
            entry.key == "z" && entry.command == "clear_input" && !entry.description.is_empty()
        }));
        assert!(hints.entries.iter().any(|entry| {
            entry.key == "t" && entry.command == "next_theme" && !entry.description.is_empty()
        }));

        let mut terminal = Terminal::new(TestBackend::new(100, 24))?;
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        let hint_line = rendered
            .lines()
            .enumerate()
            .find(|(_, line)| line.contains("Next keys: z"))
            .ok_or_else(|| anyhow::anyhow!("missing bottom-right key hint header"))?;
        // 3 content lines + 2 border lines = 5 rows anchored at bottom of 24-row frame (rows 19..=23).
        assert_eq!(
            hint_line.0, 20,
            "key hint header should sit near the bottom edge, row {}",
            hint_line.0
        );
        let column = hint_line
            .1
            .find("Next keys: z")
            .ok_or_else(|| anyhow::anyhow!("missing hint column"))?;
        assert!(
            column > 40,
            "key hint should sit on the right, column {column}"
        );
        assert!(rendered.contains("z  clear_input"));
        assert!(rendered.contains("t  next_theme"));

        // Verify the entire popup uses secondary color with no accent or info colors.
        let buffer = terminal.backend().buffer();
        let popup_left = (0..100u16)
            .rev()
            .find(|&x| buffer[(x, 19)].symbol() == "┌")
            .ok_or_else(|| anyhow::anyhow!("missing popup top-left border"))?;
        assert_eq!(buffer[(99, 23)].symbol(), "┘");
        for y in 19..24u16 {
            for x in popup_left..100u16 {
                let cell = &buffer[(x, y)];
                assert_eq!(
                    cell.fg, palette.secondary,
                    "popup cell ({x}, {y}) should use secondary fg"
                );
                assert_ne!(cell.fg, palette.accent);
                assert_ne!(cell.fg, palette.info);
            }
        }

        let action = app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert_ne!(app.theme().name, initial_theme);
        assert!(app.pending_key_hints().is_none());

        assert!(matches!(app.handle_key(z), Action::None));
        assert!(matches!(app.handle_key(z), Action::None));
        assert_eq!(app.input, "");
        assert!(app.pending_key_hints().is_none());
        Ok(())
    }

    #[test]
    fn key_chain_mismatch_resets_and_processes_the_key_normally() {
        let mut settings = Settings::default();
        settings.keys.insert(
            "composer:z z".into(),
            settings::KeyActionSpec::One("clear_input".into()),
        );
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        app.set_input("draft".into());
        let z = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE);

        assert!(matches!(app.handle_key(z), Action::None));
        assert!(app.pending_key_hints().is_some());
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert_eq!(app.input, "draftx");
        assert!(app.pending_key_hints().is_none());

        assert!(matches!(app.handle_key(z), Action::None));
        let action = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert_eq!(app.input, "");
        assert!(app.pending_key_hints().is_none());
    }

    #[test]
    fn key_chains_work_in_widgets_before_text_input() -> Result<()> {
        let mut settings = Settings::default();
        settings.keys.insert(
            "picker:z z".into(),
            settings::KeyActionSpec::One("move_down".into()),
        );
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        let items = ["one", "two", "three"]
            .into_iter()
            .map(|name| PickerItem {
                value: name.into(),
                label: name.into(),
                detail: None,
                active: false,
                supported_efforts: None,
                effort: None,
                insert_range: None,
            })
            .collect();
        app.widget = Some(InteractiveWidget::Picker(Picker::ready(
            WidgetTarget::Model,
            "Select model",
            "No models",
            items,
        )));
        let z = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE);

        assert!(matches!(app.handle_key(z), Action::None));
        assert!(app.pending_key_hints().is_some());
        let Some(InteractiveWidget::Picker(picker)) = app.widget.as_ref() else {
            bail!("picker should stay open");
        };
        assert_eq!(picker.filter, "");
        assert_eq!(picker.selected, 0);

        assert!(matches!(app.handle_key(z), Action::None));
        assert!(app.pending_key_hints().is_none());
        let Some(InteractiveWidget::Picker(picker)) = app.widget.as_ref() else {
            bail!("picker should stay open");
        };
        assert_eq!(picker.filter, "");
        assert_eq!(picker.selected, 1);

        assert!(matches!(app.handle_key(z), Action::None));
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(app.pending_key_hints().is_none());
        let Some(InteractiveWidget::Picker(picker)) = app.widget.as_ref() else {
            bail!("picker should stay open");
        };
        assert_eq!(picker.filter, "q");
        Ok(())
    }

    #[test]
    fn slash_exit_and_quit_alias_request_quit() {
        let mut app = test_app();
        app.set_input("/exit".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::Quit));

        let mut app = test_app();
        app.set_input("/quit".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::Quit));
    }

    #[test]
    fn dark_theme_is_the_default() {
        let app = test_app();
        assert_eq!(app.theme().name, "Dark");
        assert_eq!(
            app.theme().palette.background,
            ratatui::style::Color::Rgb(30, 30, 30)
        );
    }

    #[test]
    fn ctrl_t_cycles_all_themes_and_returns_to_the_default() {
        let mut app = test_app();
        let key = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL);

        assert!(matches!(app.handle_key(key), Action::None));
        assert_eq!(app.theme().name, "Midnight");
        assert!(matches!(app.handle_key(key), Action::None));
        assert_eq!(app.theme().name, "Light");
        assert!(matches!(app.handle_key(key), Action::None));
        assert_eq!(app.theme().name, "Dark");
    }

    #[test]
    fn multiline_input_renders_one_line_per_input_line() -> Result<()> {
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.input = "one\ntwo".into();
        app.cursor = app.input.len();

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let first: String = (3..12).map(|x| buffer[(x, 8)].symbol()).collect();
        let second: String = (3..12).map(|x| buffer[(x, 9)].symbol()).collect();
        assert!(first.starts_with("❯ one"));
        assert!(second.starts_with("  two"));
        assert_eq!(buffer[(3, 9)].bg, Theme::dark().palette.background);
        assert_eq!(buffer[(5, 9)].bg, Theme::dark().palette.prompt_background);
        assert_eq!(buffer[(7, 9)].bg, Theme::dark().palette.prompt_background);
        assert_eq!(buffer[(8, 9)].symbol(), "▎");
        assert_eq!(buffer[(8, 9)].fg, Theme::dark().palette.cursor);
        assert_eq!(buffer[(8, 9)].bg, Theme::dark().palette.background);
        assert_ne!(buffer[(9, 9)].bg, Theme::dark().palette.prompt_background);
        assert_eq!(buffer[(3, 8)].bg, Theme::dark().palette.prompt_background);
        assert_eq!(buffer[(5, 8)].bg, Theme::dark().palette.prompt_background);
        Ok(())
    }

    #[test]
    fn wrapped_input_aligns_continuation_rows_with_first_row_text() -> Result<()> {
        let backend = TestBackend::new(30, 12);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.input = "alpha beta gamma delta epsilon".into();
        app.cursor = 0;

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let first: String = (3..27).map(|x| buffer[(x, 8)].symbol()).collect();
        let second: String = (3..27).map(|x| buffer[(x, 9)].symbol()).collect();
        assert!(first.starts_with("❯ alpha "));
        assert!(
            second.starts_with("  ") && !second[2..].trim().is_empty(),
            "wrapped continuation should align with first row text, got `{second}`"
        );
        assert_eq!(buffer[(3, 9)].symbol(), " ");
        assert_eq!(buffer[(4, 9)].symbol(), " ");
        assert_eq!(buffer[(3, 9)].bg, Theme::dark().palette.background);
        assert_eq!(buffer[(5, 9)].bg, Theme::dark().palette.prompt_background);
        Ok(())
    }

    #[test]
    fn inactive_prompt_symbol_uses_secondary_dimmed_style() -> Result<()> {
        let backend = TestBackend::new(60, 16);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.input = "hi".into();
        app.cursor = app.input.len();
        app.command_help();
        assert!(matches!(app.widget, Some(InteractiveWidget::Popup(_))));

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let prompt = buffer
            .content
            .iter()
            .find(|cell| cell.symbol() == "❯")
            .ok_or_else(|| anyhow::anyhow!("prompt symbol was not rendered"))?;
        let palette = Theme::dark().palette;
        assert_eq!(prompt.fg, palette.secondary);
        assert!(prompt.modifier.contains(ratatui::style::Modifier::DIM));
        assert!(!prompt.modifier.contains(ratatui::style::Modifier::BOLD));

        app.widget = None;
        app.queue_confirm = Some(QueueConfirm {
            id: Some(1),
            question: "Remove queued message #1?".into(),
        });
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let prompt = buffer
            .content
            .iter()
            .find(|cell| cell.symbol() == "❯")
            .ok_or_else(|| anyhow::anyhow!("prompt symbol was not rendered"))?;
        assert_eq!(prompt.fg, palette.secondary);
        assert!(prompt.modifier.contains(ratatui::style::Modifier::DIM));
        Ok(())
    }

    #[test]
    fn cursor_cell_matches_prompt_symbol_color() -> Result<()> {
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.input = "hi".into();
        app.cursor = app.input.len();

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let prompt = &buffer[(3, 7)];
        let cursor = &buffer[(7, 7)];
        assert_eq!(prompt.symbol(), "❯");
        assert_eq!(cursor.symbol(), "▎");
        assert_eq!(cursor.fg, prompt.fg);
        assert_eq!(cursor.bg, Theme::dark().palette.background);
        Ok(())
    }

    #[test]
    fn cursor_cell_uses_configured_theme_cursor_color() -> Result<()> {
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend)?;
        let mut settings = Settings::default();
        settings.theme.accent = Some("#112233".into());
        settings.theme.cursor = Some("#44aa88".into());
        let mut app = App::new(
            Path::new("/tmp/project"),
            &settings,
            SessionRequest::default(),
        );
        app.input = "hi".into();
        app.cursor = app.input.len();

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let prompt = &buffer[(3, 7)];
        let cursor = &buffer[(7, 7)];
        assert_eq!(prompt.fg, ratatui::style::Color::Rgb(0x11, 0x22, 0x33));
        assert_eq!(cursor.symbol(), "▎");
        assert_eq!(cursor.fg, ratatui::style::Color::Rgb(0x44, 0xaa, 0x88));
        assert_eq!(cursor.bg, Theme::dark().palette.background);
        Ok(())
    }

    #[test]
    fn cursor_uses_block_inside_input_and_on_inline_hint() -> Result<()> {
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.input = "hi".into();
        app.cursor = 0;

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let cursor = &buffer[(5, 7)];
        assert_eq!(cursor.symbol(), "h");
        assert_eq!(cursor.bg, Theme::dark().palette.cursor);
        assert_eq!(cursor.fg, Theme::dark().palette.background);

        app.input = "one\ntwo".into();
        app.cursor = 3;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let newline_cursor = &buffer[(8, 6)];
        assert_eq!(newline_cursor.symbol(), " ");
        assert_eq!(newline_cursor.bg, Theme::dark().palette.cursor);
        assert_eq!(newline_cursor.fg, Theme::dark().palette.background);

        app.input = "/re".into();
        app.cursor = app.input.len();
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let hint_cursor = &buffer[(8, 7)];
        assert_eq!(hint_cursor.symbol(), "n");
        assert_eq!(hint_cursor.fg, Theme::dark().palette.background);
        assert_eq!(hint_cursor.bg, Theme::dark().palette.cursor);
        assert_eq!(buffer[(9, 7)].symbol(), "a");
        assert_eq!(buffer[(9, 7)].fg, Theme::dark().palette.muted);
        Ok(())
    }

    #[test]
    fn inline_slash_hint_uses_filled_cursor_cell_without_gap() -> Result<()> {
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.input = "/l".into();
        app.cursor = app.input.len();

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(6, 7)].symbol(), "l");
        assert_eq!(buffer[(7, 7)].symbol(), "o");
        assert_eq!(buffer[(7, 7)].fg, Theme::dark().palette.background);
        assert_eq!(buffer[(7, 7)].bg, Theme::dark().palette.cursor);
        assert_eq!(buffer[(8, 7)].symbol(), "g");
        assert_eq!(buffer[(8, 7)].fg, Theme::dark().palette.muted);
        assert_eq!(buffer[(9, 7)].symbol(), "s");
        assert!(!buffer.content.iter().any(|cell| cell.symbol() == "▎"));
        Ok(())
    }

    #[test]
    fn placeholder_is_not_highlighted() -> Result<()> {
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(3, 7)].symbol(), "❯");
        assert_eq!(buffer[(5, 7)].symbol(), "▎");
        assert_eq!(buffer[(5, 7)].fg, Theme::dark().palette.cursor);
        assert_eq!(buffer[(6, 7)].symbol(), "S");
        assert_ne!(buffer[(3, 7)].bg, Theme::dark().palette.prompt_background);
        assert_ne!(buffer[(5, 7)].bg, Theme::dark().palette.prompt_background);
        assert_ne!(buffer[(6, 7)].bg, Theme::dark().palette.prompt_background);
        Ok(())
    }

    #[test]
    fn composer_borders_are_full_width_and_input_is_inset() -> Result<()> {
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 6)].symbol(), "─");
        assert_eq!(buffer[(39, 6)].symbol(), "─");
        assert_eq!(buffer[(0, 8)].symbol(), "─");
        assert_eq!(buffer[(39, 8)].symbol(), "─");
        assert_eq!(buffer[(3, 7)].symbol(), "❯");
        Ok(())
    }

    #[test]
    fn copied_content_appears_as_a_temporary_status_notice() -> Result<()> {
        let backend = TestBackend::new(120, 12);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.show_flash_notice("Copied popup content (5 chars) via OSC 52");

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("Copied popup content (5 chars) via OSC 52"));
        assert!(!text.contains("0% ctx"));

        assert!(app.flash_notice.is_some());
        if let Some(notice) = app.flash_notice.as_mut() {
            notice.expires_at = Instant::now();
        }
        app.clear_expired_flash_notice();
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let text = buffer_text(terminal.backend().buffer());
        assert!(!text.contains("Copied popup content"));
        assert!(text.contains("0% ctx"));
        Ok(())
    }

    #[test]
    fn a_new_copy_notice_replaces_the_previous_notice() {
        let mut app = test_app();
        app.show_flash_notice("first");
        app.show_flash_notice("second");
        assert_eq!(app.active_flash_notice(), Some("second"));
    }

    #[test]
    fn status_line_is_the_simple_model_footer() -> Result<()> {
        let backend = TestBackend::new(120, 12);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.model_id = "test-model".into();
        app.provider_id = "openai-compatible".into();
        app.project_name = "kmet".into();
        app.branch = "master".into();
        app.session_name = Some("hey".into());
        app.state = RunState::Idle;

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let text = buffer_text(buffer);
        assert!(text.contains("test-model · openai-compatible · kmet · 0% ctx · master · hey"));
        assert!(!text.contains("esc / ctrl-c to interrupt"));
        let status = &buffer[(3, 11)];
        assert_eq!(status.fg, Theme::dark().palette.secondary);
        assert!(!status.modifier.contains(ratatui::style::Modifier::DIM));
        assert_ne!(status.fg, Theme::dark().palette.accent);
        Ok(())
    }

    #[test]
    fn effort_shortcuts_adjust_supported_effort_levels() {
        let mut app = test_app();
        app.model_id = "gpt-4.1".into();
        let _ = app.apply_widget_update(
            WidgetUpdate::Models(Ok(vec![ModelSpec {
                id: "gpt-4.1".into(),
                supported_efforts: Some(vec![Effort::Low, Effort::Medium, Effort::High]),
                effort: Some(Effort::High),
                ..Default::default()
            }])),
            None,
        );
        assert_eq!(app.base_request.effort, None);

        let action = app.handle_key(KeyEvent::new(KeyCode::Char(','), KeyModifiers::ALT));
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                *op,
                Op::UpdateSession(SessionUpdate {
                    model: Some(ModelSpec {
                        ref id,
                        effort: Some(Effort::Medium),
                        ..
                    }),
                    ..
                }) if id == "gpt-4.1"
            )
        ));
        assert_eq!(app.base_request.effort, Some(Effort::Medium));

        let action = app.handle_key(KeyEvent::new(KeyCode::Char(','), KeyModifiers::ALT));
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                *op,
                Op::UpdateSession(SessionUpdate {
                    model: Some(ModelSpec {
                        effort: Some(Effort::Low),
                        ..
                    }),
                    ..
                })
            )
        ));
        assert_eq!(app.base_request.effort, Some(Effort::Low));

        let action = app.handle_key(KeyEvent::new(KeyCode::Char(','), KeyModifiers::ALT));
        assert!(matches!(action, Action::None));
        assert_eq!(app.base_request.effort, Some(Effort::Low));

        let action = app.handle_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT));
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                *op,
                Op::UpdateSession(SessionUpdate {
                    model: Some(ModelSpec {
                        effort: Some(Effort::Medium),
                        ..
                    }),
                    ..
                })
            )
        ));
        assert_eq!(app.base_request.effort, Some(Effort::Medium));

        let action = app.handle_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT));
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                *op,
                Op::UpdateSession(SessionUpdate {
                    model: Some(ModelSpec {
                        effort: Some(Effort::High),
                        ..
                    }),
                    ..
                })
            )
        ));
        assert_eq!(app.base_request.effort, Some(Effort::High));

        let action = app.handle_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT));
        assert!(matches!(action, Action::None));
        assert_eq!(app.base_request.effort, Some(Effort::High));

        let mut unknown = test_app();
        unknown.model_id = "unknown-model".into();
        unknown.base_request.effort = Some(Effort::Min);
        let action = unknown.handle_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT));
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                *op,
                Op::UpdateSession(SessionUpdate {
                    model: Some(ModelSpec {
                        effort: Some(Effort::Low),
                        ..
                    }),
                    ..
                })
            )
        ));
        assert_eq!(unknown.base_request.effort, Some(Effort::Low));
    }

    #[test]
    fn session_restore_shows_estimated_context_usage() -> Result<()> {
        let settings = Settings {
            model: "m".into(),
            context_limit: 10_000,
            ..Settings::default()
        };
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        let messages = vec![Message::user_text("x".repeat(3_000))];
        let expected = u32::try_from(freehand::estimate_messages_tokens(&messages))?;
        let loaded = session_store::LoadedSession {
            meta: session_store::SessionMeta {
                id: Id::ses(),
                created_at: Utc::now(),
                cwd: PathBuf::from("/tmp/kmet"),
                git_branch: None,
                provider: "openai".into(),
                model: "m".into(),
                effort: None,
                title: Some("Restored".into()),
            },
            last_turn_at: Utc::now(),
            title: Some("Restored".into()),
            messages,
            last_error: None,
            path: PathBuf::from("/tmp/session.jsonl"),
        };
        app.restore_session(&loaded);
        let context = app.context.context("missing restored context estimate")?;
        assert_eq!(context.used_tokens, expected);
        assert_eq!(context.limit_tokens, 10_000);
        assert!(app.context_percent() > 0);

        let mut terminal = Terminal::new(TestBackend::new(120, 12))?;
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains(&format!("{}% ctx", app.context_percent())));

        // Session info arriving after restore can refine the context limit.
        let mut info = SessionInfo::default();
        info.model.id = "m".into();
        info.model.context_limit = Some(20_000);
        app.on_event_with_parent(Evt::SessionStart(Box::new(info)), None);
        let updated = app.context.context("context estimate should remain")?;
        assert_eq!(updated.used_tokens, expected);
        assert_eq!(updated.limit_tokens, 20_000);
        Ok(())
    }

    #[test]
    fn session_restore_with_auto_limit_keeps_estimate_for_session_start() -> Result<()> {
        let settings = Settings {
            model: "m".into(),
            context_limit: 0,
            ..Settings::default()
        };
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        let messages = vec![Message::user_text("x".repeat(3_000))];
        let expected = u32::try_from(freehand::estimate_messages_tokens(&messages))?;
        let loaded = session_store::LoadedSession {
            meta: session_store::SessionMeta {
                id: Id::ses(),
                created_at: Utc::now(),
                cwd: PathBuf::from("/tmp/kmet"),
                git_branch: None,
                provider: "openai".into(),
                model: "m".into(),
                effort: None,
                title: None,
            },
            last_turn_at: Utc::now(),
            title: None,
            messages,
            last_error: None,
            path: PathBuf::from("/tmp/session.jsonl"),
        };
        app.restore_session(&loaded);
        assert!(app.context.is_none());
        let mut info = SessionInfo::default();
        info.model.id = "m".into();
        info.model.context_limit = Some(20_000);
        app.on_event_with_parent(Evt::SessionStart(Box::new(info)), None);
        let context = app
            .context
            .context("context estimate should appear after SessionStart")?;
        assert_eq!(context.used_tokens, expected);
        assert_eq!(context.limit_tokens, 20_000);
        Ok(())
    }

    #[test]
    fn restored_session_shows_prompts_and_tool_calls_without_stale_error() {
        let mut app = test_app();
        let call = ante_llm::types::ToolUse::new(
            "call-restore",
            "Bash",
            serde_json::json!({"command": "git status"}),
        );
        let messages = vec![
            Message::user_text("show my prompt".into()),
            Message::new(
                Role::Model,
                ante_llm::types::Content::Parts(vec![ante_llm::types::ContentPart::ToolUse(call)]),
            ),
            Message::user(ante_llm::types::Content::Parts(vec![
                ante_llm::types::ContentPart::ToolResult(ante_llm::types::ToolResult::ok(
                    "call-restore".into(),
                    ante_llm::types::Content::text("tool output".into()),
                )),
            ])),
        ];
        let loaded = session_store::LoadedSession {
            meta: session_store::SessionMeta {
                id: Id::ses(),
                created_at: Utc::now(),
                cwd: PathBuf::from("/tmp/kmet"),
                git_branch: None,
                provider: "openai".into(),
                model: "m".into(),
                effort: None,
                title: None,
            },
            last_turn_at: Utc::now(),
            title: None,
            messages,
            last_error: None,
            path: PathBuf::from("/tmp/session.jsonl"),
        };
        app.restore_session(&loaded);
        assert!(
            app.entries.iter().any(
                |entry| matches!(&entry.kind, EntryKind::User(text) if text == "show my prompt")
            )
        );
        assert!(app.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Tool(tool)
                if tool.id == "call-restore"
                    && tool.command == "git status"
                    && tool.output == "tool output"
        )));
        assert!(!app.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Error(text) if text.contains("Stopped after")
        )));
    }

    #[test]
    fn session_restore_keeps_estimate_when_resumed_model_differs_from_settings() -> Result<()> {
        let settings = Settings {
            model: "configured".into(),
            context_limit: 10_000,
            ..Settings::default()
        };
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        let messages = vec![Message::user_text("y".repeat(3_000))];
        let expected = u32::try_from(freehand::estimate_messages_tokens(&messages))?;
        let loaded = session_store::LoadedSession {
            meta: session_store::SessionMeta {
                id: Id::ses(),
                created_at: Utc::now(),
                cwd: PathBuf::from("/tmp/kmet"),
                git_branch: None,
                provider: "openai".into(),
                model: "restored-model".into(),
                effort: Some(Effort::High),
                title: None,
            },
            last_turn_at: Utc::now(),
            title: None,
            messages,
            last_error: None,
            path: PathBuf::from("/tmp/session.jsonl"),
        };
        app.restore_session(&loaded);
        assert_eq!(app.model_id, "restored-model");
        assert_eq!(app.effort(), Some(Effort::High));
        let mut info = SessionInfo::default();
        info.model.id = "restored-model".into();
        info.model.effort = Some(Effort::High);
        info.model.context_limit = Some(30_000);
        app.on_event_with_parent(Evt::SessionStart(Box::new(info)), None);
        assert_eq!(app.model_id, "restored-model");
        let context = app
            .context
            .context("context estimate should survive the model change")?;
        assert_eq!(context.used_tokens, expected);
        assert_eq!(context.limit_tokens, 30_000);
        Ok(())
    }

    #[test]
    fn context_usage_direction_switches_between_used_and_remaining_percent() -> Result<()> {
        let mut settings = Settings::default();
        let mut used_app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        used_app.context = Some(ContextWindow {
            used_tokens: 25_000,
            limit_tokens: 100_000,
        });
        assert_eq!(used_app.context_percent(), 25);

        settings.context_usage_direction = "remaining".into();
        let mut remaining_app =
            App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        assert_eq!(remaining_app.context_percent(), 100);
        remaining_app.context = Some(ContextWindow {
            used_tokens: 25_000,
            limit_tokens: 100_000,
        });
        assert_eq!(remaining_app.context_percent(), 75);

        let mut terminal = Terminal::new(TestBackend::new(120, 12))?;
        let rendered = render_buffer_text(&mut terminal, &mut remaining_app)?;
        assert!(rendered.contains("75% ctx"));
        assert!(!rendered.contains("25% ctx"));

        settings.context_usage_direction = "sideways".into();
        let invalid = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        assert!(invalid.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Error(text)
                if text.contains("Context usage direction configuration")
                    && text.contains("sideways")
        )));
        Ok(())
    }

    #[test]
    fn status_line_shows_effort_after_model_name() -> Result<()> {
        let backend = TestBackend::new(120, 12);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.model_id = "test-model".into();
        app.provider_id = "openai-compatible".into();
        app.project_name = "kmet".into();
        app.branch = "master".into();
        app.base_request.effort = Some(Effort::High);
        app.state = RunState::Idle;

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let text = buffer_text(terminal.backend().buffer());
        let model_pos = text
            .find("test-model (high) · openai-compatible")
            .unwrap_or(usize::MAX);
        assert_ne!(model_pos, usize::MAX);
        Ok(())
    }

    #[test]
    fn busy_action_line_blinks_and_uses_theme_accent() -> Result<()> {
        let symbols = Symbols::unicode("❯".into());
        assert_eq!(
            ui::components::action_line::symbol_for_elapsed(&symbols, Duration::from_millis(0)),
            "◇"
        );
        assert_eq!(
            ui::components::action_line::symbol_for_elapsed(&symbols, Duration::from_millis(500)),
            "◆"
        );
        assert_eq!(
            ui::components::action_line::symbol_for_elapsed(&symbols, Duration::from_millis(1000)),
            "◇"
        );

        let backend = TestBackend::new(120, 12);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.state = RunState::Thinking;
        app.turn_started = Instant::now().checked_sub(Duration::from_secs(3));

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let action_row: String = (0..120).map(|x| buffer[(x, 7)].symbol()).collect();
        assert!(action_row.contains("Thinking (esc / ctrl-c to interrupt · 3s)"));
        let symbol_cell = &buffer[(3, 7)];
        assert!(matches!(symbol_cell.symbol(), "◇" | "◆"));
        assert_eq!(symbol_cell.fg, Theme::dark().palette.accent);
        let label_cell = &buffer[(5, 7)];
        assert_eq!(label_cell.symbol(), "T");
        assert_eq!(label_cell.fg, Theme::dark().palette.accent);
        let hint_x = 3 + "◇ Thinking ".chars().count();
        let hint_cell = &buffer[(u16::try_from(hint_x).unwrap_or(0), 7)];
        assert_eq!(hint_cell.symbol(), "(");
        assert_eq!(hint_cell.fg, Theme::dark().palette.muted);
        Ok(())
    }

    #[test]
    fn queued_action_line_uses_info_color() -> Result<()> {
        let backend = TestBackend::new(120, 12);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.set_input("first turn".into());
        let _ = app.submit_input();
        app.set_input("second turn".into());
        let _ = app.submit_input();
        app.turn_started = Instant::now().checked_sub(Duration::from_secs(3));

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let row: Vec<&str> = (0..120).map(|x| buffer[(x, 7)].symbol()).collect();
        let text = row.join("");
        let Some(queue_pos) = text.find("1 queued") else {
            anyhow::bail!("queue label missing: {text}");
        };
        let queue_x = u16::try_from(text[..queue_pos].chars().count())?;
        assert_eq!(buffer[(queue_x, 7)].fg, Theme::dark().palette.info);
        assert_eq!(buffer[(queue_x, 7)].symbol(), "1");

        let Some(action_pos) = text.find("Thinking") else {
            anyhow::bail!("action label missing: {text}");
        };
        let action_x = u16::try_from(text[..action_pos].chars().count())?;
        assert_eq!(buffer[(action_x, 7)].fg, Theme::dark().palette.accent);
        Ok(())
    }

    #[test]
    fn all_run_states_have_distinct_symbols() {
        let styles = ui::styles::Styles::new(Theme::dark().palette);
        let symbols = Symbols::unicode("❯".into());
        let mut markers = Vec::new();
        for state in [
            RunState::Idle,
            RunState::Thinking,
            RunState::ExecutingTool,
            RunState::WaitingForTool,
            RunState::Completed,
            RunState::Failed,
            RunState::Interrupted,
        ] {
            let marker = match state {
                RunState::Idle => (symbols.idle, None),
                RunState::Thinking | RunState::ExecutingTool | RunState::WaitingForTool => {
                    (symbols.active, Some(state))
                }
                RunState::Completed => (symbols.success, Some(state)),
                RunState::Failed => (symbols.failure, Some(state)),
                RunState::Interrupted => (symbols.interrupted, Some(state)),
            };
            markers.push(marker);
        }
        assert_eq!(markers.len(), 7);
        assert!(styles.prompt_prefix().fg.is_some());
    }

    #[test]
    fn mid_turn_error_keeps_the_run_busy() {
        let mut app = test_app();
        app.state = RunState::Thinking;
        app.on_event(Evt::Error("bad transcript edit".into()));
        assert!(app.is_busy());
        assert_eq!(app.state, RunState::Thinking);
        let action = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(action, Action::Send(op) if matches!(*op, Op::Interrupt)));
    }

    #[test]
    fn long_multiline_draft_scrolls_to_keep_cursor_visible() -> Result<()> {
        let backend = TestBackend::new(60, 12);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.input = (0..10)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.cursor = app.input.len();

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let text = buffer_text(buffer);
        assert!(!text.contains("line 0"));
        assert!(text.contains("line 9"));
        Ok(())
    }

    #[test]
    fn wrapped_prompt_scrolls_to_keep_cursor_visible() -> Result<()> {
        let backend = TestBackend::new(40, 14);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.input = format!("START {} END", "word ".repeat(40));
        app.cursor = app.input.len();

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("END"));
        assert!(!text.contains("START"));

        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("START"));
        Ok(())
    }

    #[test]
    fn invalid_theme_config_shows_startup_error() {
        let settings = Settings {
            theme: settings::ThemeSettings {
                preset: "typo".into(),
                ..settings::ThemeSettings::default()
            },
            ..Settings::default()
        };
        let app = App::new(
            Path::new("/tmp/project"),
            &settings,
            SessionRequest::default(),
        );
        assert!(app.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Error(text) if text.contains("unknown theme preset")
        )));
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
        app.input = "hi".into();
        app.cursor = app.input.len();

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let cell = &buffer[(3, 9)];
        assert_eq!(cell.symbol(), "λ");
        assert_eq!(cell.fg, Theme::dark().palette.accent);
        assert_eq!(cell.bg, Theme::dark().palette.prompt_background);
        assert_eq!(buffer[(0, 8)].symbol(), "─");
        assert_eq!(buffer[(0, 10)].symbol(), "─");
        Ok(())
    }

    #[test]
    fn display_uses_theme_background_and_prompt_highlight() -> Result<()> {
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.input = "hello".into();
        app.cursor = app.input.len();
        let _ = app.submit_input();
        for theme in [Theme::dark(), Theme::midnight(), Theme::light()] {
            let expected_background = theme.palette.background;
            let expected_prompt = theme.palette.prompt_background;
            app.themes = vec![theme];
            app.theme_index = 0;
            terminal.draw(|frame| ui::draw(frame, &mut app))?;
            let buffer = terminal.backend().buffer();
            assert!(
                buffer
                    .content
                    .iter()
                    .any(|cell| cell.bg == expected_background)
            );
            assert!(buffer.content.iter().any(|cell| cell.bg == expected_prompt));
        }
        Ok(())
    }

    #[test]
    fn assistant_markdown_renders_lists_inline_code_and_code_blocks() -> Result<()> {
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.push_entry(EntryKind::Assistant(
            "Fixed.\n\n- item with `code`\n\n```rust\nlet x = 1;\n```".into(),
        ));

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("● Fixed."));
        assert!(text.contains("• item with code"));
        assert!(text.contains("let x = 1;"));
        Ok(())
    }

    #[test]
    fn assistant_markdown_renders_rich_output_and_preserves_raw_text() -> Result<()> {
        let backend = TestBackend::new(100, 36);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        let raw = "# Result\n\nA **bold** and *italic* word with `inline`.\n\n| Name | Value |\n| --- | --- |\n| Alpha | beta |\n\n```rust\nlet x = 1;\n```";
        app.push_entry(EntryKind::Assistant(raw.into()));

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("● Result"));
        assert!(text.contains("A bold and italic word with inline."));
        assert!(text.contains("Name"));
        assert!(text.contains("Alpha"));
        assert!(text.contains("┌"));
        assert!(text.contains("│ Name"));
        assert!(text.contains("let x = 1;"));
        assert!(!text.contains("# Result"));
        assert!(!text.contains("**bold**"));
        assert!(!text.contains("`inline`"));
        assert!(matches!(
            &app.entries[0].kind,
            EntryKind::Assistant(text) if text == raw
        ));

        app.input = "/copy".into();
        app.cursor = app.input.len();
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::Copy(text) if text == raw));
        Ok(())
    }

    #[test]
    fn assistant_markdown_height_and_scroll_match_rendered_lines() -> Result<()> {
        let small = "# Title\n\n**short** paragraph";
        let backend = TestBackend::new(60, 14);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.push_entry(EntryKind::Assistant(small.into()));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let width = app.conversation_area.width;
        let rendered = ui::components::message::assistant_text(
            small,
            width,
            &app.symbols,
            crate::ui::styles::Styles::new(app.theme().palette),
            false,
        );
        let expected_height = rendered.lines.len().max(1);
        let bound = app.entry_bounds[0];
        assert_eq!(usize::from(bound.2 - bound.1), expected_height);
        assert_eq!(
            app.max_scroll,
            expected_height.saturating_sub(usize::from(app.conversation_area.height))
        );

        let long = (0..12)
            .map(|index| format!("- **item {index}** with enough text to wrap across several rows"))
            .collect::<Vec<_>>()
            .join("\n");
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.push_entry(EntryKind::Assistant(long.clone()));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let width = app.conversation_area.width;
        let rendered = ui::components::message::assistant_text(
            &long,
            width,
            &app.symbols,
            crate::ui::styles::Styles::new(app.theme().palette),
            false,
        );
        let expected_height = rendered.lines.len().max(1);
        assert!(expected_height > usize::from(app.conversation_area.height));
        assert_eq!(
            app.max_scroll,
            expected_height.saturating_sub(usize::from(app.conversation_area.height))
        );
        assert_eq!(app.scroll, app.max_scroll);
        Ok(())
    }

    #[test]
    fn thinking_summary_is_collapsible_with_ctrl_o() -> Result<()> {
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.push_entry(EntryKind::Thinking {
            text: "step one\nstep two".into(),
            duration: Some(Duration::from_millis(8500)),
        });

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let collapsed = buffer_text(terminal.backend().buffer());
        assert!(collapsed.contains("✻ Thought for 8.5s (ctrl+o expand)"));
        assert!(!collapsed.contains("step one"));

        let action = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(matches!(action, Action::None));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let expanded = buffer_text(terminal.backend().buffer());
        assert!(expanded.contains("✻ Thought for 8.5s (ctrl+o collapse)"));
        assert!(expanded.contains("step one"));
        Ok(())
    }

    #[test]
    fn assistant_symbol_is_white_and_dimmed_while_streaming() -> Result<()> {
        let backend = TestBackend::new(60, 10);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.on_event(Evt::UserInput("task".into()));
        app.on_event(Evt::MessageDelta("Hello".into()));

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let Some(cell) = (0..buffer.area.height)
            .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
            .map(|(x, y)| &buffer[(x, y)])
            .find(|cell| cell.symbol() == "●")
        else {
            anyhow::bail!("assistant symbol missing");
        };
        assert_eq!(cell.fg, Theme::dark().palette.text);
        assert!(cell.modifier.contains(ratatui::style::Modifier::DIM));

        app.on_event(Evt::AgentMessage("Hello".into()));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let Some(cell) = (0..buffer.area.height)
            .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
            .map(|(x, y)| &buffer[(x, y)])
            .find(|cell| cell.symbol() == "●")
        else {
            anyhow::bail!("assistant symbol missing");
        };
        assert_eq!(cell.fg, Theme::dark().palette.text);
        assert!(!cell.modifier.contains(ratatui::style::Modifier::DIM));
        Ok(())
    }

    #[test]
    fn empty_assistant_bullets_are_not_rendered() -> Result<()> {
        let backend = TestBackend::new(60, 10);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.on_event(Evt::MessageDelta("\n".into()));
        app.on_event(Evt::ThinkingDelta("thinking".into()));
        app.on_event(Evt::AgentMessage("\n".into()));

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let text = buffer_text(terminal.backend().buffer());
        assert!(!text.contains("●"));
        assert!(
            app.entries
                .iter()
                .all(|entry| !matches!(entry.kind, EntryKind::Assistant(_)))
        );
        Ok(())
    }

    #[test]
    fn thinking_is_folded_to_one_row_per_turn() {
        let mut app = test_app();
        app.on_event(Evt::ThinkingDelta("step one".into()));
        app.on_event(Evt::MessageDelta("answer".into()));
        app.on_event(Evt::ThinkingDelta("step two".into()));
        app.on_event(Evt::AgentMessage("done".into()));
        app.on_event(Evt::TurnEnd {
            turn_id: ante_protocol_shape::Id::op(),
            status: TurnEndStatus::Completed,
            steps: 2,
        });

        let thinking: Vec<&EntryKind> = app
            .entries
            .iter()
            .map(|entry| &entry.kind)
            .filter(|kind| matches!(kind, EntryKind::Thinking { .. }))
            .collect();
        assert_eq!(thinking.len(), 1);
        assert!(matches!(
            thinking[0],
            EntryKind::Thinking { text, duration: Some(_) } if text.contains("step one") && text.contains("step two")
        ));
    }

    #[test]
    fn whitespace_only_assistant_response_is_removed() {
        let mut app = test_app();
        app.on_event(Evt::MessageDelta("   ".into()));
        app.on_event(Evt::AgentMessage("   ".into()));
        assert!(
            app.entries
                .iter()
                .all(|entry| !matches!(entry.kind, EntryKind::Assistant(_)))
        );
    }

    #[test]
    fn focus_output_mode_groups_tool_calls_and_ctrl_o_shows_full_output() -> Result<()> {
        let settings = Settings {
            output_mode: "focus".into(),
            ..Settings::default()
        };
        let mut app = App::new(
            Path::new("/tmp/project"),
            &settings,
            SessionRequest::default(),
        );
        for n in 1..=3 {
            app.push_entry(EntryKind::Tool(ToolEntry {
                id: format!("t{n}"),
                name: "Bash".into(),
                command: format!("sleep 5s && echo \"{n} done\""),
                output: format!("{n} done"),
                status: ToolStatus::Completed,
                duration: Some(Duration::from_secs(5)),
                started: None,
                expanded: None,
            }));
        }

        let mut terminal = Terminal::new(TestBackend::new(100, 20))?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let focused = buffer_text(terminal.backend().buffer());
        assert!(focused.contains("● Bash: 3 calls · 15.0s"));
        assert!(focused.contains("… ctrl+o for full"));
        assert!(!focused.contains("1 done"));
        assert!(focused.contains("$ sleep 5s && echo \"3 done\""));

        // Ctrl+O switches from focus to full output.
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let full = buffer_text(terminal.backend().buffer());
        assert!(full.contains("1 done"));
        assert!(full.contains("3 done"));
        assert!(!full.contains("3 calls"));

        // Ctrl+O again returns to the configured focus mode.
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let focused_again = buffer_text(terminal.backend().buffer());
        assert!(focused_again.contains("● Bash: 3 calls · 15.0s"));
        Ok(())
    }

    #[test]
    fn focus_output_mode_keeps_layout_height_stable_while_tool_runs_and_completes() -> Result<()> {
        let settings = Settings {
            output_mode: "focus".into(),
            ..Settings::default()
        };
        let mut app = App::new(
            Path::new("/tmp/project"),
            &settings,
            SessionRequest::default(),
        );
        for n in 0..6 {
            app.push_entry(EntryKind::Info(format!("separator {n}")));
            app.push_entry(EntryKind::Tool(ToolEntry {
                id: format!("done-{n}"),
                name: "Bash".into(),
                command: "echo done".into(),
                output: "done".into(),
                status: ToolStatus::Completed,
                duration: Some(Duration::from_secs(1)),
                started: None,
                expanded: None,
            }));
        }
        app.push_entry(EntryKind::Tool(ToolEntry {
            id: "run".into(),
            name: "Bash".into(),
            command: "sleep 1".into(),
            output: String::new(),
            status: ToolStatus::Running,
            duration: None,
            started: Some(Instant::now()),
            expanded: None,
        }));

        let mut terminal = Terminal::new(TestBackend::new(100, 12))?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let running_max_scroll = app.max_scroll;
        let running_scroll = app.scroll;
        assert!(running_max_scroll > 0);

        for entry in &mut app.entries {
            if let EntryKind::Tool(tool) = &mut entry.kind
                && tool.id == "run"
            {
                tool.status = ToolStatus::Completed;
                tool.duration = Some(Duration::from_millis(500));
                tool.started = None;
                tool.output = "done".into();
            }
        }
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        assert_eq!(app.max_scroll, running_max_scroll);
        assert_eq!(app.scroll, running_scroll);
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("$ sleep 1"));
        Ok(())
    }

    #[test]
    fn mcp_tool_output_honors_standard_focus_and_full_folding() -> Result<()> {
        let mut app = test_app();
        let output = (0..10)
            .map(|index| format!("mcp line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        for id in ["mcp-1", "mcp-2"] {
            app.push_entry(EntryKind::Tool(ToolEntry {
                id: id.into(),
                name: "Search graph".into(),
                command: "{\"query\":\"find symbols\"}".into(),
                output: output.clone(),
                status: ToolStatus::Completed,
                duration: Some(Duration::from_secs(2)),
                started: None,
                expanded: None,
            }));
        }
        let mut terminal = Terminal::new(TestBackend::new(120, 30))?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let standard = buffer_text(terminal.backend().buffer());
        assert!(standard.contains("Search graph"));
        assert!(standard.contains("mcp line 0"));
        assert!(standard.contains("+6 lines · ctrl+o for full"));
        assert!(!standard.contains("mcp line 9"));

        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let full = buffer_text(terminal.backend().buffer());
        assert!(full.contains("mcp line 9"));
        assert!(full.contains("ctrl+o collapse"));

        let focus_settings = Settings {
            output_mode: "focus".into(),
            ..Settings::default()
        };
        let mut focus_app = App::new(
            Path::new("/tmp/project"),
            &focus_settings,
            SessionRequest::default(),
        );
        for id in ["mcp-1", "mcp-2"] {
            focus_app.push_entry(EntryKind::Tool(ToolEntry {
                id: id.into(),
                name: "Search graph".into(),
                command: "{\"query\":\"find symbols\"}".into(),
                output: output.clone(),
                status: ToolStatus::Completed,
                duration: Some(Duration::from_secs(2)),
                started: None,
                expanded: None,
            }));
        }
        let mut focus_terminal = Terminal::new(TestBackend::new(120, 20))?;
        focus_terminal.draw(|frame| ui::draw(frame, &mut focus_app))?;
        let focused = buffer_text(focus_terminal.backend().buffer());
        assert!(focused.contains("● Search graph: 2 calls · 4.0s"));
        assert!(focused.contains("… ctrl+o for full"));
        assert!(!focused.contains("mcp line 0"));
        assert!(!focused.contains("mcp line 9"));
        Ok(())
    }

    #[test]
    fn focus_output_mode_shows_running_command_status() -> Result<()> {
        let settings = Settings {
            output_mode: "focus".into(),
            ..Settings::default()
        };
        let mut app = App::new(
            Path::new("/tmp/project"),
            &settings,
            SessionRequest::default(),
        );
        for n in 1..=2 {
            app.push_entry(EntryKind::Tool(ToolEntry {
                id: format!("t{n}"),
                name: "Bash".into(),
                command: format!("sleep 5s && echo \"{n} done\""),
                output: format!("{n} done"),
                status: ToolStatus::Completed,
                duration: Some(Duration::from_secs(5)),
                started: None,
                expanded: None,
            }));
        }
        let running_started = Instant::now()
            .checked_sub(Duration::from_secs(7))
            .context("running tool start time")?;
        app.push_entry(EntryKind::Tool(ToolEntry {
            id: "t3".into(),
            name: "Bash".into(),
            command: "sleep 5s && echo \"3 done\"".into(),
            output: String::new(),
            status: ToolStatus::Running,
            duration: None,
            started: Some(running_started),
            expanded: None,
        }));

        let mut terminal = Terminal::new(TestBackend::new(100, 20))?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let rendered = buffer_text(terminal.backend().buffer());
        // The folded total stays at completed time until the running call ends.
        assert!(rendered.contains("● Bash: 3 calls · 10."));
        assert!(!rendered.contains("· 17."));
        assert!(rendered.contains("· running 7."));
        assert!(rendered.contains("└─ $ sleep 5s && echo \"3 done\""));
        assert!(rendered.contains("… ctrl+o for full"));

        for entry in &mut app.entries {
            if let EntryKind::Tool(tool) = &mut entry.kind
                && tool.id == "t3"
            {
                tool.status = ToolStatus::Completed;
                tool.duration = Some(Duration::from_secs(7));
                tool.started = None;
            }
        }
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let completed = buffer_text(terminal.backend().buffer());
        assert!(completed.contains("● Bash: 3 calls · 17."));
        assert!(!completed.contains("· running "));
        Ok(())
    }

    #[test]
    fn full_output_mode_setting_starts_expanded_and_invalid_mode_reports_error() -> Result<()> {
        let mut settings = Settings {
            output_mode: "full".into(),
            ..Settings::default()
        };
        let mut app = App::new(
            Path::new("/tmp/project"),
            &settings,
            SessionRequest::default(),
        );
        let output = (0..10)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.push_entry(EntryKind::Tool(ToolEntry {
            id: "t1".into(),
            name: "Bash".into(),
            command: "cd /tmp".into(),
            output,
            status: ToolStatus::Completed,
            duration: Some(Duration::from_secs(1)),
            started: None,
            expanded: None,
        }));
        let mut terminal = Terminal::new(TestBackend::new(100, 20))?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let expanded = buffer_text(terminal.backend().buffer());
        assert!(expanded.contains("line 9"));
        assert!(!expanded.contains("3 calls"));

        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let collapsed = buffer_text(terminal.backend().buffer());
        assert!(!collapsed.contains("line 9"));
        assert!(collapsed.contains("+6 lines · ctrl+o for full"));

        settings.output_mode = "sideways".into();
        let invalid = App::new(
            Path::new("/tmp/project"),
            &settings,
            SessionRequest::default(),
        );
        assert!(invalid.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Error(text)
                if text.contains("Output mode configuration") && text.contains("sideways")
        )));
        Ok(())
    }

    #[test]
    fn tool_execution_uses_tree_preview_and_expands_individually() -> Result<()> {
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        let output = (0..10)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.push_entry(EntryKind::Tool(ToolEntry {
            id: "t1".into(),
            name: "Bash".into(),
            command: "cd /tmp && echo hi".into(),
            output,
            status: ToolStatus::Completed,
            duration: Some(Duration::from_millis(58400)),
            started: None,
            expanded: None,
        }));
        app.push_entry(EntryKind::Tool(ToolEntry {
            id: "t2".into(),
            name: "Bash".into(),
            command: "echo first\necho second".into(),
            output: "second output".into(),
            status: ToolStatus::Completed,
            duration: Some(Duration::from_millis(1200)),
            started: None,
            expanded: None,
        }));

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let collapsed = buffer_text(terminal.backend().buffer());
        assert!(collapsed.contains("● Bash: cd /tmp && echo hi · 58.4s"));
        assert!(collapsed.contains("  └─ $ cd /tmp && echo hi"));
        assert!(collapsed.contains("  └─ line 0"));
        assert!(collapsed.contains("     line 1"));
        assert!(collapsed.contains("… +6 lines · ctrl+o for full"));
        assert!(!collapsed.contains("line 9"));
        assert!(collapsed.contains("● Bash: echo first · 1.2s"));
        assert!(collapsed.contains("  └─ $ echo first …"));
        assert!(!collapsed.contains("echo second"));
        assert!(collapsed.contains("  └─ second output"));

        // Click on the first tool call to expand only it.
        let &(_, first_top, _) = app
            .entry_bounds
            .iter()
            .find(|&&(index, _, _)| index == 0)
            .ok_or_else(|| anyhow::anyhow!("missing first tool bounds"))?;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: app.conversation_area.x,
            row: first_top,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: app.conversation_area.x,
            row: first_top,
            modifiers: KeyModifiers::NONE,
        });
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let one_expanded = buffer_text(terminal.backend().buffer());
        assert!(one_expanded.contains("line 9"));
        assert!(one_expanded.contains("ctrl+o collapse"));
        assert!(!one_expanded.contains("echo second"));
        assert!(one_expanded.contains("  └─ $ echo first …"));

        // Global Ctrl+O expands all and resets per-tool overrides.
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let all_expanded = buffer_text(terminal.backend().buffer());
        assert!(all_expanded.contains("line 9"));
        assert!(all_expanded.contains("  └─ $ echo first"));
        assert!(all_expanded.contains("     echo second"));
        assert!(all_expanded.contains("second output"));
        Ok(())
    }

    #[test]
    fn large_session_scroll_reuses_and_invalidates_cached_entry_heights() -> Result<()> {
        let backend = TestBackend::new(60, 12);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        for index in 0..200 {
            app.push_entry(EntryKind::Info(format!(
                "entry {index} {}",
                "word ".repeat(12)
            )));
        }
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        assert_eq!(app.entry_heights.len(), app.entries.len());
        assert_eq!(
            app.entry_heights
                .iter()
                .filter(|slot| slot.is_some())
                .count(),
            app.entries.len() - 1
        );
        assert!(app.entry_heights.last().is_some_and(Option::is_none));
        let height_50 = app.entry_heights[50]
            .map(|slot| slot.3)
            .context("entry 50 height cached")?;
        let max_scroll = app.max_scroll;
        assert!(max_scroll > 0);

        app.follow_tail = false;
        app.scroll = 0;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        assert_eq!(app.max_scroll, max_scroll);
        assert_eq!(app.entry_heights[50].map(|slot| slot.3), Some(height_50));

        if let EntryKind::Info(text) = &mut app.entries[50].kind {
            *text = format!("entry 50 {}", "word ".repeat(200));
        }
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let expanded_height = app.entry_heights[50]
            .map(|slot| slot.3)
            .context("entry 50 height recached")?;
        assert!(expanded_height > height_50);
        assert!(app.max_scroll > max_scroll);

        let mut narrower = Terminal::new(TestBackend::new(30, 12))?;
        narrower.draw(|frame| ui::draw(frame, &mut app))?;
        assert_eq!(
            app.entry_heights[50].map(|slot| slot.0),
            Some(app.conversation_area.width)
        );
        assert!(
            app.entry_heights[50]
                .map(|slot| slot.3)
                .is_some_and(|height| height > expanded_height)
        );
        Ok(())
    }

    #[test]
    fn mouse_scroll_scrolls_main_section_not_user_input() -> Result<()> {
        let backend = TestBackend::new(80, 14);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.history.seed(["previous prompt".to_string()]);
        app.input = "first line\nsecond line".into();
        app.cursor = app.input.len();
        for index in 0..20 {
            app.push_entry(EntryKind::Info(format!("entry {index}")));
        }

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let initial_scroll = app.scroll;
        assert!(app.max_scroll > 0);
        assert!(app.follow_tail);

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 12,
            modifiers: KeyModifiers::NONE,
        });
        assert!(!app.follow_tail);
        assert_eq!(
            app.scroll,
            initial_scroll.saturating_sub(App::MOUSE_SCROLL_LINES)
        );
        assert_eq!(app.input, "first line\nsecond line");
        assert_eq!(app.cursor, app.input.len());

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 10,
            row: 12,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.follow_tail);
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        assert_eq!(app.scroll, app.max_scroll);
        assert_eq!(app.input, "first line\nsecond line");
        assert_eq!(app.cursor, app.input.len());
        Ok(())
    }

    #[test]
    fn main_area_supports_mouse_selection_and_copy() -> Result<()> {
        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        app.push_entry(EntryKind::User("hello world".into()));
        app.push_entry(EntryKind::Assistant("second line".into()));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;

        let rendered = buffer_text(terminal.backend().buffer());
        let row_index = rendered
            .lines()
            .position(|line| line.contains("hello world"))
            .ok_or_else(|| anyhow::anyhow!("user line missing"))?;
        let line = rendered
            .lines()
            .nth(row_index)
            .ok_or_else(|| anyhow::anyhow!("user line text missing"))?;
        let byte = line
            .find("hello")
            .ok_or_else(|| anyhow::anyhow!("hello text missing"))?;
        let x = u16::try_from(line[..byte].chars().count())?;
        let y = u16::try_from(row_index)?;

        let _ = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
        let _ = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: x + 4,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
        let action = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: x + 4,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(matches!(action, Action::CopySelection(text) if text == "hello"));

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(x, y)].bg, Theme::dark().palette.accent);
        assert_eq!(buffer[(x, y)].fg, Theme::dark().palette.background);
        assert_eq!(buffer[(x + 4, y)].bg, Theme::dark().palette.accent);
        assert_ne!(buffer[(x + 5, y)].bg, Theme::dark().palette.accent);

        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.selection.is_none());
        Ok(())
    }

    #[test]
    fn mouse_selection_copies_assistant_markdown_source() -> Result<()> {
        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        let raw = "**bold** and `code`";
        app.push_entry(EntryKind::Assistant(raw.into()));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;

        let rendered = buffer_text(terminal.backend().buffer());
        let row = rendered
            .lines()
            .position(|line| line.contains("bold and code"))
            .ok_or_else(|| anyhow::anyhow!("assistant line missing"))?;
        let line = rendered
            .lines()
            .nth(row)
            .ok_or_else(|| anyhow::anyhow!("assistant line text missing"))?;
        let pick = |needle: &str| -> Result<u16> {
            let byte = line
                .find(needle)
                .ok_or_else(|| anyhow::anyhow!("missing rendered text: {needle}"))?;
            Ok(u16::try_from(line[..byte].chars().count())?)
        };
        let select = |app: &mut App, start: u16, end: u16| -> Action {
            let _ = app.handle_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: start,
                row: u16::try_from(row).unwrap_or_default(),
                modifiers: KeyModifiers::NONE,
            });
            let _ = app.handle_mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: end,
                row: u16::try_from(row).unwrap_or_default(),
                modifiers: KeyModifiers::NONE,
            });
            app.handle_mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: end,
                row: u16::try_from(row).unwrap_or_default(),
                modifiers: KeyModifiers::NONE,
            })
        };

        let bold = pick("bold")?;
        let action = select(&mut app, bold, bold + 3);
        assert!(matches!(action, Action::CopySelection(text) if text == "**bold**"));

        let code = pick("code")?;
        let action = select(&mut app, code, code + 3);
        assert!(matches!(action, Action::CopySelection(text) if text == "`code`"));
        let action = select(&mut app, bold + 2, bold + 1);
        assert!(matches!(action, Action::CopySelection(text) if text == "ol"));
        assert_eq!(app.entries.len(), 1);
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn prompt_completion_requests_scls_and_applies_items() -> Result<()> {
        let mut app = test_app();
        app.completion_settings.enabled = true;
        app.push_entry(EntryKind::Assistant(
            "See `src/main.rs` and `src/other.rs`.".into(),
        ));
        app.set_input("open src/old then review".into());
        app.cursor = "open src/".len();

        let action = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let Action::RequestCompletion(request) = action else {
            bail!(
                "expected a completion request, got {:?}",
                matches!(action, Action::None)
            );
        };
        assert_eq!(request.text, "open src/old then review");
        assert_eq!(request.cursor, "open src/".len());
        assert_eq!(request.token, 5..12);
        assert!(request.context.contains("src/main.rs"));

        app.apply_completion_result(completion::CompletionResponse {
            id: request.id,
            result: Ok(vec![
                completion::CompletionItem {
                    label: "src/main.rs".into(),
                    detail: None,
                    insert_text: "src/main.rs".into(),
                    replace: request.token.clone(),
                },
                completion::CompletionItem {
                    label: "src/other.rs".into(),
                    detail: None,
                    insert_text: "src/other.rs".into(),
                    replace: request.token.clone(),
                },
            ]),
        });
        assert!(matches!(app.widget, Some(InteractiveWidget::Picker(_))));
        let mut terminal = Terminal::new(TestBackend::new(80, 20))?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(!rendered.contains("Complete prompt"));
        assert!(!rendered.contains("Filter:"));
        assert!(rendered.contains("src/main.rs"));
        assert!(rendered.contains("src/other.rs"));
        let completion_lines: Vec<_> = rendered
            .lines()
            .filter(|line| {
                (line.contains("src/main.rs") || line.contains("src/other.rs"))
                    && !line.contains("See")
            })
            .collect();
        assert_eq!(completion_lines.len(), 2);
        let text_col = completion_lines[0]
            .find("src/")
            .map(|byte| completion_lines[0][..byte].chars().count())
            .context("first completion column")?;
        let second_col = completion_lines[1]
            .find("src/")
            .map(|byte| completion_lines[1][..byte].chars().count());
        assert_eq!(second_col, Some(text_col));
        assert_eq!(
            completion_lines[0].trim_start(),
            completion_lines[0].trim_start()
        );
        assert!(completion_lines[0].contains('│'));
        assert_eq!(
            completion_lines[0]
                .find("src/")
                .map(|byte| completion_lines[0][..byte].chars().count()),
            Some(text_col)
        );
        assert_eq!(
            completion_lines[1]
                .find("src/")
                .map(|byte| completion_lines[1][..byte].chars().count()),
            Some(text_col)
        );
        let prompt_row = rendered
            .lines()
            .position(|line| line.contains("open src/old"))
            .context("prompt row")?;
        let menu_row = rendered
            .lines()
            .position(|line| line.contains("src/main.rs") && !line.contains("See"))
            .context("menu row")?;
        assert!(menu_row < prompt_row);
        let bottom_border = rendered
            .lines()
            .enumerate()
            .skip(menu_row + 1)
            .find(|(_, line)| line.contains("──"))
            .map(|(row, _)| row);
        assert!(bottom_border.is_some());

        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(app.widget.is_none());
        assert_eq!(app.input, "open src/other.rs then review");
        assert_eq!(app.cursor, "open src/other.rs".len());
        Ok(())
    }

    #[test]
    fn disabled_completion_ignores_tab_without_error() {
        let mut app = test_app();
        app.set_input("abc".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(app.entries.is_empty());
    }

    #[test]
    fn completion_trigger_is_configurable_through_keybindings() {
        let mut settings = Settings::default();
        settings.completion.enabled = true;
        settings.keys.insert(
            "composer:C-x".into(),
            settings::KeyActionSpec::One("complete_prompt".into()),
        );
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        app.set_input("abc".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(matches!(action, Action::RequestCompletion(_)));
    }

    #[test]
    fn prompt_completion_matches_helix_navigation_and_reopens_after_typing() -> Result<()> {
        let mut app = test_app();
        app.completion_settings.enabled = true;
        app.set_input("ab".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let Action::RequestCompletion(request) = action else {
            bail!("expected completion request");
        };
        app.apply_completion_result(completion::CompletionResponse {
            id: request.id,
            result: Ok(vec![
                completion::CompletionItem {
                    label: "abc".into(),
                    detail: None,
                    insert_text: "abc".into(),
                    replace: request.token.clone(),
                },
                completion::CompletionItem {
                    label: "abd".into(),
                    detail: None,
                    insert_text: "abd".into(),
                    replace: request.token,
                },
            ]),
        });
        assert_eq!(app.input, "ab");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.input, "abc");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.input, "abd");
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE));
        assert_eq!(app.input, "abc");

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(app.widget.is_none());
        assert_eq!(app.input, "abcc");
        assert!(!app.skip_next_auto_completion);
        Ok(())
    }

    #[test]
    fn prompt_completion_enter_without_selection_inserts_newline() -> Result<()> {
        let mut app = test_app();
        app.completion_settings.enabled = true;
        app.set_input("ab".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let Action::RequestCompletion(request) = action else {
            bail!("expected completion request");
        };
        app.apply_completion_result(completion::CompletionResponse {
            id: request.id,
            result: Ok(vec![completion::CompletionItem {
                label: "abc".into(),
                detail: None,
                insert_text: "abc".into(),
                replace: request.token,
            }]),
        });
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(app.widget.is_none());
        assert_eq!(app.input, "ab\n");
        Ok(())
    }

    #[test]
    fn prompt_completion_context_includes_short_bash_preview() -> Result<()> {
        let mut app = test_app();
        app.completion_settings.enabled = true;
        app.completion_settings.bash_preview_bytes = 12;
        app.entries.push(Entry {
            kind: EntryKind::Tool(ToolEntry {
                id: "b1".into(),
                name: "Bash".into(),
                command: "echo hello".into(),
                output: "0123456789abcdefghijklmnopqrstuvwxyz".into(),
                status: ToolStatus::Completed,
                duration: None,
                started: None,
                expanded: None,
            }),
        });
        app.set_input("abc".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let Action::RequestCompletion(request) = action else {
            bail!("expected completion request");
        };
        assert!(request.context.contains("$ echo hello"));
        assert!(request.context.contains("..."));
        assert!(
            !request
                .context
                .contains("0123456789abcdefghijklmnopqrstuvwxyz")
        );
        Ok(())
    }

    #[test]
    fn bang_submission_runs_shell_command_modes() {
        let mut app = test_app();
        app.set_input("!printf hello".into());
        let action = app.submit_input();
        assert!(
            matches!(action, Action::Shell { command, add_to_context: true } if command == "printf hello")
        );

        let mut app = test_app();
        app.set_input("!!printf hello".into());
        let action = app.submit_input();
        assert!(
            matches!(action, Action::Shell { command, add_to_context: false } if command == "printf hello")
        );
    }

    #[tokio::test]
    async fn shell_command_returns_stdout_and_stderr() -> Result<()> {
        let output = run_shell_command(
            Path::new("/tmp"),
            "printf out; printf err >&2",
            Duration::from_secs(2),
            1024,
        )
        .await?;
        assert_eq!(output, "out\nerr");
        let failed = run_shell_command(
            Path::new("/tmp"),
            "printf failure >&2; exit 7",
            Duration::from_secs(2),
            1024,
        )
        .await?;
        assert!(failed.contains("command exited with Some(7)"));
        assert!(failed.contains("failure"));
        Ok(())
    }

    #[test]
    fn shell_context_command_is_rejected_while_busy() {
        let mut app = busy_app_with_turn();
        app.set_input("!echo hi".into());
        let action = app.submit_input();
        assert!(matches!(action, Action::None));
        assert!(matches!(
            app.entries.last(),
            Some(Entry { kind: EntryKind::Info(text) })
                if text.contains("not available while a turn is running")
        ));

        app.set_input("!!echo hi".into());
        let action = app.submit_input();
        assert!(matches!(
            action,
            Action::Shell {
                add_to_context: false,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn shell_command_reports_truncated_output() -> Result<()> {
        let output = run_shell_command(
            Path::new("/tmp"),
            "printf '%s' 0123456789abcdefghijklmnopqrstuvwxyz",
            Duration::from_secs(2),
            8,
        )
        .await?;
        assert!(output.contains("truncated"), "{output:?}");
        Ok(())
    }

    #[test]
    fn completion_preview_respects_byte_limit() {
        let text = "0123456789abcdefghijklmnopqrstuvwxyz";
        for limit in 4..=20 {
            let preview = short_completion_preview(text, limit);
            assert!(preview.len() <= limit, "{preview:?} > {limit}");
            assert!(preview.contains("..."));
        }
        let unicode = "é😀é😀é😀";
        for limit in 4..=20 {
            assert!(short_completion_preview(unicode, limit).len() <= limit);
        }
    }

    #[test]
    fn late_completion_does_not_replace_another_widget() -> Result<()> {
        let mut app = test_app();
        app.completion_settings.enabled = true;
        app.set_input("abc".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let Action::RequestCompletion(request) = action else {
            bail!("expected completion request");
        };
        app.widget = Some(InteractiveWidget::Picker(Picker::ready(
            WidgetTarget::Model,
            "Select model",
            "No models",
            Vec::new(),
        )));
        app.apply_completion_result(completion::CompletionResponse {
            id: request.id,
            result: Ok(vec![completion::CompletionItem {
                label: "abcd".into(),
                detail: None,
                insert_text: "abcd".into(),
                replace: request.token,
            }]),
        });
        assert!(matches!(
            app.widget,
            Some(InteractiveWidget::Picker(ref picker)) if picker.target == WidgetTarget::Model
        ));
        Ok(())
    }

    #[test]
    fn failed_completion_pauses_automatic_retries_until_tab() -> Result<()> {
        let mut app = test_app();
        app.completion_settings.enabled = true;
        app.set_input("abc".into());
        let action = app.request_prompt_completion(true);
        let Action::RequestCompletion(request) = action else {
            bail!("expected automatic completion request");
        };
        app.apply_completion_result(completion::CompletionResponse {
            id: request.id,
            result: Err("server missing".into()),
        });
        assert!(app.completion_auto_paused);

        let action = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let Action::RequestCompletion(request) = action else {
            bail!("expected explicit retry");
        };
        app.apply_completion_result(completion::CompletionResponse {
            id: request.id,
            result: Ok(Vec::new()),
        });
        assert!(!app.completion_auto_paused);
        Ok(())
    }

    #[test]
    fn prompt_completion_discards_stale_responses() -> Result<()> {
        let mut app = test_app();
        app.completion_settings.enabled = true;
        app.set_input("src/".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let Action::RequestCompletion(request) = action else {
            bail!("expected completion request");
        };
        app.set_input("src/other".into());
        app.apply_completion_result(completion::CompletionResponse {
            id: request.id,
            result: Ok(vec![completion::CompletionItem {
                label: "src/main.rs".into(),
                detail: None,
                insert_text: "src/main.rs".into(),
                replace: request.token,
            }]),
        });
        assert!(app.widget.is_none());
        assert_eq!(app.input, "src/other");
        Ok(())
    }

    #[test]
    fn prompt_completion_cancel_keeps_the_draft() -> Result<()> {
        let mut app = test_app();
        app.completion_settings.enabled = true;
        app.push_entry(EntryKind::User("Try résumé.".into()));
        app.set_input("r".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let Action::RequestCompletion(request) = action else {
            bail!("expected completion request");
        };
        app.apply_completion_result(completion::CompletionResponse {
            id: request.id,
            result: Ok(vec![completion::CompletionItem {
                label: "résumé".into(),
                detail: None,
                insert_text: "résumé".into(),
                replace: request.token,
            }]),
        });
        assert!(matches!(app.widget, Some(InteractiveWidget::Picker(_))));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.input, "r");
        assert!(app.widget.is_none());
        Ok(())
    }

    #[test]
    fn selection_inside_a_code_block_copies_only_the_selected_line() -> Result<()> {
        let mut terminal = Terminal::new(TestBackend::new(80, 20))?;
        let mut app = test_app();
        app.push_entry(EntryKind::Assistant(
            "```sh\necho first\necho second\n```".into(),
        ));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let (row, col) = app
            .conversation_cells
            .iter()
            .enumerate()
            .find_map(|(row, cells)| {
                cells
                    .windows(5)
                    .position(|cells| cells.concat() == "first")
                    .map(|col| (row, col))
            })
            .context("first line missing")?;
        let row = app.conversation_area.y + u16::try_from(row)?;
        let col = app.conversation_area.x + u16::try_from(col)?;
        let selection = TextSelection {
            anchor: CellPos { row, col },
            focus: CellPos { row, col: col + 4 },
            dragging: false,
        };
        assert_eq!(app.selected_conversation_text(&selection), "first");
        Ok(())
    }

    #[test]
    fn item_timers_only_tick_on_the_last_entry() -> Result<()> {
        let started = Instant::now().checked_sub(Duration::from_secs(2));
        let mut app = test_app();
        app.push_entry(EntryKind::Thinking {
            text: "first thought".into(),
            duration: None,
        });
        app.thinking_index = Some(0);
        app.thinking_started = started;
        assert!(app.live_thinking_elapsed(0).is_some());

        app.push_entry(EntryKind::Assistant("later reply".into()));
        assert!(app.live_thinking_elapsed(0).is_none());

        let app_tool = |with_trailing_entry: bool| {
            let mut app = test_app();
            app.push_entry(EntryKind::Tool(ToolEntry {
                id: "t1".into(),
                name: "Bash".into(),
                command: "sleep 10".into(),
                output: String::new(),
                status: ToolStatus::Running,
                duration: None,
                started,
                expanded: None,
            }));
            if with_trailing_entry {
                app.push_entry(EntryKind::Info("after tool".into()));
            }
            app
        };

        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend)?;
        let mut last_tool = app_tool(false);
        terminal.draw(|frame| ui::draw(frame, &mut last_tool))?;
        let last_rendered = buffer_text(terminal.backend().buffer());
        assert!(last_rendered.contains("Bash: sleep 10 · 2."));

        let mut stale_tool = app_tool(true);
        terminal.draw(|frame| ui::draw(frame, &mut stale_tool))?;
        let stale_rendered = buffer_text(terminal.backend().buffer());
        assert!(stale_rendered.contains("Bash: sleep 10 · 0.0s"));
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
            assert!(app.entries.is_empty());
        }

        let mut app = test_app();
        app.set_input("/re".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert!(matches!(action, Action::None));
        assert_eq!(app.input, "/re\n");
        assert!(app.entries.is_empty());
    }

    #[test]
    fn vertical_navigation_in_multiline_input_preserves_column() {
        let mut app = test_app();
        app.input = "abcd\nxy".into();
        app.cursor = 4;
        let _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.cursor, app.input.len());
        let _ = app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.cursor, 2);
    }

    #[test]
    fn new_messages_follow_tail_and_scrolling_back_preserves_position() -> Result<()> {
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend)?;
        let mut app = test_app();
        for index in 0..40 {
            app.push_entry(EntryKind::Assistant(format!("message {index}")));
        }
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        assert!(app.max_scroll > 0);
        assert!(app.follow_tail);
        assert_eq!(app.scroll, app.max_scroll);
        let bottom_scroll = app.scroll;

        let _ = app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert!(!app.follow_tail);
        let scrolled = app.scroll;
        assert!(scrolled < bottom_scroll);

        app.push_entry(EntryKind::Assistant("new reply".into()));
        assert_eq!(app.scroll, scrolled);
        assert!(!app.follow_tail);
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        assert_eq!(app.scroll, scrolled);

        for _ in 0..50 {
            let _ = app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        }
        assert!(app.follow_tail);
        Ok(())
    }

    #[test]
    fn status_line_cuts_long_session_name() -> Result<()> {
        let backend = TestBackend::new(120, 12);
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
        app.state = RunState::Idle;
        app.usage = None;

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let row: String = (3..117).map(|x| buffer[(x, 11)].symbol()).collect();
        let line = row.trim_end();
        assert!(line.starts_with(
            "opencodego-fx:deepseek-v4.1-flash · openai-compatible · project · 42% ctx · main · "
        ));
        assert!(line.ends_with('…'));
        assert!(line.chars().count() <= 114);
        Ok(())
    }

    #[test]
    fn search_command_runs_through_widget_worker() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(dir.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1_048_576,
        })?);
        let project = PathBuf::from("/tmp/project");
        let id = Id::new("session-search-1");
        store.create_session(session_store::SessionMeta {
            id,
            created_at: Utc::now(),
            cwd: project.clone(),
            git_branch: None,
            provider: "openai".into(),
            model: "gpt-4.1".into(),
            effort: None,
            title: Some("Search target".into()),
        })?;
        store.append_messages(&id, &[Message::user_text("needle content".into())])?;
        let mut app = test_app().with_store(Some(Arc::clone(&store)));
        app.project_path = project;
        app.set_input("/search needle".into());
        let action = app.submit_input();
        let Action::LoadWidget(WidgetLoad::CommandSearch(query)) = action else {
            bail!("expected CommandSearch widget load");
        };
        assert_eq!(query.pattern, "needle");
        let hits = store.search(&query)?;
        assert!(matches!(
            app.apply_widget_update(WidgetUpdate::CommandSearch(Ok(hits)), None),
            Action::None
        ));
        assert!(matches!(
            app.entries.last(),
            Some(Entry {
                kind: EntryKind::Info(text)
            }) if text.contains(&id.to_string()) && text.contains("needle content")
        ));
        Ok(())
    }

    #[test]
    fn closed_agent_event_channel_quits_and_reports_error() {
        let mut app = test_app();
        let action = handle_agent_event(&mut app, None);
        assert!(matches!(action, Action::Quit));
        assert!(matches!(
            app.entries.last(),
            Some(Entry {
                kind: EntryKind::Error(text)
            }) if text.contains("closed unexpectedly")
        ));
    }

    #[test]
    fn first_prompt_sets_the_session_name_once() {
        let mut app = test_app();
        app.input = "first task".into();
        app.cursor = app.input.len();
        let _ = app.submit_input();
        app.state = RunState::Idle;
        app.input = "second task".into();
        app.cursor = app.input.len();
        let _ = app.submit_input();

        assert_eq!(app.session_name.as_deref(), Some("first task"));
        assert_eq!(app.entries.len(), 2);
    }

    #[test]
    fn slash_model_with_argument_switches_model_directly() {
        let mut app = test_app();
        app.context = Some(ContextWindow {
            used_tokens: 1000,
            limit_tokens: 10_000,
        });
        app.input = "/models gpt-5.4".into();
        app.cursor = app.input.len();
        let action = app.submit_input();

        assert_eq!(app.model_id, "gpt-5.4");
        assert_eq!(app.base_request.model.as_deref(), Some("gpt-5.4"));
        assert!(app.context.is_none());
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                *op,
                Op::UpdateSession(SessionUpdate {
                    model: Some(ModelSpec { ref id, .. }),
                    ..
                }) if id == "gpt-5.4"
            )
        ));
    }

    #[test]
    fn slash_model_opens_interactive_picker_and_applies_selection() -> Result<()> {
        let mut app = test_app();
        app.model_id = "gpt-4.1".into();
        app.input = "/model".into();
        app.cursor = app.input.len();

        let action = app.submit_input();
        assert!(matches!(action, Action::LoadWidget(WidgetLoad::Models)));
        assert!(app.widget.is_some());

        app.apply_widget_update(
            WidgetUpdate::Models(Ok(vec![
                ModelSpec {
                    id: "gpt-4.1".into(),
                    context_limit: Some(128_000),
                    ..Default::default()
                },
                ModelSpec {
                    id: "claude-sonnet-4".into(),
                    display_name: Some("Claude Sonnet 4".into()),
                    context_limit: Some(200_000),
                    ..Default::default()
                },
            ])),
            None,
        );

        let backend = ratatui::backend::TestBackend::new(90, 20);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("Select model"));
        assert!(rendered.contains("claude-sonnet-4"));

        // Filter to claude and confirm with Enter.
        for ch in "sonnet".chars() {
            let event = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
            assert!(matches!(event, Action::None));
        }
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.widget.is_none());
        assert_eq!(app.model_id, "claude-sonnet-4");
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                *op,
                Op::UpdateSession(SessionUpdate {
                    model: Some(ModelSpec {
                        ref id,
                        context_limit: Some(200_000),
                        ..
                    }),
                    ..
                }) if id == "claude-sonnet-4"
            )
        ));
        Ok(())
    }

    #[test]
    fn model_picker_names_use_secondary_color() -> Result<()> {
        let mut app = test_app();
        app.model_id = "gpt-4.1".into();
        app.input = "/model".into();
        app.cursor = app.input.len();
        let _ = app.submit_input();
        app.apply_widget_update(
            WidgetUpdate::Models(Ok(vec![
                ModelSpec {
                    id: "gpt-4.1".into(),
                    ..Default::default()
                },
                ModelSpec {
                    id: "claude-sonnet-4".into(),
                    ..Default::default()
                },
            ])),
            None,
        );
        let backend = ratatui::backend::TestBackend::new(90, 20);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        let rendered = buffer_text(buffer);
        let row_index = rendered
            .lines()
            .position(|line| line.contains("claude-sonnet-4"))
            .ok_or_else(|| anyhow::anyhow!("claude row missing"))?;
        let row = rendered
            .lines()
            .nth(row_index)
            .ok_or_else(|| anyhow::anyhow!("row missing"))?;
        let byte_pos = row
            .find("claude-sonnet-4")
            .ok_or_else(|| anyhow::anyhow!("claude label missing"))?;
        let x = u16::try_from(row[..byte_pos].chars().count())?;
        let y = u16::try_from(row_index)?;
        assert_eq!(buffer[(x, y)].fg, Theme::dark().palette.secondary);
        assert_ne!(buffer[(x, y)].fg, Theme::dark().palette.text);
        Ok(())
    }

    #[test]
    fn slash_model_effort_slider_adjusts_and_applies_selection() -> Result<()> {
        let mut app = test_app();
        app.model_id = "gpt-4.1".into();
        app.base_request.effort = Some(Effort::Low);
        app.input = "/model".into();
        app.cursor = app.input.len();
        let action = app.submit_input();
        assert!(matches!(action, Action::LoadWidget(WidgetLoad::Models)));

        app.apply_widget_update(
            WidgetUpdate::Models(Ok(vec![ModelSpec {
                id: "gpt-4.1".into(),
                supported_efforts: Some(vec![Effort::Low, Effort::Medium, Effort::High]),
                effort: Some(Effort::High),
                ..Default::default()
            }])),
            None,
        );

        let backend = ratatui::backend::TestBackend::new(100, 24);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("Effort:"));
        assert!(rendered.contains("[low]"));
        assert!(rendered.contains("medium"));
        assert!(rendered.contains("high"));
        assert!(!rendered.contains("min"));

        let action = app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("[medium]"));

        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.widget.is_none());
        assert_eq!(app.base_request.effort, Some(Effort::Medium));
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                *op,
                Op::UpdateSession(SessionUpdate {
                    model: Some(ModelSpec {
                        ref id,
                        effort: Some(Effort::Medium),
                        ..
                    }),
                    ..
                }) if id == "gpt-4.1"
            )
        ));
        Ok(())
    }

    #[test]
    fn slash_model_effort_slider_uses_model_default_and_hides_when_unsupported() -> Result<()> {
        let mut app = test_app();
        app.model_id = "gpt-4.1".into();
        app.input = "/model".into();
        app.cursor = app.input.len();
        let _ = app.submit_input();
        app.apply_widget_update(
            WidgetUpdate::Models(Ok(vec![ModelSpec {
                id: "gpt-4.1".into(),
                supported_efforts: Some(vec![Effort::Low, Effort::High, Effort::Max]),
                effort: Some(Effort::High),
                ..Default::default()
            }])),
            None,
        );
        let backend = ratatui::backend::TestBackend::new(100, 24);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("[high]"));
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                *op,
                Op::UpdateSession(SessionUpdate {
                    model: Some(ModelSpec {
                        effort: Some(Effort::High),
                        ..
                    }),
                    ..
                })
            )
        ));

        let mut app = test_app();
        app.model_id = "bold".into();
        app.base_request.effort = Some(Effort::High);
        app.input = "/model".into();
        app.cursor = app.input.len();
        let _ = app.submit_input();
        app.input = "/model".into();
        app.cursor = app.input.len();
        let _ = app.submit_input();
        app.apply_widget_update(
            WidgetUpdate::Models(Ok(vec![ModelSpec {
                id: "plain".into(),
                supported_efforts: Some(Vec::new()),
                ..Default::default()
            }])),
            None,
        );
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(!rendered.contains("Effort:"));
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                *op,
                Op::UpdateSession(SessionUpdate {
                    model: Some(ModelSpec { effort: None, .. }),
                    ..
                })
            )
        ));
        assert_eq!(app.base_request.effort, None);
        Ok(())
    }

    #[test]
    fn slash_model_shows_catalog_prices_for_proxy_aliases() -> Result<()> {
        let mut app = test_app();
        app.provider_id = "openai-compatible".into();
        app.catalog_base_url = Some("http://127.0.0.1:8317/v1".into());
        app.command_model("");
        let id = "opencodego-fx:deepseek-v4.1-flash";
        let catalog = serde_json::from_str(
            r#"{
            "providers": {"opencode-go": {"models": {"deepseek-v4.1-flash": {
                "name": "DeepSeek V4.1 Flash", "limit": {"context": 1000000},
                "cost": {"input": 0.25, "output": 1.5}
            }}}}
        }"#,
        )?;
        app.apply_widget_update(
            WidgetUpdate::Models(Ok(vec![ModelSpec {
                id: id.into(),
                ..Default::default()
            }])),
            Some(&catalog),
        );
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(72, 20))?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains(id));
        assert!(rendered.contains("$0.25 in / $1.5 out"));
        Ok(())
    }

    #[test]
    fn escape_closes_interactive_widget_without_changing_model() {
        let mut app = test_app();
        app.model_id = "gpt-4.1".into();
        app.input = "/model".into();
        app.cursor = app.input.len();
        let _ = app.submit_input();
        assert!(app.widget.is_some());

        let action = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(app.widget.is_none());
        assert_eq!(app.model_id, "gpt-4.1");
    }

    fn render_buffer_text(terminal: &mut Terminal<TestBackend>, app: &mut App) -> Result<String> {
        terminal.draw(|frame| ui::draw(frame, app))?;
        let area = terminal.backend().buffer().area;
        Ok((0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }

    #[test]
    fn session_times_use_one_rounded_unit() -> Result<()> {
        let now = DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")?.with_timezone(&Utc);
        let past = DateTime::parse_from_rfc3339("2026-12-18T10:30:00Z")?.with_timezone(&Utc);
        let future = DateTime::parse_from_rfc3339("2026-12-19T12:05:00Z")?.with_timezone(&Utc);
        assert_eq!(format_human_session_time(past, now), "1d");
        assert_eq!(format_human_session_time(future, now), "5m");
        assert_eq!(format_human_session_time(now, now), "0s");

        let format_age = |secs: u64| format_rough_duration(Duration::from_secs(secs));
        assert_eq!(format_age(45), "45s");
        assert_eq!(format_age(12 * 60), "12m");
        assert_eq!(format_age(3 * 3_600), "3h");
        assert_eq!(format_age(2 * 86_400), "2d");
        assert_eq!(format_age(59 * 60 + 40), "1h");
        assert_eq!(format_age(23 * 3_600 + 50 * 60), "1d");
        assert_eq!(format_age(2 * 86_400 + 13 * 3_600), "3d");
        Ok(())
    }

    fn assert_session_browser_style_and_hover(
        app: &mut App,
        terminal: &mut Terminal<TestBackend>,
        first_id: Id,
        rendered: &str,
    ) -> Result<()> {
        assert!(!rendered.contains("ago"));
        let created_abs = format_session_time(
            DateTime::parse_from_rfc3339("2026-12-17T09:00:00Z")?.with_timezone(&Utc),
        );
        assert!(!rendered.contains(&format!("Created {created_abs}")));

        let buffer = terminal.backend().buffer();
        let auth_row = rendered
            .lines()
            .position(|line| line.contains("Auth refactor"))
            .ok_or_else(|| anyhow::anyhow!("auth row missing"))?;
        let auth_line = rendered
            .lines()
            .nth(auth_row)
            .ok_or_else(|| anyhow::anyhow!("auth line missing"))?;
        let auth_byte = auth_line
            .find("Auth refactor")
            .ok_or_else(|| anyhow::anyhow!("auth label missing"))?;
        let auth_x = u16::try_from(auth_line[..auth_byte].chars().count())?;
        assert_eq!(
            buffer[(auth_x, u16::try_from(auth_row)?)].fg,
            Theme::dark().palette.secondary
        );

        let hover_row = if let Some(InteractiveWidget::Browser(browser)) = &app.widget {
            browser
                .row_bounds
                .iter()
                .find(|(value, _, _)| *value == first_id.to_string())
                .map(|&(_, top, _)| top)
        } else {
            None
        };
        let hover_row = hover_row.ok_or_else(|| anyhow::anyhow!("missing hover row"))?;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 10,
            row: hover_row,
            modifiers: KeyModifiers::NONE,
        });
        let hovered = render_buffer_text(terminal, app)?;
        let created_label = format!("Created {created_abs}");
        let hovered_line = hovered
            .lines()
            .find(|line| line.contains(&created_label))
            .ok_or_else(|| anyhow::anyhow!("missing absolute created time"))?;
        let id_text = first_id.to_string();
        let id_pos = hovered_line
            .find(&id_text)
            .ok_or_else(|| anyhow::anyhow!("missing session id in hover footer"))?;
        let created_pos = hovered_line
            .find(&created_label)
            .ok_or_else(|| anyhow::anyhow!("missing absolute created time in hover footer"))?;
        let last_pos = hovered_line
            .find("Last turn ")
            .ok_or_else(|| anyhow::anyhow!("missing absolute last-turn time in hover footer"))?;
        assert!(id_pos < created_pos);
        assert!(created_pos < last_pos);
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    #[test]
    fn slash_session_opens_main_section_browser_filters_searches_and_switches() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(dir.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1_048_576,
        })?);
        let project = PathBuf::from("/tmp/project");

        let first_id = Id::new("session-auth-1");
        store.create_session(session_store::SessionMeta {
            id: first_id,
            created_at: chrono::DateTime::parse_from_rfc3339("2026-12-17T09:00:00Z")?
                .with_timezone(&Utc),
            cwd: project.clone(),
            git_branch: Some("feat/auth".into()),
            provider: "openai".into(),
            model: "gpt-4.1".into(),
            effort: None,
            title: Some("Auth refactor".into()),
        })?;
        store.append_messages(
            &first_id,
            &[Message::user_text(
                "Investigate OAuth token refresh failure".into(),
            )],
        )?;

        let second_id = Id::new("session-ui-2");
        store.create_session(session_store::SessionMeta {
            id: second_id,
            created_at: chrono::DateTime::parse_from_rfc3339("2026-12-18T11:30:00Z")?
                .with_timezone(&Utc),
            cwd: project.clone(),
            git_branch: Some("master".into()),
            provider: "openai".into(),
            model: "claude-sonnet-4-5-20250929".into(),
            effort: None,
            title: Some("UI polish".into()),
        })?;
        store.append_messages(
            &second_id,
            &[Message::user_text("Fix prompt cursor color".into())],
        )?;

        let mut app = test_app().with_store(Some(Arc::clone(&store)));
        app.project_path = project;
        app.push_entry(EntryKind::User("Unique conversation line".into()));

        // /session opens the full-pane Browser replacing the main conversation section.
        app.input = "/session".into();
        app.cursor = app.input.len();
        let action = app.submit_input();
        assert!(matches!(action, Action::LoadWidget(WidgetLoad::Sessions)));
        assert!(matches!(app.widget, Some(InteractiveWidget::Browser(_))));
        let sessions = store.list_sessions(&ListFilter {
            cwd: Some(app.project_path.clone()),
        })?;
        assert!(matches!(
            app.apply_widget_update(WidgetUpdate::Sessions(Ok(sessions)), None),
            Action::None
        ));

        let mut terminal = Terminal::new(TestBackend::new(100, 18))?;
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains("Sessions (3/3)"));
        assert!(rendered.contains("[Filter]"));
        assert!(rendered.contains("Name"));
        assert!(rendered.contains("Created"));
        assert!(rendered.contains("Last turn"));
        assert!(rendered.contains("Auth refactor"));
        assert!(rendered.contains("UI polish"));
        assert!(rendered.contains("claude-sonnet-4-5-20250929"));
        assert!(!rendered.contains("Unique conversation line"));
        assert_session_browser_style_and_hover(&mut app, &mut terminal, first_id, &rendered)?;

        // Filter mode narrows by session metadata.
        for ch in "polish".chars() {
            let _ = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        if let Some(InteractiveWidget::Browser(browser)) = &app.widget {
            assert_eq!(browser.visible_len(), 1);
            assert_eq!(
                browser.selected_item().map(|item| item.value.as_str()),
                Some(second_id.to_string().as_str())
            );
        } else {
            return Err(anyhow::anyhow!("expected browser widget"));
        }

        // Clear query, switch to Content search mode with Tab, and search message content.
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let mut search_action = Action::None;
        for ch in "OAuth".chars() {
            search_action = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert!(matches!(
            search_action,
            Action::LoadWidget(WidgetLoad::SessionSearch(ref query)) if query.pattern == "OAuth"
        ));
        let hits = store.search(&SearchQuery {
            pattern: "OAuth".into(),
            cwd: Some(app.project_path.clone()),
            limit: 100,
            ..SearchQuery::default()
        })?;
        assert!(matches!(
            app.apply_widget_update(
                WidgetUpdate::SessionSearch {
                    query: "OAuth".into(),
                    result: Ok(hits),
                },
                None,
            ),
            Action::None
        ));
        let search_rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(search_rendered.contains("[Content]"));
        assert!(search_rendered.contains("1 match"));
        assert!(search_rendered.contains("Auth refactor"));
        assert!(search_rendered.contains("OAuth token refresh"));

        // Pressing Enter switches to the matched session.
        let switch = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.widget.is_none());
        assert_eq!(app.active_session, Some(first_id));
        assert_eq!(app.session_name.as_deref(), Some("Auth refactor"));
        assert!(matches!(
            switch,
            Action::Send(op) if matches!(*op, Op::ResumeSession { session_id, .. } if session_id == first_id)
        ));

        // Alias /sessions also opens the session browser.
        app.input = "/sessions".into();
        app.cursor = app.input.len();
        let action = app.submit_input();
        assert!(matches!(action, Action::LoadWidget(WidgetLoad::Sessions)));
        assert!(matches!(app.widget, Some(InteractiveWidget::Browser(_))));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.widget.is_none());
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn session_browser_archives_after_named_confirmation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(dir.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1_048_576,
        })?);
        let project = PathBuf::from("/tmp/project");
        let id = Id::new("session-archive-1");
        let path = store.create_session(session_store::SessionMeta {
            id,
            created_at: chrono::DateTime::parse_from_rfc3339("2026-12-18T09:00:00Z")?
                .with_timezone(&Utc),
            cwd: project.clone(),
            git_branch: None,
            provider: "openai".into(),
            model: "gpt-4.1".into(),
            effort: None,
            title: Some("Archive me".into()),
        })?;
        store.append_messages(&id, &[Message::user_text("old conversation".into())])?;
        let file_name = path
            .file_name()
            .context("session file name")?
            .to_os_string();
        let archived = store.archive_dir().join(&file_name);

        let mut app = test_app().with_store(Some(Arc::clone(&store)));
        app.project_path = project;
        app.input = "/session".into();
        app.cursor = app.input.len();
        let action = app.submit_input();
        assert!(matches!(action, Action::LoadWidget(WidgetLoad::Sessions)));
        assert!(matches!(app.widget, Some(InteractiveWidget::Browser(_))));
        let sessions = store.list_sessions(&ListFilter {
            cwd: Some(app.project_path.clone()),
        })?;
        let _ = app.apply_widget_update(WidgetUpdate::Sessions(Ok(sessions)), None);
        let action = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));

        let mut terminal = Terminal::new(TestBackend::new(100, 24))?;
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains("<new session>"));
        assert!(rendered.contains("Archive me"));
        assert!(rendered.contains("Ctrl+A archive"));

        // The active session cannot be archived.
        app.active_session = Some(id);
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(matches!(action, Action::None));
        assert!(app.archive_confirm.is_none());
        assert!(path.is_file());
        assert!(matches!(
            app.entries.last(),
            Some(Entry {
                kind: EntryKind::Error(text)
            }) if text.contains("active session")
        ));
        app.active_session = None;

        // Ctrl+A opens a confirmation that names the selected session.
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(matches!(action, Action::None));
        let confirm = app
            .archive_confirm
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing archive confirmation"))?;
        assert!(confirm.question.contains("Archive me"));
        assert!(confirm.question.contains(&id.to_string()));
        assert!(path.is_file());
        assert!(!archived.exists());

        let modal = render_buffer_text(&mut terminal, &mut app)?;
        assert!(modal.contains("Archive session"));
        assert!(modal.contains("Archive me"));
        assert!(modal.contains("Enter/y confirm"));
        assert!(modal.contains("Esc/n cancel"));

        // Esc cancels without changing the session store.
        let action = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(app.archive_confirm.is_none());
        assert!(path.is_file());
        assert!(!archived.exists());
        assert_eq!(store.list_sessions(&ListFilter::default())?.len(), 1);
        assert!(matches!(app.widget, Some(InteractiveWidget::Browser(_))));

        // Delete opens the same confirmation, and y confirms the archive.
        let action = app.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(app.archive_confirm.is_some());
        let action = app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(matches!(action, Action::LoadWidget(WidgetLoad::Sessions)));
        assert!(app.archive_confirm.is_none());
        assert!(!path.exists());
        assert!(archived.is_file());
        let sessions = store.list_sessions(&ListFilter::default())?;
        assert!(sessions.is_empty());
        let _ = app.apply_widget_update(WidgetUpdate::Sessions(Ok(sessions)), None);
        if let Some(InteractiveWidget::Browser(browser)) = &app.widget {
            assert_eq!(browser.visible_len(), 1);
            assert_eq!(
                browser
                    .visible_item(0)
                    .and_then(|item| item.cells.first())
                    .map(String::as_str),
                Some("<new session>")
            );
        } else {
            anyhow::bail!("session browser closed after archive");
        }
        assert!(matches!(
            app.entries.last(),
            Some(Entry {
                kind: EntryKind::Info(text)
            }) if text.contains("Archived session") && text.contains("Archive me")
        ));
        Ok(())
    }

    #[test]
    fn slash_rename_updates_session_name_and_emits_update_session() {
        let mut app = test_app();
        app.input = "/rename its very useful conversation".into();
        app.cursor = app.input.len();
        let action = app.submit_input();
        assert_eq!(
            app.session_name.as_deref(),
            Some("its very useful conversation")
        );
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                *op,
                Op::UpdateSession(SessionUpdate {
                    title: Some(ref title),
                    ..
                }) if title == "its very useful conversation"
            )
        ));

        app.input = "/rename   ".into();
        app.cursor = app.input.len();
        let empty = app.submit_input();
        assert!(matches!(empty, Action::None));
        assert_eq!(
            app.session_name.as_deref(),
            Some("its very useful conversation")
        );
    }

    #[test]
    fn custom_helix_keybindings_remap_and_unbind_defaults() {
        let mut settings = Settings::default();
        settings
            .keys
            .insert("C-t".into(), settings::KeyActionSpec::One("no_op".into()));
        settings.keys.insert(
            "A-t".into(),
            settings::KeyActionSpec::One("next_theme".into()),
        );
        settings.keys.insert(
            "C-p".into(),
            settings::KeyActionSpec::One(":keybindings".into()),
        );

        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        let initial_theme = app.theme().name.clone();

        // C-t is unbound via no_op.
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(app.theme().name, initial_theme);

        // A-t cycles theme.
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT));
        assert_ne!(app.theme().name, initial_theme);

        // C-p runs :keybindings and opens the read-only popup.
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert!(matches!(app.widget, Some(InteractiveWidget::Popup(_))));
    }

    #[test]
    fn mcp_tool_entries_use_pretty_names() {
        use ante_protocol_shape::{ExtensionRefreshed, McpToolInfo};

        let mut app = test_app();
        app.on_event(Evt::ExtensionRefreshed(Box::new(ExtensionRefreshed {
            session_id: Id::ses(),
            skills: Vec::new(),
            subagents: Vec::new(),
            mcp_servers: vec![McpServerInfo {
                name: "memory".into(),
                command: "codebase-memory-mcp".into(),
                args: Vec::new(),
                url: None,
                tools: vec![McpToolInfo {
                    name: "Search graph".into(),
                    qualified_name: "mcp__memory__search_graph".into(),
                    description: "Find symbols".into(),
                    parameters: Vec::new(),
                }],
            }],
        })));
        app.on_event(Evt::ToolStart(ToolUse::new(
            "tool-1",
            "mcp__memory__search_graph",
            serde_json::json!({}),
        )));
        let name = app
            .entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.kind {
                EntryKind::Tool(tool) if tool.id == "tool-1" => Some(tool.name.as_str()),
                _ => None,
            });
        assert_eq!(name, Some("Search graph"));
        assert_eq!(
            kmet_mcp::display_tool_name("mcp__memory__list_projects"),
            "List projects"
        );
        assert_eq!(
            kmet_mcp::pretty_tool_name(None, "get_architecture"),
            "Get architecture"
        );
        assert_eq!(
            kmet_mcp::pretty_tool_name(Some("Read file"), "read"),
            "Read file"
        );
    }

    #[test]
    fn mcp_command_shows_connected_dot_tools_and_disconnects_server() -> Result<()> {
        use ante_protocol_shape::{ExtensionRefreshed, McpToolInfo};

        let mut app = test_app();
        app.on_event(Evt::ExtensionRefreshed(Box::new(ExtensionRefreshed {
            session_id: Id::ses(),
            skills: Vec::new(),
            subagents: Vec::new(),
            mcp_servers: vec![
                McpServerInfo {
                    name: "files".into(),
                    command: "python3".into(),
                    args: vec!["server.py".into()],
                    url: None,
                    tools: vec![McpToolInfo {
                        name: "Read-Only Query".into(),
                        qualified_name: "mcp__files__read".into(),
                        description: "Read a file".into(),
                        parameters: Vec::new(),
                    }],
                },
                McpServerInfo {
                    name: "down".into(),
                    command: "python3".into(),
                    args: Vec::new(),
                    url: None,
                    tools: Vec::new(),
                },
            ],
        })));
        app.input = "/mcp".into();
        app.cursor = app.input.len();
        assert!(matches!(app.submit_input(), Action::None));
        assert!(matches!(app.widget, Some(InteractiveWidget::Mcp(_))));

        let mut terminal = Terminal::new(TestBackend::new(100, 24))?;
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains("MCP servers (2)"));
        assert!(rendered.contains("files"));
        assert!(rendered.contains("down"));
        assert!(rendered.contains("connected"));
        assert!(rendered.contains("disconnected"));
        assert!(rendered.contains("●"));
        assert!(rendered.contains("○"));
        let success = app.theme().palette.success;
        let buffer = terminal.backend().buffer();
        let area = &buffer.area;
        let has_green_dot = (area.y..area.bottom()).any(|y| {
            (area.x..area.right()).any(|x| {
                let cell = &buffer[(x, y)];
                cell.symbol() == "●" && cell.fg == success
            })
        });
        assert!(has_green_dot, "connected dot should use success color");

        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains("Tools (1)"));
        assert!(rendered.contains("Read-Only Query"));
        assert!(!rendered.contains("Read Only Query"));
        assert!(!rendered.contains("mcp__files__read"));
        assert!(rendered.contains("Read a file"));
        assert!(rendered.contains("Disconnect server"));
        assert!(rendered.contains("d / x / Del"));

        let action = app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert!(matches!(
            action,
            Action::Send(op) if matches!(
                &*op,
                Op::Steer(text) if decode_mcp_disconnect(text) == Some("files")
            )
        ));
        let Some(InteractiveWidget::Mcp(widget)) = app.widget.as_ref() else {
            bail!("MCP widget should stay open");
        };
        assert!(!widget.items[0].connected);
        assert_eq!(widget.items[0].tools.len(), 1);
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains("disconnected"));
        assert!(rendered.contains("Disconnected"));
        assert!(!rendered.contains("Disconnect server"));

        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.widget, Some(InteractiveWidget::Mcp(_))));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.widget.is_none());
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn widget_scoped_bindings_apply_only_in_their_widget_and_support_macros() -> Result<()> {
        let mut settings = Settings::default();
        settings.keys.insert(
            "picker:j".into(),
            settings::KeyActionSpec::One("move_down".into()),
        );
        settings.keys.insert(
            "picker:C-k".into(),
            settings::KeyActionSpec::Many(vec!["clear_query".into(), "move_down".into()]),
        );
        settings.keys.insert(
            "browser:C-j".into(),
            settings::KeyActionSpec::One("move_up".into()),
        );
        settings.keys.insert(
            "browser:z".into(),
            settings::KeyActionSpec::One("archive".into()),
        );
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());

        let picker_items = vec![
            PickerItem {
                value: "one".into(),
                label: "one".into(),
                detail: None,
                active: false,
                supported_efforts: None,
                effort: None,
                insert_range: None,
            },
            PickerItem {
                value: "two".into(),
                label: "two".into(),
                detail: None,
                active: false,
                supported_efforts: None,
                effort: None,
                insert_range: None,
            },
            PickerItem {
                value: "three".into(),
                label: "three".into(),
                detail: None,
                active: false,
                supported_efforts: None,
                effort: None,
                insert_range: None,
            },
        ];
        app.widget = Some(InteractiveWidget::Picker(Picker::ready(
            WidgetTarget::Model,
            "Select model",
            "No models",
            picker_items,
        )));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        let Some(InteractiveWidget::Picker(picker)) = app.widget.as_ref() else {
            bail!("picker should stay open");
        };
        assert_eq!(picker.selected, 1);
        assert_eq!(picker.filter, "");

        for ch in "zzz".chars() {
            let _ = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let Some(InteractiveWidget::Picker(picker)) = app.widget.as_ref() else {
            bail!("picker should stay open");
        };
        assert_eq!(picker.filtered, Vec::<usize>::new());
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        let Some(InteractiveWidget::Picker(picker)) = app.widget.as_ref() else {
            bail!("picker should stay open");
        };
        assert_eq!(picker.filter, "");
        assert_eq!(picker.selected, 1);

        let session_id = Id::new("session-widget-1");
        let browser = Browser::new(
            WidgetTarget::Session,
            "Sessions",
            "No sessions",
            "No matches",
            vec![BrowserColumn::fill("Name")],
            true,
            vec![BrowserItem {
                value: session_id.to_string(),
                cells: vec!["Widget session".into()],
                subtitle: None,
                detail: None,
                hover_detail: None,
                search_text: String::new(),
                active: false,
            }],
        );
        app.active_session = None;
        app.widget = Some(InteractiveWidget::Browser(browser));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        let Some(InteractiveWidget::Browser(browser)) = app.widget.as_ref() else {
            bail!("browser should stay open");
        };
        assert_eq!(browser.query, "j");
        assert_eq!(browser.selected, 0);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE));
        assert!(app.archive_confirm.is_some());
        assert!(matches!(app.widget, Some(InteractiveWidget::Browser(_))));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.archive_confirm.is_none());
        assert!(matches!(app.widget, Some(InteractiveWidget::Browser(_))));

        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.widget = Some(InteractiveWidget::Browser(Browser::new(
            WidgetTarget::Model,
            "Models",
            "No models",
            "No matches",
            vec![BrowserColumn::fill("Name")],
            false,
            vec![],
        )));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        let Some(InteractiveWidget::Browser(browser)) = app.widget.as_ref() else {
            bail!("model browser should stay open");
        };
        assert_eq!(browser.query, "j");
        Ok(())
    }

    #[test]
    fn widget_keybinding_precedence_blocks_unrelated_global_actions() -> Result<()> {
        let mut settings = Settings::default();
        settings.keys.insert(
            "picker:up".into(),
            settings::KeyActionSpec::One("move_down".into()),
        );
        settings.keys.insert(
            "shared:down".into(),
            settings::KeyActionSpec::One("move_up".into()),
        );
        settings.keys.insert(
            "global:x".into(),
            settings::KeyActionSpec::One("next_theme".into()),
        );
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        let initial_theme = app.theme().name.clone();
        app.widget = Some(InteractiveWidget::Picker(Picker::ready(
            WidgetTarget::Model,
            "Select model",
            "No models",
            vec![
                PickerItem {
                    value: "one".into(),
                    label: "one".into(),
                    detail: None,
                    active: false,
                    supported_efforts: None,
                    effort: None,
                    insert_range: None,
                },
                PickerItem {
                    value: "two".into(),
                    label: "two".into(),
                    detail: None,
                    active: false,
                    supported_efforts: None,
                    effort: None,
                    insert_range: None,
                },
            ],
        )));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        let Some(InteractiveWidget::Picker(picker)) = app.widget.as_ref() else {
            bail!("picker should stay open");
        };
        assert_eq!(picker.selected, 1);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let Some(InteractiveWidget::Picker(picker)) = app.widget.as_ref() else {
            bail!("picker should stay open");
        };
        assert_eq!(picker.selected, 0);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        let Some(InteractiveWidget::Picker(picker)) = app.widget.as_ref() else {
            bail!("picker should stay open");
        };
        assert_eq!(picker.filter, "x");
        assert_eq!(app.theme().name, initial_theme);

        app.widget = Some(InteractiveWidget::Popup(Popup::new(
            "Info",
            "Empty",
            vec![BrowserColumn::fill("Field")],
            vec![],
        )));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!(app.theme().name, initial_theme);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_ne!(app.theme().name, initial_theme);
        assert!(matches!(app.widget, Some(InteractiveWidget::Popup(_))));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
        assert!(matches!(app.widget, Some(InteractiveWidget::Popup(_))));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.widget.is_none());

        let mut invalid = Settings::default();
        invalid.keys.insert(
            "picker:C-a".into(),
            settings::KeyActionSpec::One("archive".into()),
        );
        let app = App::new(Path::new("/tmp/kmet"), &invalid, SessionRequest::default());
        assert!(app.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Error(message)
                if message.contains("Keybindings configuration")
                    && message.contains("not valid in picker context")
        )));
        assert!(
            app.keybindings
                .resolve(
                    KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
                    KeyContext::Composer
                )
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn widget_scoped_destructive_actions_keep_confirmation_flow() -> Result<()> {
        let mut settings = Settings::default();
        settings.keys.insert(
            "queue:z".into(),
            settings::KeyActionSpec::One("queue_remove".into()),
        );
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        app.set_input("first turn".into());
        let _ = app.submit_input();
        let _ = queue_message_for_test(&mut app, "line one\nline two");
        app.set_input("/queue".into());
        app.cursor = app.input.len();
        let _ = app.submit_input();
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE));
        let Some(confirm) = app.queue_confirm.as_ref() else {
            bail!("queue destructive binding should ask for confirmation");
        };
        assert!(confirm.question.contains("multiline queued message"));
        assert_eq!(app.queued_message_count(), 1);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert_eq!(app.queued_message_count(), 1);
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE));
        assert!(app.queue_confirm.is_some());
        let _ = app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(app.queued_message_count(), 0);
        assert!(app.widget.is_none());
        Ok(())
    }

    #[test]
    fn keybindings_popup_documents_context_sections_and_configuration_matches() -> Result<()> {
        let mut settings = Settings::default();
        settings.keys.insert(
            "browser:tab".into(),
            settings::KeyActionSpec::One("no_op".into()),
        );
        settings.keys.insert(
            "picker:C-k".into(),
            settings::KeyActionSpec::Many(vec!["clear_query".into(), "move_down".into()]),
        );
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        let _ = app.handle_slash_command("keybindings");
        let Some(InteractiveWidget::Popup(popup)) = app.widget.as_ref() else {
            bail!("keybindings popup should open");
        };
        let headings: Vec<String> = popup
            .rows
            .iter()
            .filter_map(|row| row.cells.first().cloned())
            .filter(|cell| cell.starts_with("──"))
            .collect();
        for title in [
            "Global", "Composer", "Picker", "Browser", "Queue", "MCP", "Popup",
        ] {
            assert!(
                headings.iter().any(|heading| heading.contains(title)),
                "missing {title} heading in popup"
            );
        }
        assert!(popup.rows.iter().any(|row| row.cells.len() == 4
            && row.cells[1].contains("unbound")
            && row.cells[2] == "browser"
            && row.custom));
        assert!(popup.rows.iter().any(|row| row.cells.len() == 4
            && row.cells[1] == "clear_query, move_down *"
            && row.cells[2] == "picker"
            && row.custom));
        assert!(popup.rows.iter().any(|row| row.cells.len() == 4
            && row.cells[2] == "shared"
            && row.cells[1] == "move_up"));

        let mut terminal = Terminal::new(TestBackend::new(120, 160))?;
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        for needle in [
            "Key",
            "Action",
            "Context",
            "Description",
            "Global",
            "Composer",
            "Picker",
            "Browser",
            "Queue",
            "MCP",
            "Popup",
            "unbound *",
            "clear_query, move_down *",
            "widget→shared→global",
            "Global Composer Picker Browser Queue MCP Popup",
        ] {
            assert!(rendered.contains(needle), "popup missing {needle}");
        }

        let configuration = include_str!("../../../CONFIGURATION.md");
        for heading in [
            "### Global",
            "### Composer",
            "### Picker",
            "### Browser",
            "### Queue",
            "### MCP",
            "### Popup",
        ] {
            assert!(
                configuration.contains(heading),
                "CONFIGURATION.md missing {heading}"
            );
        }
        for needle in [
            "Active widget binding",
            "Shared navigation binding",
            "Safe global binding",
            "picker:",
            "browser:",
            "queue:",
            "mcp:",
            "popup:",
            "shared:",
            "composer:",
            "global:",
        ] {
            assert!(
                configuration.contains(needle),
                "CONFIGURATION.md missing {needle}"
            );
        }
        Ok(())
    }

    #[test]
    fn slash_keybindings_opens_read_only_popup_and_closes_on_esc() -> Result<()> {
        let settings = Settings::default();
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());

        app.input = "/keybindings".into();
        app.cursor = app.input.len();
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(matches!(app.widget, Some(InteractiveWidget::Popup(_))));

        // Render into a test terminal to verify the popup draws cleanly.
        let backend = ratatui::backend::TestBackend::new(100, 30);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer().clone();
        let rendered: String = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Keybindings"));
        assert!(rendered.contains("Read-only"));
        assert!(rendered.contains("open_editor"));

        // Pressing Esc closes the read-only popup.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.widget.is_none());
        Ok(())
    }

    #[test]
    fn invalid_keybindings_config_shows_startup_error_and_keeps_defaults() {
        let mut settings = Settings::default();
        settings.keys.insert(
            "C-bogus".into(),
            settings::KeyActionSpec::One("next_theme".into()),
        );
        let app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        assert!(app.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Error(msg) if msg.contains("Keybindings configuration")
        )));
    }

    #[test]
    fn slash_copy_returns_last_non_empty_assistant_output() {
        let settings = Settings::default();
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());

        // No model output yet.
        app.input = "/copy".into();
        app.cursor = app.input.len();
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(app.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Info(msg) if msg.contains("No model output")
        )));

        // Copies the latest non-empty assistant output, ignoring trailing blank assistant entries.
        app.push_entry(EntryKind::Assistant("first answer".into()));
        app.push_entry(EntryKind::User("follow up".into()));
        app.push_entry(EntryKind::Assistant("latest answer".into()));
        app.push_entry(EntryKind::Assistant("   ".into()));

        app.input = "/copy".into();
        app.cursor = app.input.len();
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::Copy(text) if text == "latest answer"));
    }

    #[test]
    fn session_browser_orders_by_last_turn_and_resume_opens_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(dir.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1_048_576,
        })?);
        let mut app = test_app().with_store(Some(Arc::clone(&store)));
        app.input = "/session".into();
        app.cursor = app.input.len();
        let action = app.submit_input();
        assert!(matches!(action, Action::LoadWidget(WidgetLoad::Sessions)));
        let older_turn = session_store::SessionSummary {
            id: Id::new("session-old-turn"),
            created_at: chrono::DateTime::parse_from_rfc3339("2026-12-18T10:00:00Z")?
                .with_timezone(&Utc),
            last_turn_at: chrono::DateTime::parse_from_rfc3339("2026-12-17T09:00:00Z")?
                .with_timezone(&Utc),
            title: Some("Older turn".into()),
            cwd: PathBuf::from("/tmp/project"),
            git_branch: None,
            provider: "openai".into(),
            model: "gpt-4.1".into(),
            path: PathBuf::from("/tmp/old.jsonl"),
        };
        let newer_turn = session_store::SessionSummary {
            id: Id::new("session-new-turn"),
            created_at: chrono::DateTime::parse_from_rfc3339("2026-12-17T10:00:00Z")?
                .with_timezone(&Utc),
            last_turn_at: chrono::DateTime::parse_from_rfc3339("2026-12-19T09:00:00Z")?
                .with_timezone(&Utc),
            title: Some("Newer turn".into()),
            cwd: PathBuf::from("/tmp/project"),
            git_branch: None,
            provider: "openai".into(),
            model: "gpt-4.1".into(),
            path: PathBuf::from("/tmp/new.jsonl"),
        };
        assert!(matches!(
            app.apply_widget_update(
                WidgetUpdate::Sessions(Ok(vec![older_turn, newer_turn])),
                None,
            ),
            Action::None
        ));
        let Some(InteractiveWidget::Browser(browser)) = app.widget.as_ref() else {
            bail!("expected session browser");
        };
        let titles: Vec<&str> = browser
            .items
            .iter()
            .filter_map(|item| item.cells.first().map(String::as_str))
            .collect();
        assert_eq!(titles, vec!["<new session>", "Newer turn", "Older turn"]);

        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.input = "/resume".into();
        app.cursor = app.input.len();
        let action = app.submit_input();
        assert!(matches!(action, Action::LoadWidget(WidgetLoad::Sessions)));
        assert!(matches!(
            app.widget.as_ref(),
            Some(InteractiveWidget::Browser(browser)) if browser.target == WidgetTarget::Session
        ));
        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        let target_id = Id::ses();
        store.create_session(session_store::SessionMeta {
            id: target_id,
            created_at: chrono::DateTime::parse_from_rfc3339("2026-12-19T10:00:00Z")?
                .with_timezone(&Utc),
            cwd: PathBuf::from("/tmp/project"),
            git_branch: None,
            provider: "openai".into(),
            model: "gpt-4.1".into(),
            effort: None,
            title: Some("Resume target".into()),
        })?;
        store.append_messages(&target_id, &[Message::user_text("hello".into())])?;
        app.input = format!("/resume {target_id}");
        app.cursor = app.input.len();
        let action = app.submit_input();
        assert!(matches!(
            action,
            Action::Send(op) if matches!(*op, Op::ResumeSession { session_id, .. } if session_id == target_id)
        ));
        assert_eq!(app.active_session, Some(target_id));
        Ok(())
    }

    #[test]
    fn read_only_session_blocks_messages_and_session_mutations() {
        let mut app = test_app();
        let id = Id::ses();
        app.active_session = Some(id);
        let action = app.on_notice(&Notice::SessionMode {
            session_id: id,
            read_only: true,
        });
        assert!(matches!(action, Action::None));
        assert_eq!(app.session_read_only, Some(id));

        app.set_input("hello".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert_eq!(app.input, "hello");
        assert!(matches!(
            app.entries.last(),
            Some(Entry { kind: EntryKind::Error(text) }) if text.contains("read-only")
        ));

        app.set_input("/rename changed".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(matches!(
            app.entries.last(),
            Some(Entry { kind: EntryKind::Error(text) }) if text.contains("read-only")
        ));

        app.set_input("/clear".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(matches!(
            app.entries.last(),
            Some(Entry { kind: EntryKind::Error(text) }) if text.contains("read-only")
        ));

        let action = app.on_notice(&Notice::SessionMode {
            session_id: id,
            read_only: false,
        });
        assert!(matches!(action, Action::None));
        assert_eq!(app.session_read_only, None);
    }

    #[test]
    fn session_browser_first_item_is_new_session_and_starts_one() -> Result<()> {
        use tempfile::TempDir;

        let temp = TempDir::new()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(temp.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1024 * 1024,
        })?);
        let mut app = test_app().with_store(Some(Arc::clone(&store)));
        app.active_session = Some(Id::ses());
        assert!(matches!(
            app.command_sessions(""),
            Action::LoadWidget(WidgetLoad::Sessions)
        ));
        let summary = SessionSummary {
            id: Id::ses(),
            created_at: chrono::DateTime::parse_from_rfc3339("2026-12-18T10:00:00Z")?
                .with_timezone(&Utc),
            last_turn_at: chrono::DateTime::parse_from_rfc3339("2026-12-19T10:00:00Z")?
                .with_timezone(&Utc),
            title: Some("Saved session".into()),
            cwd: PathBuf::from("/tmp/project"),
            git_branch: None,
            provider: "openai".into(),
            model: "gpt-4.1".into(),
            path: PathBuf::from("/tmp/saved.jsonl"),
        };
        let _ = app.apply_widget_update(WidgetUpdate::Sessions(Ok(vec![summary])), None);
        let Some(InteractiveWidget::Browser(browser)) = app.widget.as_ref() else {
            bail!("expected session browser");
        };
        let first = browser.items.first().context("first session item")?;
        assert_eq!(first.value, NEW_SESSION_VALUE);
        assert_eq!(
            first.cells.first().map(String::as_str),
            Some("<new session>")
        );
        assert_eq!(browser.selected, 0);

        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            action,
            Action::Send(op) if matches!(op.as_ref(), Op::StartSession(_))
        ));
        assert!(app.widget.is_none());
        assert!(app.active_session.is_none());
        Ok(())
    }

    #[test]
    fn slash_autosuggest_works_after_clearing_normal_prompt() -> Result<()> {
        let mut app = test_app();
        for ch in "hello".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(app.input, "hello");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.input, "");
        for ch in "/lo".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(app.input, "/lo");
        assert!(!app.suggest.matches(&app.input, &app.skills).is_empty());
        assert_eq!(app.inline_slash_hint().as_deref(), Some("gs"));

        let backend = ratatui::backend::TestBackend::new(90, 20);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer().clone();
        let rendered: String = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Commands ("));
        assert!(rendered.contains("/logs"));
        Ok(())
    }

    #[test]
    fn slash_autosuggest_works_after_backspace_clearing_normal_prompt() {
        let mut app = test_app();
        for ch in "hello".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        for _ in 0..5 {
            app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        }
        assert_eq!(app.input, "");
        for ch in "/lo".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert!(!app.suggest.matches(&app.input, &app.skills).is_empty());
        assert_eq!(app.inline_slash_hint().as_deref(), Some("gs"));
    }

    #[test]
    fn slash_autosuggest_works_after_submitting_normal_prompt() -> Result<()> {
        let mut app = test_app();
        for ch in "hello".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::Send(_)));
        assert_eq!(app.input, "");
        assert!(app.is_busy());
        for ch in "/lo".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(app.input, "/lo");
        assert!(!app.suggest.matches(&app.input, &app.skills).is_empty());
        let backend = ratatui::backend::TestBackend::new(90, 20);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer().clone();
        let rendered: String = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Commands ("), "{rendered}");
        Ok(())
    }

    #[test]
    fn slash_autosuggest_completes_navigates_and_dismisses_on_esc() {
        let settings = Settings::default();
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());

        // Typing "/re" suggests /rename and /resume.
        for ch in "/re".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(app.inline_slash_hint().as_deref(), Some("name <name>"));

        // Down selects /resume; Tab completes with trailing space for argument.
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.inline_slash_hint().as_deref(), Some("sume [id]"));
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.input, "/resume ");
        assert_eq!(app.cursor, app.input.len());
        assert_eq!(app.inline_slash_hint().as_deref(), Some("[id]"));

        // First Esc hides suggestions without clearing the draft; second Esc clears the draft.
        app.set_input("/mo".into());
        assert_ne!(app.suggest.matches(&app.input, &app.skills).len(), 0);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.input, "/mo");
        assert_eq!(app.suggest.matches(&app.input, &app.skills).len(), 0);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.input, "");
    }

    #[test]
    fn slash_autosuggest_enter_runs_no_arg_command_or_expands_arg_command() {
        let settings = Settings::default();
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());

        // Partial prefix for /rename expands with a space instead of failing with usage.
        app.set_input("/ren".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert_eq!(app.input, "/rename ");

        // Partial prefix for /keybindings runs immediately on Enter.
        app.set_input("/keyb".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(matches!(app.widget, Some(InteractiveWidget::Popup(_))));
    }

    #[test]
    fn slash_autosuggest_renders_dropdown_and_inline_hint() -> Result<()> {
        let settings = Settings::default();
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());
        app.set_input("/ren".into());

        let backend = ratatui::backend::TestBackend::new(90, 20);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer().clone();
        let rendered: String = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Commands (1)"));
        assert!(rendered.contains("/rename"));
        assert!(rendered.contains("<name>"));
        assert!(rendered.contains("Rename the current session"));
        let palette = app.theme().palette;
        for y in 0..buffer.area.height {
            let row: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            if row.contains("Commands (") || row.contains("Rename the current session") {
                for x in 0..buffer.area.width {
                    let cell = &buffer[(x, y)];
                    if cell.symbol().trim().is_empty() {
                        continue;
                    }
                    assert_ne!(cell.fg, palette.accent, "row {y} col {x}");
                    assert_ne!(cell.fg, palette.text, "row {y} col {x}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn slash_logs_keeps_suggestions_while_busy() -> Result<()> {
        let mut app = busy_app_with_turn();
        app.set_input("/log".into());

        let backend = ratatui::backend::TestBackend::new(90, 20);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer().clone();
        let rendered: String = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Commands (1)"));
        assert!(rendered.contains("/logs"));

        let action = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert_eq!(app.input, "/logs");
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn slash_info_opens_popup_with_current_session_details() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(dir.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1_048_576,
        })?);
        let mut app = test_app()
            .with_store(Some(Arc::clone(&store)))
            .with_skills(test_skill_catalog());
        let session_id = Id::new("session-info-1");
        app.active_session = Some(session_id);
        app.session_name = Some("Auth refactor".into());
        app.provider_id = "openai-compatible".into();
        app.model_id = "gpt-4.1".into();
        app.base_request.effort = Some(Effort::High);
        app.context = Some(ContextWindow {
            used_tokens: 50_000,
            limit_tokens: 200_000,
        });
        app.usage = Some(Usage::new(1_000, 200));
        app.project_name = "info-project".into();
        app.project_path = PathBuf::from("/tmp/info-project");
        app.branch = "main".into();
        app.on_event(Evt::ExtensionRefreshed(Box::new(
            ante_protocol_shape::ExtensionRefreshed {
                session_id: Id::ses(),
                skills: Vec::new(),
                subagents: Vec::new(),
                mcp_servers: vec![
                    McpServerInfo {
                        name: "files".into(),
                        command: "python3".into(),
                        args: Vec::new(),
                        url: None,
                        tools: vec![ante_protocol_shape::McpToolInfo {
                            name: "Read".into(),
                            qualified_name: "mcp__files__read".into(),
                            description: "Read a file".into(),
                            parameters: Vec::new(),
                        }],
                    },
                    McpServerInfo {
                        name: "down".into(),
                        command: "python3".into(),
                        args: Vec::new(),
                        url: None,
                        tools: Vec::new(),
                    },
                ],
            },
        )));

        app.set_input("/info".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(matches!(app.widget, Some(InteractiveWidget::Popup(_))));

        let mut terminal = Terminal::new(TestBackend::new(100, 30))?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("Session info"));
        assert!(rendered.contains("Read-only"));
        assert!(rendered.contains(&session_id.to_string()));
        assert!(rendered.contains("Auth refactor"));
        assert!(rendered.contains("openai-compatible"));
        assert!(rendered.contains("gpt-4.1"));
        assert!(rendered.contains("high"));
        assert!(rendered.contains("50000 / 200000 tokens (25%)"));
        assert!(rendered.contains("input 1000"));
        assert!(rendered.contains("output 200"));
        assert!(rendered.contains("info-project"));
        assert!(rendered.contains("/tmp/info-project"));
        assert!(rendered.contains("main"));
        assert!(rendered.contains(&store.root().display().to_string()));

        let action = app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        let Action::CopyPopup(text) = action else {
            bail!("info popup y binding should copy popup content");
        };
        assert!(text.contains(&format!("Session ID: {session_id}")));
        for needle in [
            "Name: Auth refactor",
            "Provider: openai-compatible",
            "Model: gpt-4.1",
            "Effort: high",
            "Context: 50000 / 200000 tokens (25%)",
            "input 1000",
            "output 200",
            "Project: info-project",
            "Directory: /tmp/info-project",
            "Branch: main",
            "Skills: 2",
            "MCP servers: files",
            &format!("Session store: {}", store.root().display()),
        ] {
            assert!(
                text.contains(needle),
                "copied info missing {needle:?} in {text:?}"
            );
        }
        assert!(!text.contains("MCP servers: files, down"));
        assert!(matches!(app.widget, Some(InteractiveWidget::Popup(_))));

        let _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.widget.is_none());
        Ok(())
    }

    #[test]
    fn slash_info_skill_count_matches_loaded_catalog() -> Result<()> {
        use crate::settings::SkillsSettings;
        let temp = tempfile::TempDir::new()?;
        for name in ["alpha", "beta"] {
            let dir = temp.path().join(name);
            fs::create_dir_all(&dir)?;
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {name} skill\n---\nBody"),
            )?;
        }
        let settings = SkillsSettings::builder()
            .paths(vec![temp.path().to_path_buf()])
            .build();
        let catalog = Arc::new(SkillCatalog::load(&settings, temp.path()));
        assert_eq!(catalog.len(), 2);
        let mut app = test_app().with_skills(catalog);
        app.set_input("/info".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        let Some(InteractiveWidget::Popup(popup)) = app.widget.as_ref() else {
            bail!("expected info popup");
        };
        let skills = popup
            .rows
            .iter()
            .find(|row| row.cells.first().map(String::as_str) == Some("Skills"))
            .and_then(|row| row.cells.get(1))
            .map(String::as_str);
        assert_eq!(skills, Some("2"));
        Ok(())
    }

    #[test]
    fn slash_help_opens_read_only_popup_with_commands_and_closes_on_esc() -> Result<()> {
        let settings = Settings::default();
        let mut app = App::new(Path::new("/tmp/kmet"), &settings, SessionRequest::default());

        app.set_input("/help".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(matches!(app.widget, Some(InteractiveWidget::Popup(_))));

        let backend = ratatui::backend::TestBackend::new(100, 30);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer().clone();
        let rendered: String = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Help"));
        assert!(rendered.contains("Read-only"));
        assert!(rendered.contains("/model (/models)"));
        assert!(rendered.contains("/rename"));
        assert!(rendered.contains("/info"));
        assert!(rendered.contains("Rename the current session"));

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.widget.is_none());
        Ok(())
    }

    #[test]
    fn prompt_history_recalls_reset_and_submitted_prompts_for_edit_or_repeat() {
        let mut app = test_app();

        // Type a draft, then reset it with Esc.
        for ch in "fix parser bug".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.input, "");

        // Up recalls the previously reset prompt so the user can edit and submit it.
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.input, "fix parser bug");
        for ch in " now".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(action, Action::Send(op) if matches!(*op, Op::UserInput(ref text) if text == "fix parser bug now"))
        );
        assert_eq!(app.input, "");

        // Finish the turn so another prompt can be repeated.
        app.state = RunState::Idle;

        // Start a new draft, browse back with Up, then return to draft with Down.
        for ch in "work in progress".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.input, "fix parser bug now");
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.input, "fix parser bug");
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.input, "fix parser bug now");
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.input, "work in progress");

        // C-p recalls history and Enter repeats the prompt.
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.input, "fix parser bug now");
        let repeat = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(repeat, Action::Send(op) if matches!(*op, Op::UserInput(ref text) if text == "fix parser bug now"))
        );
    }

    #[test]
    fn prompt_history_recalling_slash_command_keeps_up_navigating_history() {
        let mut app = test_app();

        app.set_input("regular prompt".into());
        let _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.state = RunState::Idle;

        app.set_input("/copy".into());
        let _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        // First Up recalls /copy without opening the slash dropdown, so second Up reaches regular prompt.
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.input, "/copy");
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.input, "regular prompt");
    }

    #[test]
    fn info_events_are_shown_after_first_prompt() {
        let mut app = test_app();
        assert_eq!(app.session_name, None);
        app.on_event(Evt::Info("Editable conversation: /tmp/t.json".into()));
        assert!(app.entries.is_empty());

        app.input = "hello".into();
        let _ = app.submit_input();
        assert!(app.session_name.is_some());

        app.on_event(Evt::Info("Context prefix\n  Tools: Bash".into()));
        assert!(app.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Info(text) if text.starts_with("Context prefix")
        )));
    }

    #[test]
    fn transcript_edit_info_event_appears_in_tui_entries() {
        let mut app = test_app();
        app.input = "trim old history".into();
        let _ = app.submit_input();

        let notice = "Model edited the transcript (12 -> 4 messages).";
        app.on_event(Evt::Info(notice.into()));
        assert!(app.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Info(text) if text == notice
        )));
    }

    #[test]
    fn direct_skill_invocation_with_and_without_arguments() -> Result<()> {
        let mut app = skill_app();
        app.set_input("/demo do thing\nnext line".into());
        let action = app.submit_input();
        let prompt = user_prompt(action).ok_or_else(|| anyhow::anyhow!("expected user input"))?;
        assert!(prompt.contains("Skill: demo"));
        assert!(prompt.contains("File: /tmp/skills/demo/SKILL.md"));
        assert!(prompt.contains("Directory: /tmp/skills/demo"));
        assert!(prompt.contains("<skill>\nDo the demo.\n</skill>"));
        assert!(prompt.contains("User arguments:\ndo thing\nnext line"));
        assert!(
            app.entries
                .iter()
                .any(|entry| matches!(&entry.kind, EntryKind::User(text) if text == &prompt))
        );
        assert!(app.is_busy());

        let mut app = skill_app();
        app.set_input("/demo".into());
        let action = app.submit_input();
        let prompt = user_prompt(action).ok_or_else(|| anyhow::anyhow!("expected user input"))?;
        assert!(prompt.contains("User arguments:\n(none)"));
        Ok(())
    }

    #[test]
    fn skill_command_invocation_with_and_without_arguments() -> Result<()> {
        let mut app = skill_app();
        app.set_input("/skill DEMO first\nsecond".into());
        let action = app.submit_input();
        let prompt = user_prompt(action).ok_or_else(|| anyhow::anyhow!("expected user input"))?;
        assert!(prompt.contains("Skill: demo"));
        assert!(prompt.contains("User arguments:\nfirst\nsecond"));
        assert!(app.is_busy());

        let mut app = skill_app();
        app.set_input("/skill demo".into());
        let action = app.submit_input();
        let prompt = user_prompt(action).ok_or_else(|| anyhow::anyhow!("expected user input"))?;
        assert!(prompt.contains("User arguments:\n(none)"));
        Ok(())
    }

    #[test]
    fn builtin_conflict_wins_and_skill_command_still_invokes_skill() -> Result<()> {
        let mut app = skill_app();
        app.set_input("/model".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::LoadWidget(WidgetLoad::Models)));
        assert!(matches!(app.widget, Some(InteractiveWidget::Picker(_))));
        assert!(
            !app.entries
                .iter()
                .any(|entry| matches!(&entry.kind, EntryKind::User(_)))
        );

        let mut app = skill_app();
        app.set_input("/skill model run".into());
        let action = app.submit_input();
        let prompt = user_prompt(action).ok_or_else(|| anyhow::anyhow!("expected user input"))?;
        assert!(prompt.contains("Skill: model"));
        assert!(prompt.contains("User arguments:\nrun"));
        Ok(())
    }

    #[test]
    fn unknown_skill_and_unknown_command_and_missing_skill_name() {
        let mut app = skill_app();
        let action = app.handle_slash_command("skill missing");
        assert!(matches!(action, Action::None));
        assert!(app.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Error(text)
                if text == "Unknown skill: missing. Use /skills to list loaded skills."
        )));

        let mut app = skill_app();
        let action = app.handle_slash_command("unknown");
        assert!(matches!(action, Action::None));
        assert!(app.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Info(text) if text == "Unknown command: /unknown"
        )));

        let mut app = skill_app();
        let action = app.handle_slash_command("skill");
        assert!(matches!(action, Action::None));
        assert!(app.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Info(text) if text == "Usage: /skill <name> [arguments]"
        )));
    }

    #[test]
    fn skills_popup_lists_rows_and_empty_state() -> Result<()> {
        let mut app = skill_app();
        let action = app.handle_slash_command("skills");
        assert!(matches!(action, Action::None));
        assert!(matches!(app.widget, Some(InteractiveWidget::Popup(_))));
        let backend = ratatui::backend::TestBackend::new(110, 30);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("Skills"));
        assert!(rendered.contains("demo"));
        assert!(rendered.contains("Demo helper for testing"));
        assert!(rendered.contains("/tmp/skills/demo/SKILL.md"));
        assert!(!rendered.contains("Do the demo."));

        let mut empty = test_app();
        let action = empty.handle_slash_command("skills");
        assert!(matches!(action, Action::None));
        let backend = ratatui::backend::TestBackend::new(110, 30);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| ui::draw(frame, &mut empty))?;
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("No skills loaded."));
        Ok(())
    }

    #[test]
    fn exact_skill_enter_submits_turn_and_sets_busy_state() -> Result<()> {
        let mut app = skill_app();
        app.set_input("/demo".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let prompt =
            user_prompt(action).ok_or_else(|| anyhow::anyhow!("expected direct skill submit"))?;
        assert!(prompt.contains("Skill: demo"));
        assert!(app.is_busy());
        assert_eq!(app.state, RunState::Thinking);
        Ok(())
    }

    #[test]
    fn slash_skill_is_blocked_while_busy_without_queueing() {
        let mut app = skill_app();
        app.set_input("/demo".into());
        let action = app.submit_input();
        assert!(matches!(action, Action::Send(_)));
        assert!(app.is_busy());

        app.set_input("/skill demo again".into());
        let action = app.submit_input();
        assert!(matches!(action, Action::None));
        assert_eq!(app.queued_message_count(), 0);
        assert!(app.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Info(text)
                if text == "Commands are not available while a turn is running."
        )));

        app.set_input("/demo again".into());
        let action = app.submit_input();
        assert!(matches!(action, Action::None));
        assert_eq!(app.queued_message_count(), 0);
    }

    #[test]
    fn slash_info_opens_immediately_while_busy_without_queueing() {
        for state in [
            RunState::Thinking,
            RunState::ExecutingTool,
            RunState::WaitingForTool,
        ] {
            let mut app = busy_app_with_turn();
            app.state = state;
            app.set_input("/info".into());
            let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(matches!(action, Action::None));
            assert_eq!(app.input, "");
            assert_eq!(app.queued_message_count(), 0);
            assert!(matches!(app.widget, Some(InteractiveWidget::Popup(_))));
            let Some(InteractiveWidget::Popup(popup)) = app.widget.as_ref() else {
                continue;
            };
            assert!(
                popup
                    .rows
                    .iter()
                    .any(|row| row.cells.first().map(String::as_str) == Some("Provider"))
            );
            assert!(
                popup
                    .rows
                    .iter()
                    .any(|row| row.cells.first().map(String::as_str) == Some("Model"))
            );
            assert!(!app.entries.iter().any(|entry| matches!(
                &entry.kind,
                EntryKind::Info(text)
                    if text == "Commands are not available while a turn is running."
            )));
        }
    }

    #[test]
    fn slash_rename_and_name_alias_run_immediately_while_busy_without_queueing() {
        for state in [
            RunState::Thinking,
            RunState::ExecutingTool,
            RunState::WaitingForTool,
        ] {
            for (cmd, expected_title) in [
                ("/rename live session title", "live session title"),
                ("/name aliased title", "aliased title"),
            ] {
                let mut app = busy_app_with_turn();
                app.state = state;
                app.set_input(cmd.into());
                let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                assert!(matches!(
                    action,
                    Action::Send(ref op)
                        if matches!(
                            op.as_ref(),
                            Op::UpdateSession(SessionUpdate {
                                title: Some(title),
                                ..
                            }) if title == expected_title
                        )
                ));
                assert_eq!(app.input, "");
                assert_eq!(app.queued_message_count(), 0);
                assert_eq!(app.session_name.as_deref(), Some(expected_title));
                assert!(!app.entries.iter().any(|entry| matches!(
                    &entry.kind,
                    EntryKind::Info(text)
                        if text == "Commands are not available while a turn is running."
                )));
            }
        }
    }

    #[test]
    fn slash_keybindings_and_exit_run_immediately_while_busy() {
        let mut app = busy_app_with_turn();
        app.state = RunState::ExecutingTool;
        app.set_input("/keybindings".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::None));
        assert!(matches!(app.widget, Some(InteractiveWidget::Popup(_))));
        assert_eq!(app.queued_message_count(), 0);

        let mut app = busy_app_with_turn();
        app.state = RunState::ExecutingTool;
        app.set_input("/exit".into());
        let action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(action, Action::Quit));
        assert_eq!(app.queued_message_count(), 0);
    }

    #[test]
    fn suggestions_merge_skills_filter_builtins_and_rank() {
        let mut app = skill_app();

        app.set_input("/".into());
        let all = app.suggest.matches(&app.input, &app.skills);
        assert_eq!(all.len(), commands::COMMANDS.len() + 1);
        assert!(all.iter().any(|choice| choice.name() == "demo"));
        assert!(
            !all.iter()
                .any(|choice| choice.is_skill() && choice.name() == "model")
        );
        assert!(
            all.iter()
                .any(|choice| !choice.is_skill() && choice.name() == "model")
        );

        app.set_input("/ski".into());
        let names: Vec<String> = app
            .suggest
            .matches(&app.input, &app.skills)
            .iter()
            .map(|choice| choice.name().to_string())
            .collect();
        assert_eq!(names, vec!["skill", "skills"]);

        app.set_input("/skills".into());
        let first = app
            .suggest
            .matches(&app.input, &app.skills)
            .first()
            .map(|choice| choice.name().to_string());
        assert_eq!(first.as_deref(), Some("skills"));

        app.set_input("/dem".into());
        assert_eq!(app.inline_slash_hint().as_deref(), Some("o [args]"));
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.input, "/demo ");
        assert_eq!(app.cursor, app.input.len());

        app.set_input("/testing".into());
        let first = app
            .suggest
            .matches(&app.input, &app.skills)
            .first()
            .map(|choice| choice.name().to_string());
        assert_eq!(first.as_deref(), Some("demo"));
    }

    #[test]
    fn skills_load_warnings_show_once_as_errors() -> Result<()> {
        use crate::settings::SkillsSettings;
        let temp = tempfile::TempDir::new()?;
        let dir = temp.path().join("broken");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("SKILL.md"), "---\nname: [bad\n---\nBody")?;
        let settings = SkillsSettings::builder()
            .paths(vec![temp.path().to_path_buf()])
            .build();
        let catalog = Arc::new(SkillCatalog::load(&settings, temp.path()));
        let app = test_app().with_skills(catalog);
        let errors: Vec<&str> = app
            .entries
            .iter()
            .filter_map(|entry| match &entry.kind {
                EntryKind::Error(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("invalid frontmatter"));
        Ok(())
    }

    #[test]
    fn slash_logs_opens_full_width_viewer_with_path_and_tail_lines() -> Result<()> {
        let temp = tempfile::TempDir::new()?;
        let logger = SessionLogger::new();
        let log_path = logger.bind_path(&temp.path().join("ses_test").join("session.log"))?;
        for idx in 1..=10 {
            logger.info("session", format!("log line {idx}"));
        }

        let mut app = test_app().with_logger(logger);
        let action = app.handle_slash_command("logs");
        assert!(matches!(action, Action::None));
        assert!(matches!(app.widget, Some(InteractiveWidget::Logs(_))));
        assert_eq!(
            app.widget.as_ref().map(InteractiveWidget::placement),
            Some(widget::WidgetPlacement::Inline)
        );

        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30))?;
        let rendered = render_buffer_text(&mut terminal, &mut app)?;
        assert!(rendered.contains("Logs ("));
        assert!(rendered.contains(&format!("File: {}", log_path.display())));
        assert!(rendered.contains("log line 10"));

        let copy = app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        let Action::CopyPopup(copied) = copy else {
            bail!("logs widget y binding should copy log path");
        };
        assert_eq!(copied, log_path.display().to_string());

        let close = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(close, Action::None));
        assert!(app.widget.is_none());
        Ok(())
    }

    #[test]
    fn slash_logs_works_while_busy_and_handles_missing_log_path() -> Result<()> {
        let temp = tempfile::TempDir::new()?;
        let logger = SessionLogger::new();
        logger.bind_path(&temp.path().join("session.log"))?;
        logger.info("turn", "busy log entry");

        let mut app = busy_app_with_turn().with_logger(logger);
        app.set_input("/log".into());
        app.cursor = app.input.len();
        let action = app.submit_input();
        assert!(matches!(action, Action::None));
        assert!(matches!(app.widget, Some(InteractiveWidget::Logs(_))));
        assert_eq!(app.queued_message_count(), 0);

        let mut uninitialized = test_app();
        let action = uninitialized.handle_slash_command("logs");
        assert!(matches!(action, Action::None));
        assert!(uninitialized.widget.is_none());
        assert!(uninitialized.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Info(text) if text == "No session log file available yet."
        )));
        Ok(())
    }

    #[test]
    fn git_branch_reads_head_for_repo_nested_dir_worktree_and_detached() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let git_dir = dir.path().join(".git");
        std::fs::create_dir(&git_dir)?;
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n")?;
        assert_eq!(git_branch(dir.path()).as_deref(), Some("main"));

        let nested = dir.path().join("src").join("nested");
        std::fs::create_dir_all(&nested)?;
        assert_eq!(git_branch(&nested).as_deref(), Some("main"));

        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/feat/live-branch\n")?;
        assert_eq!(git_branch(&nested).as_deref(), Some("feat/live-branch"));

        std::fs::write(
            git_dir.join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )?;
        assert_eq!(git_branch(dir.path()).as_deref(), Some("HEAD"));

        let worktree = tempfile::tempdir()?;
        let wt_git = dir.path().join(".git").join("worktrees").join("wt1");
        std::fs::create_dir_all(&wt_git)?;
        std::fs::write(wt_git.join("HEAD"), "ref: refs/heads/wt-branch\n")?;
        std::fs::write(
            worktree.path().join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )?;
        assert_eq!(git_branch(worktree.path()).as_deref(), Some("wt-branch"));

        let non_repo = tempfile::tempdir()?;
        assert_eq!(git_branch(non_repo.path()), None);
        assert_eq!(git_branch_label(non_repo.path()), "-");
        Ok(())
    }

    #[test]
    fn status_line_updates_when_git_branch_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let git_dir = dir.path().join(".git");
        std::fs::create_dir(&git_dir)?;
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n")?;

        let settings = Settings::default();
        let mut app = App::new(dir.path(), &settings, SessionRequest::default());
        app.model_id = "test-model".into();
        app.provider_id = "openai-compatible".into();
        app.project_name = "kmet".into();
        assert_eq!(app.branch, "main");

        let backend = TestBackend::new(120, 12);
        let mut terminal = Terminal::new(backend)?;
        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        assert!(buffer_text(terminal.backend().buffer()).contains("· 0% ctx · main"));

        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/feat/new-branch\n")?;
        assert!(app.refresh_branch());
        assert!(!app.refresh_branch());
        assert_eq!(app.branch, "feat/new-branch");

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("· 0% ctx · feat/new-branch"));
        assert!(!text.contains("· 0% ctx · main"));

        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/after-tool\n")?;
        app.on_event_with_parent(
            Evt::ToolEnd(ToolEnd {
                tool_use_id: "tool-1".into(),
                tool_name: "Bash".into(),
                status: ante_protocol_shape::ToolEndStatus::Completed,
                result_json: serde_json::Value::String("Switched to branch".into()),
            }),
            None,
        );
        assert_eq!(app.branch, "after-tool");

        terminal.draw(|frame| ui::draw(frame, &mut app))?;
        assert!(buffer_text(terminal.backend().buffer()).contains("· 0% ctx · after-tool"));
        Ok(())
    }

    #[tokio::test]
    async fn branch_watcher_emits_updates_when_head_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let git_dir = dir.path().join(".git");
        std::fs::create_dir(&git_dir)?;
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n")?;

        let mut watcher = BranchWatcher::spawn(
            dir.path().to_path_buf(),
            "main".to_string(),
            Duration::from_millis(15),
        );

        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/feat/watched\n")?;
        let updated = tokio::time::timeout(Duration::from_secs(2), watcher.receiver.recv())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for branch update"))?;
        assert_eq!(updated.as_deref(), Some("feat/watched"));

        std::fs::remove_dir_all(&git_dir)?;
        let cleared = tokio::time::timeout(Duration::from_secs(2), watcher.receiver.recv())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for cleared branch"))?;
        assert_eq!(cleared.as_deref(), Some("-"));

        watcher.shutdown();
        Ok(())
    }
}
