//! Generalized interactive widgets for slash commands.

use ante_protocol_shape::{Effort, ModelSpec};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::fuzzy::{
    NormalizedField, Query, WEIGHT_METADATA, WEIGHT_SEARCH, WEIGHT_TITLE, WEIGHT_VALUE,
};
use crate::keybindings::{KeyCommand, KeyContext};
use crate::session_store::{SearchHit, SearchQuery, SessionSummary};

/// Identifies which command owns an interactive widget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WidgetTarget {
    PromptCompletion,
    Model,
    Session,
}

/// Where an interactive widget renders on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WidgetPlacement {
    /// Small overlay rendered between the main section and the composer.
    Inline,
    /// Full-pane menu occupying the entire main section.
    MainSection,
    /// Centered read-only modal popup rendered over the frame.
    Popup,
}

/// Async data request triggered when a widget opens or refreshes.
#[derive(Clone, Debug)]
pub(crate) enum WidgetLoad {
    Models,
    Sessions,
    SessionSearch(SearchQuery),
    CommandSearch(SearchQuery),
}

/// Async result delivered back to an open widget.
#[derive(Debug)]
pub(crate) enum WidgetUpdate {
    Models(Result<Vec<ModelSpec>, String>),
    Sessions(Result<Vec<SessionSummary>, String>),
    SessionSearch {
        query: String,
        result: Result<Vec<SearchHit>, String>,
    },
    CommandSearch(Result<Vec<SearchHit>, String>),
}

/// One selectable entry in a [`Picker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PickerItem {
    pub(crate) value: String,
    pub(crate) label: String,
    pub(crate) insert_range: Option<std::ops::Range<usize>>,
    pub(crate) detail: Option<String>,
    pub(crate) active: bool,
    pub(crate) supported_efforts: Option<Vec<Effort>>,
    pub(crate) effort: Option<Effort>,
}

/// Lifecycle state of a [`Picker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PickerState {
    Loading(String),
    Ready,
    Error(String),
}

/// Width specification for a [`BrowserColumn`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColumnWidth {
    Fixed(usize),
    Fill,
}

/// Column definition for a full-pane [`Browser`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BrowserColumn {
    pub(crate) title: String,
    pub(crate) width: ColumnWidth,
}

impl BrowserColumn {
    pub(crate) fn fixed(title: impl Into<String>, width: usize) -> Self {
        Self {
            title: title.into(),
            width: ColumnWidth::Fixed(width),
        }
    }

    pub(crate) fn fill(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            width: ColumnWidth::Fill,
        }
    }
}

/// One selectable row in a full-pane [`Browser`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BrowserItem {
    pub(crate) value: String,
    pub(crate) cells: Vec<String>,
    pub(crate) subtitle: Option<String>,
    pub(crate) detail: Option<String>,
    pub(crate) hover_detail: Option<String>,
    pub(crate) search_text: String,
    pub(crate) active: bool,
}

#[derive(Clone, Debug)]
struct SearchFields {
    fields: Vec<(i32, NormalizedField)>,
}

impl SearchFields {
    fn new() -> Self {
        Self { fields: Vec::new() }
    }

    fn push(&mut self, weight: i32, value: &str) {
        self.fields.push((weight, NormalizedField::new(value)));
    }

    fn score(&self, query: &Query) -> Option<i64> {
        let refs: Vec<(i32, &NormalizedField)> = self
            .fields
            .iter()
            .map(|(weight, field)| (*weight, field))
            .collect();
        query.score_fields(&refs)
    }
}

fn ranked_indices(query: &Query, cache: &[SearchFields]) -> Vec<usize> {
    let mut scored: Vec<(usize, i64)> = cache
        .iter()
        .enumerate()
        .filter_map(|(index, fields)| fields.score(query).map(|score| (index, score)))
        .collect();
    scored.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    scored.into_iter().map(|(index, _)| index).collect()
}

/// Query mode in a [`Browser`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BrowserMode {
    /// Instant client-side filtering over loaded items.
    Filter,
    /// Content or backend search triggered via [`WidgetEvent::Search`].
    Search,
}

/// Lifecycle state of a [`Browser`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BrowserState {
    #[allow(dead_code)]
    Loading(String),
    Ready,
    #[allow(dead_code)]
    Error(String),
}

/// Result of routing a key event to an [`InteractiveWidget`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WidgetEvent {
    None,
    Cancel,
    Select {
        target: WidgetTarget,
        value: String,
        effort: Option<Effort>,
    },
    Archive {
        target: WidgetTarget,
        value: String,
    },
    QueueRemove {
        id: u64,
    },
    QueueRemoveAll,
    McpDisconnect {
        name: String,
    },
    Search {
        target: WidgetTarget,
        query: String,
    },
    CopyPopup(String),
}

/// Active interactive UI widget.
#[derive(Clone, Debug)]
pub(crate) enum InteractiveWidget {
    Picker(Picker),
    Browser(Browser),
    Queue(QueueWidget),
    Mcp(McpWidget),
    Popup(Popup),
    Logs(LogsWidget),
}

impl InteractiveWidget {
    pub(crate) fn placement(&self) -> WidgetPlacement {
        match self {
            Self::Picker(_) | Self::Logs(_) => WidgetPlacement::Inline,
            Self::Browser(_) | Self::Queue(_) | Self::Mcp(_) => WidgetPlacement::MainSection,
            Self::Popup(_) => WidgetPlacement::Popup,
        }
    }

    pub(crate) fn context(&self) -> KeyContext {
        match self {
            Self::Picker(_) => KeyContext::Picker,
            Self::Browser(_) => KeyContext::Browser,
            Self::Queue(_) => KeyContext::Queue,
            Self::Mcp(_) => KeyContext::Mcp,
            Self::Popup(_) | Self::Logs(_) => KeyContext::Popup,
        }
    }

    pub(crate) fn accepts_text_input(&self) -> bool {
        matches!(
            self,
            Self::Picker(picker) if picker.target != WidgetTarget::PromptCompletion
        ) || matches!(self, Self::Browser(_))
    }

    pub(crate) fn apply_command(&mut self, command: &KeyCommand) -> WidgetEvent {
        match self {
            Self::Picker(picker) => picker.apply_command(command),
            Self::Browser(browser) => browser.apply_command(command),
            Self::Queue(queue) => queue.apply_command(command),
            Self::Mcp(mcp) => mcp.apply_command(command),
            Self::Popup(popup) => popup.apply_command(command),
            Self::Logs(logs) => logs.apply_command(command),
        }
    }

    pub(crate) fn apply_commands(&mut self, commands: &[KeyCommand]) -> WidgetEvent {
        for command in commands {
            let event = self.apply_command(command);
            if !matches!(event, WidgetEvent::None) {
                return event;
            }
        }
        WidgetEvent::None
    }

    pub(crate) fn handle_text_input(&mut self, key: KeyEvent) -> WidgetEvent {
        match self {
            Self::Picker(picker) => picker.handle_text_input(key),
            Self::Browser(browser) => browser.handle_text_input(key),
            Self::Queue(_) | Self::Mcp(_) | Self::Popup(_) | Self::Logs(_) => WidgetEvent::None,
        }
    }

    pub(crate) fn desired_height(&self, max_height: u16) -> u16 {
        match self {
            Self::Picker(picker) => picker.desired_height(max_height),
            Self::Logs(logs) => logs.desired_height(max_height),
            Self::Browser(_) | Self::Queue(_) | Self::Mcp(_) | Self::Popup(_) => 0,
        }
    }

    pub(crate) fn scroll_up(&mut self, lines: usize) {
        let delta = -isize::try_from(lines).unwrap_or(isize::MAX);
        match self {
            Self::Popup(popup) => popup.scroll_up(lines),
            Self::Logs(logs) => logs.scroll_up(lines),
            Self::Browser(browser) if matches!(browser.state, BrowserState::Ready) => {
                browser.move_selection(delta);
            }
            Self::Picker(picker) if matches!(picker.state, PickerState::Ready) => {
                picker.move_selection(delta);
            }
            Self::Queue(queue) => queue.scroll_by(lines, false),
            Self::Mcp(mcp) => mcp.scroll_by(lines, false),
            Self::Browser(_) | Self::Picker(_) => {}
        }
    }

    pub(crate) fn scroll_down(&mut self, lines: usize) {
        let delta = isize::try_from(lines).unwrap_or(isize::MAX);
        match self {
            Self::Popup(popup) => popup.scroll_down(lines),
            Self::Logs(logs) => logs.scroll_down(lines),
            Self::Browser(browser) if matches!(browser.state, BrowserState::Ready) => {
                browser.move_selection(delta);
            }
            Self::Picker(picker) if matches!(picker.state, PickerState::Ready) => {
                picker.move_selection(delta);
            }
            Self::Queue(queue) => queue.scroll_by(lines, true),
            Self::Mcp(mcp) => mcp.scroll_by(lines, true),
            Self::Browser(_) | Self::Picker(_) => {}
        }
    }
}

/// One read-only row displayed in a [`Popup`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PopupRow {
    pub(crate) cells: Vec<String>,
    pub(crate) custom: bool,
}

/// Scrollable, read-only modal popup widget.
#[derive(Clone, Debug)]
pub(crate) struct Popup {
    pub(crate) title: String,
    pub(crate) empty_message: String,
    pub(crate) footer_hint: String,
    pub(crate) columns: Vec<BrowserColumn>,
    pub(crate) rows: Vec<PopupRow>,
    pub(crate) scroll: usize,
    pub(crate) page_size: usize,
}

impl Popup {
    const DEFAULT_FOOTER_HINT: &'static str =
        "↑↓/jk scroll · PgUp/PgDn page · g/G top/bottom · y copy · Esc/q close";

    pub(crate) fn new(
        title: impl Into<String>,
        empty_message: impl Into<String>,
        columns: Vec<BrowserColumn>,
        rows: Vec<PopupRow>,
    ) -> Self {
        Self {
            title: title.into(),
            empty_message: empty_message.into(),
            footer_hint: Self::DEFAULT_FOOTER_HINT.into(),
            columns,
            rows,
            scroll: 0,
            page_size: 10,
        }
    }

    pub(crate) fn with_footer_hint(mut self, hint: impl Into<String>) -> Self {
        self.footer_hint = hint.into();
        self
    }

    pub(crate) fn sync_scroll(&mut self, visible_rows: usize) {
        self.page_size = visible_rows.max(1);
        let max_scroll = self.rows.len().saturating_sub(self.page_size);
        self.scroll = self.scroll.min(max_scroll);
    }

    pub(crate) fn copy_text(&self) -> String {
        self.rows
            .iter()
            .map(|row| {
                let cells: Vec<&str> = row.cells.iter().map(String::as_str).collect();
                if cells.len() == 2 {
                    format!("{}: {}", cells[0], cells[1])
                } else {
                    let end = cells
                        .iter()
                        .rposition(|cell| !cell.is_empty())
                        .map_or(0, |index| index + 1);
                    cells[..end].join("\t")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(crate) fn apply_command(&mut self, command: &KeyCommand) -> WidgetEvent {
        match command {
            KeyCommand::Cancel => return WidgetEvent::Cancel,
            KeyCommand::CopyPopup => return WidgetEvent::CopyPopup(self.copy_text()),
            KeyCommand::MoveUp => self.scroll_up(1),
            KeyCommand::MoveDown => self.scroll_down(1),
            KeyCommand::PageUp => self.scroll_up(self.page_size),
            KeyCommand::PageDown => self.scroll_down(self.page_size),
            KeyCommand::Home => self.scroll = 0,
            KeyCommand::End => {
                self.scroll = self.rows.len().saturating_sub(self.page_size);
            }
            _ => {}
        }
        WidgetEvent::None
    }

    #[cfg(test)]
    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> WidgetEvent {
        let bindings = crate::keybindings::KeyBindings::defaults();
        if let Some(resolved) = bindings.resolve(key, KeyContext::Popup) {
            if resolved.context == KeyContext::Global {
                return WidgetEvent::None;
            }
            for command in resolved.commands {
                let event = self.apply_command(command);
                if !matches!(event, WidgetEvent::None) {
                    return event;
                }
            }
            return WidgetEvent::None;
        }
        WidgetEvent::None
    }

    fn scroll_up(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_sub(lines);
    }

    fn scroll_down(&mut self, lines: usize) {
        let max_scroll = self.rows.len().saturating_sub(self.page_size);
        self.scroll = self.scroll.saturating_add(lines).min(max_scroll);
    }
}

/// Full-width inline read-only log viewer widget for `/logs`.
#[derive(Clone, Debug)]
pub(crate) struct LogsWidget {
    pub(crate) log_path: String,
    pub(crate) lines: Vec<String>,
    pub(crate) scroll: usize,
    pub(crate) page_size: usize,
    pub(crate) empty_message: String,
    pub(crate) footer_hint: String,
}

impl LogsWidget {
    const MAX_VISIBLE_LINES: usize = 8;
    const DEFAULT_FOOTER_HINT: &'static str =
        "↑↓/jk scroll · PgUp/PgDn page · g/G top/bottom · y copy path · Esc/q close";

    pub(crate) fn new(log_path: impl Into<String>, lines: Vec<String>) -> Self {
        let scroll = lines.len().saturating_sub(Self::MAX_VISIBLE_LINES);
        Self {
            log_path: log_path.into(),
            lines,
            scroll,
            page_size: Self::MAX_VISIBLE_LINES,
            empty_message: "No log entries yet.".into(),
            footer_hint: Self::DEFAULT_FOOTER_HINT.into(),
        }
    }

    pub(crate) fn desired_height(&self, max_height: u16) -> u16 {
        // Top border + header + log path + visible lines (at least 1 for empty message) + footer.
        let list_rows = self.lines.len().clamp(1, Self::MAX_VISIBLE_LINES);
        let rows = u16::try_from(list_rows + 4).unwrap_or(u16::MAX);
        rows.min(max_height)
    }

    pub(crate) fn sync_scroll(&mut self, visible_rows: usize) {
        self.page_size = visible_rows.max(1);
        let max_scroll = self.lines.len().saturating_sub(self.page_size);
        self.scroll = self.scroll.min(max_scroll);
    }

    pub(crate) fn apply_command(&mut self, command: &KeyCommand) -> WidgetEvent {
        match command {
            KeyCommand::Cancel => return WidgetEvent::Cancel,
            KeyCommand::CopyPopup => return WidgetEvent::CopyPopup(self.log_path.clone()),
            KeyCommand::MoveUp => self.scroll_up(1),
            KeyCommand::MoveDown => self.scroll_down(1),
            KeyCommand::PageUp => self.scroll_up(self.page_size),
            KeyCommand::PageDown => self.scroll_down(self.page_size),
            KeyCommand::Home => self.scroll = 0,
            KeyCommand::End => {
                self.scroll = self.lines.len().saturating_sub(self.page_size);
            }
            _ => {}
        }
        WidgetEvent::None
    }

    fn scroll_up(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_sub(lines);
    }

    fn scroll_down(&mut self, lines: usize) {
        let max_scroll = self.lines.len().saturating_sub(self.page_size);
        self.scroll = self.scroll.saturating_add(lines).min(max_scroll);
    }
}

/// One MCP tool exposed by a server, shown in the `/mcp` detail view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct McpToolItem {
    pub name: String,
    pub qualified_name: String,
    pub description: String,
}

/// One configured enabled MCP server shown by the `/mcp` widget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct McpServerItem {
    pub name: String,
    pub connected: bool,
    pub tools: Vec<McpToolItem>,
}

/// Interactive MCP server list with connection status and a per-server tool detail view.
#[derive(Clone, Debug)]
pub(crate) struct McpWidget {
    pub items: Vec<McpServerItem>,
    pub selected: usize,
    pub scroll: usize,
    pub detail_open: bool,
    pub detail_scroll: usize,
}

impl McpWidget {
    pub(crate) fn new(items: Vec<McpServerItem>) -> Self {
        Self {
            items,
            selected: 0,
            scroll: 0,
            detail_open: false,
            detail_scroll: 0,
        }
    }

    pub(crate) fn set_items(&mut self, items: Vec<McpServerItem>) {
        let previous_name = self.selected_item().map(|item| item.name.clone());
        self.items = items;
        if self.items.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            self.detail_open = false;
            self.detail_scroll = 0;
            return;
        }
        self.selected = previous_name
            .as_ref()
            .and_then(|name| self.items.iter().position(|item| &item.name == name))
            .unwrap_or_else(|| self.selected.min(self.items.len() - 1));
        if previous_name.is_some_and(|name| self.items.iter().all(|item| item.name != name)) {
            self.detail_open = false;
            self.detail_scroll = 0;
        }
    }

    pub(crate) fn selected_item(&self) -> Option<&McpServerItem> {
        self.items.get(self.selected)
    }

    pub(crate) fn sync_scroll(&mut self, viewport_rows: usize) {
        if viewport_rows == 0 || self.items.is_empty() {
            self.scroll = 0;
            return;
        }
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + viewport_rows {
            self.scroll = self.selected + 1 - viewport_rows;
        }
        let max_scroll = self.items.len().saturating_sub(viewport_rows);
        self.scroll = self.scroll.min(max_scroll);
    }

    pub(crate) fn apply_command(&mut self, command: &KeyCommand) -> WidgetEvent {
        match command {
            KeyCommand::Cancel => {
                if self.detail_open {
                    self.detail_open = false;
                    self.detail_scroll = 0;
                    return WidgetEvent::None;
                }
                return WidgetEvent::Cancel;
            }
            KeyCommand::ShowDetails => {
                if self.detail_open {
                    self.detail_open = false;
                    self.detail_scroll = 0;
                } else if !self.items.is_empty() {
                    self.detail_open = true;
                    self.detail_scroll = 0;
                }
            }
            KeyCommand::Disconnect => {
                if self.detail_open
                    && let Some(item) = self.selected_item()
                    && item.connected
                {
                    return WidgetEvent::McpDisconnect {
                        name: item.name.clone(),
                    };
                }
            }
            KeyCommand::MoveUp => {
                if self.detail_open {
                    self.detail_scroll = self.detail_scroll.saturating_sub(1);
                } else {
                    self.move_selection(-1);
                }
            }
            KeyCommand::MoveDown => {
                if self.detail_open {
                    self.detail_scroll = self.detail_scroll.saturating_add(1);
                } else {
                    self.move_selection(1);
                }
            }
            KeyCommand::PageUp => {
                if self.detail_open {
                    self.detail_scroll = self.detail_scroll.saturating_sub(10);
                } else {
                    self.move_selection(-10);
                }
            }
            KeyCommand::PageDown => {
                if self.detail_open {
                    self.detail_scroll = self.detail_scroll.saturating_add(10);
                } else {
                    self.move_selection(10);
                }
            }
            KeyCommand::Home => {
                if self.detail_open {
                    self.detail_scroll = 0;
                } else {
                    self.selected = 0;
                    self.scroll = 0;
                }
            }
            KeyCommand::End => {
                if self.detail_open {
                    self.detail_scroll = usize::MAX;
                } else if !self.items.is_empty() {
                    self.selected = self.items.len() - 1;
                }
            }
            _ => {}
        }
        WidgetEvent::None
    }

    fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let max_index = self.items.len() - 1;
        if delta < 0 {
            self.selected = self.selected.saturating_sub(delta.unsigned_abs());
        } else {
            self.selected = self
                .selected
                .saturating_add(delta.unsigned_abs())
                .min(max_index);
        }
    }

    pub(crate) fn scroll_by(&mut self, lines: usize, down: bool) {
        if self.detail_open {
            if down {
                self.detail_scroll = self.detail_scroll.saturating_add(lines);
            } else {
                self.detail_scroll = self.detail_scroll.saturating_sub(lines);
            }
        } else if down {
            self.move_selection(isize::try_from(lines).unwrap_or(isize::MAX));
        } else {
            self.move_selection(-isize::try_from(lines).unwrap_or(isize::MAX));
        }
    }
}

/// One queued user message shown by the queue widget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueueItem {
    pub(crate) id: u64,
    pub(crate) position: usize,
    pub(crate) preview: String,
    pub(crate) meta: String,
    pub(crate) detail: String,
}

/// User-controlled list of queued messages waiting for the running turn.
#[derive(Clone, Debug)]
pub(crate) struct QueueWidget {
    pub(crate) items: Vec<QueueItem>,
    pub(crate) selected: usize,
    pub(crate) scroll: usize,
    pub(crate) detail_open: bool,
    pub(crate) detail_scroll: usize,
}

impl QueueWidget {
    pub(crate) fn new(items: Vec<QueueItem>) -> Self {
        Self {
            items,
            selected: 0,
            scroll: 0,
            detail_open: false,
            detail_scroll: 0,
        }
    }

    pub(crate) fn set_items(&mut self, items: Vec<QueueItem>) {
        let previous_id = self.selected_item().map(|item| item.id);
        self.items = items;
        if self.items.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            self.detail_open = false;
            self.detail_scroll = 0;
            return;
        }
        self.selected = previous_id
            .and_then(|id| self.items.iter().position(|item| item.id == id))
            .unwrap_or_else(|| self.selected.min(self.items.len() - 1));
        if previous_id.is_some_and(|id| self.items.iter().all(|item| item.id != id)) {
            self.detail_open = false;
            self.detail_scroll = 0;
        }
    }

    pub(crate) fn selected_item(&self) -> Option<&QueueItem> {
        self.items.get(self.selected)
    }

    pub(crate) fn sync_scroll(&mut self, viewport_rows: usize) {
        if viewport_rows == 0 || self.items.is_empty() {
            self.scroll = 0;
            return;
        }
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + viewport_rows {
            self.scroll = self.selected + 1 - viewport_rows;
        }
        let max_scroll = self.items.len().saturating_sub(viewport_rows);
        self.scroll = self.scroll.min(max_scroll);
    }

    pub(crate) fn apply_command(&mut self, command: &KeyCommand) -> WidgetEvent {
        match command {
            KeyCommand::Cancel => {
                if self.detail_open {
                    self.detail_open = false;
                    self.detail_scroll = 0;
                    return WidgetEvent::None;
                }
                return WidgetEvent::Cancel;
            }
            KeyCommand::ShowDetails => {
                if self.detail_open {
                    self.detail_open = false;
                    self.detail_scroll = 0;
                } else if !self.items.is_empty() {
                    self.detail_open = true;
                    self.detail_scroll = 0;
                }
            }
            KeyCommand::QueueRemove => {
                if !self.detail_open
                    && let Some(item) = self.selected_item()
                {
                    return WidgetEvent::QueueRemove { id: item.id };
                }
            }
            KeyCommand::QueueRemoveAll => {
                if !self.detail_open && !self.items.is_empty() {
                    return WidgetEvent::QueueRemoveAll;
                }
            }
            KeyCommand::MoveUp => {
                if self.detail_open {
                    self.detail_scroll = self.detail_scroll.saturating_sub(1);
                } else {
                    self.move_selection(-1);
                }
            }
            KeyCommand::MoveDown => {
                if self.detail_open {
                    self.detail_scroll = self.detail_scroll.saturating_add(1);
                } else {
                    self.move_selection(1);
                }
            }
            KeyCommand::PageUp => {
                if self.detail_open {
                    self.detail_scroll = self.detail_scroll.saturating_sub(10);
                } else {
                    self.move_selection(-10);
                }
            }
            KeyCommand::PageDown => {
                if self.detail_open {
                    self.detail_scroll = self.detail_scroll.saturating_add(10);
                } else {
                    self.move_selection(10);
                }
            }
            KeyCommand::Home => {
                if self.detail_open {
                    self.detail_scroll = 0;
                } else {
                    self.selected = 0;
                    self.scroll = 0;
                }
            }
            KeyCommand::End if !self.detail_open && !self.items.is_empty() => {
                self.selected = self.items.len() - 1;
            }
            _ => {}
        }
        WidgetEvent::None
    }

    fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let max_index = self.items.len() - 1;
        if delta < 0 {
            self.selected = self.selected.saturating_sub(delta.unsigned_abs());
        } else {
            self.selected = self
                .selected
                .saturating_add(delta.unsigned_abs())
                .min(max_index);
        }
    }

    pub(crate) fn scroll_by(&mut self, lines: usize, down: bool) {
        if self.detail_open {
            if down {
                self.detail_scroll = self.detail_scroll.saturating_add(lines);
            } else {
                self.detail_scroll = self.detail_scroll.saturating_sub(lines);
            }
        } else if down {
            self.move_selection(isize::try_from(lines).unwrap_or(isize::MAX));
        } else {
            self.move_selection(-isize::try_from(lines).unwrap_or(isize::MAX));
        }
    }
}

/// Filterable, keyboard-navigable list picker shared by slash commands.
#[derive(Clone, Debug)]
pub(crate) struct Picker {
    pub(crate) target: WidgetTarget,
    pub(crate) title: String,
    pub(crate) empty_message: String,
    pub(crate) filter: String,
    pub(crate) items: Vec<PickerItem>,
    pub(crate) filtered: Vec<usize>,
    pub(crate) selected: usize,
    pub(crate) selection_active: bool,
    pub(crate) scroll: usize,
    pub(crate) state: PickerState,
    pub(crate) effort_slider_enabled: bool,
    pub(crate) effort_preferred: Option<Effort>,
    pub(crate) effort: Option<EffortSlider>,
    /// Horizontal column where prompt completion text should start.
    pub(crate) prompt_indent: u16,
    search_cache: Vec<SearchFields>,
}

/// Horizontal effort slider shown in the model picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EffortSlider {
    pub(crate) levels: Vec<Effort>,
    pub(crate) selected: usize,
}

impl EffortSlider {
    #[must_use]
    pub(crate) fn selected_effort(&self) -> Option<Effort> {
        self.levels.get(self.selected).copied()
    }
}

impl Picker {
    const MAX_VISIBLE_ROWS: usize = 8;

    pub(crate) fn loading(
        target: WidgetTarget,
        title: impl Into<String>,
        empty_message: impl Into<String>,
        loading_message: impl Into<String>,
    ) -> Self {
        Self {
            target,
            title: title.into(),
            empty_message: empty_message.into(),
            filter: String::new(),
            items: Vec::new(),
            filtered: Vec::new(),
            selected: 0,
            selection_active: true,
            scroll: 0,
            state: PickerState::Loading(loading_message.into()),
            effort_slider_enabled: false,
            effort_preferred: None,
            effort: None,
            prompt_indent: 0,
            search_cache: Vec::new(),
        }
    }

    pub(crate) fn with_prompt_indent(mut self, indent: u16) -> Self {
        self.prompt_indent = indent;
        self
    }

    pub(crate) fn without_initial_selection(mut self) -> Self {
        self.selection_active = false;
        self
    }

    pub(crate) fn with_effort_slider(mut self, current: Option<Effort>) -> Self {
        self.effort_slider_enabled = true;
        self.effort_preferred = current;
        self.sync_effort();
        self
    }

    pub(crate) fn ready(
        target: WidgetTarget,
        title: impl Into<String>,
        empty_message: impl Into<String>,
        items: Vec<PickerItem>,
    ) -> Self {
        let mut picker = Self::loading(target, title, empty_message, String::new());
        picker.set_items(items);
        picker
    }

    pub(crate) fn set_items(&mut self, items: Vec<PickerItem>) {
        self.items = items;
        self.search_cache = self
            .items
            .iter()
            .map(|item| {
                let mut fields = SearchFields::new();
                fields.push(WEIGHT_TITLE, &item.label);
                fields.push(WEIGHT_VALUE, &item.value);
                if let Some(detail) = &item.detail {
                    fields.push(WEIGHT_METADATA, detail);
                }
                fields
            })
            .collect();
        self.state = PickerState::Ready;
        self.apply_filter(true);
    }

    pub(crate) fn set_error(&mut self, error: impl Into<String>) {
        self.state = PickerState::Error(error.into());
    }

    #[allow(dead_code)]
    pub(crate) fn selected_item(&self) -> Option<&PickerItem> {
        self.filtered
            .get(self.selected)
            .and_then(|&index| self.items.get(index))
    }

    pub(crate) fn desired_height(&self, max_height: u16) -> u16 {
        let rows = if self.target == WidgetTarget::PromptCompletion {
            match &self.state {
                PickerState::Loading(_) | PickerState::Error(_) => 3,
                PickerState::Ready => {
                    let list_rows = self.filtered.len().clamp(1, Self::MAX_VISIBLE_ROWS);
                    u16::try_from(list_rows.saturating_add(2)).unwrap_or(u16::MAX)
                }
            }
        } else {
            match &self.state {
                PickerState::Loading(_) | PickerState::Error(_) => 3,
                PickerState::Ready => {
                    // Top border + header + filter line + list rows (at least 1 for empty message).
                    let list_rows = self.filtered.len().clamp(1, Self::MAX_VISIBLE_ROWS);
                    let slider = usize::from(self.effort.is_some());
                    u16::try_from(list_rows + 3 + slider).unwrap_or(u16::MAX)
                }
            }
        };
        rows.min(max_height)
    }

    pub(crate) fn sync_scroll(&mut self, viewport_rows: usize) {
        if viewport_rows == 0 || self.filtered.is_empty() {
            self.scroll = 0;
            return;
        }
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + viewport_rows {
            self.scroll = self.selected + 1 - viewport_rows;
        }
        let max_scroll = self.filtered.len().saturating_sub(viewport_rows);
        self.scroll = self.scroll.min(max_scroll);
    }

    pub(crate) fn apply_command(&mut self, command: &KeyCommand) -> WidgetEvent {
        if matches!(command, KeyCommand::Cancel) {
            return WidgetEvent::Cancel;
        }
        if !matches!(self.state, PickerState::Ready) {
            return WidgetEvent::None;
        }
        match command {
            KeyCommand::MoveUp => self.move_selection(-1),
            KeyCommand::MoveDown => self.move_selection(1),
            KeyCommand::PageUp => self.move_selection(-5),
            KeyCommand::PageDown => self.move_selection(5),
            KeyCommand::Home => {
                self.selected = 0;
                self.scroll = 0;
                self.sync_effort();
            }
            KeyCommand::End => {
                if !self.filtered.is_empty() {
                    self.selected = self.filtered.len() - 1;
                    self.sync_effort();
                }
            }
            KeyCommand::MoveLeft => self.move_effort(-1),
            KeyCommand::MoveRight => self.move_effort(1),
            KeyCommand::Accept => {
                if let Some(&item_index) = self.filtered.get(self.selected)
                    && let Some(item) = self.items.get(item_index)
                {
                    return WidgetEvent::Select {
                        target: self.target,
                        value: item.value.clone(),
                        effort: self.effort.as_ref().and_then(EffortSlider::selected_effort),
                    };
                }
            }
            KeyCommand::DeleteQueryChar => {
                self.filter.pop();
                self.apply_filter(false);
            }
            KeyCommand::ClearQuery => {
                self.filter.clear();
                self.apply_filter(true);
            }
            _ => {}
        }
        WidgetEvent::None
    }

    pub(crate) fn handle_text_input(&mut self, key: KeyEvent) -> WidgetEvent {
        if !matches!(self.state, PickerState::Ready) {
            return WidgetEvent::None;
        }
        if !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && let KeyCode::Char(ch) = key.code
        {
            self.filter.push(ch);
            self.apply_filter(false);
        }
        WidgetEvent::None
    }

    #[cfg(test)]
    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> WidgetEvent {
        let bindings = crate::keybindings::KeyBindings::defaults();
        if let Some(resolved) = bindings.resolve(key, KeyContext::Picker) {
            if resolved.context == KeyContext::Global {
                return WidgetEvent::None;
            }
            for command in resolved.commands {
                let event = self.apply_command(command);
                if !matches!(event, WidgetEvent::None) {
                    return event;
                }
            }
            return WidgetEvent::None;
        }
        self.handle_text_input(key)
    }

    fn move_selection(&mut self, delta: isize) {
        if self.filtered.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let max_index = self.filtered.len() - 1;
        if delta < 0 {
            self.selected = self.selected.saturating_sub(delta.unsigned_abs());
        } else {
            self.selected = self
                .selected
                .saturating_add(delta.unsigned_abs())
                .min(max_index);
        }
        self.sync_effort();
    }

    fn move_effort(&mut self, delta: isize) {
        let Some(slider) = self.effort.as_mut() else {
            return;
        };
        let max_index = slider.levels.len().saturating_sub(1);
        if delta < 0 {
            slider.selected = slider.selected.saturating_sub(delta.unsigned_abs());
        } else {
            slider.selected = slider
                .selected
                .saturating_add(delta.unsigned_abs())
                .min(max_index);
        }
        self.effort_preferred = slider.selected_effort();
    }

    fn sync_effort(&mut self) {
        if !self.effort_slider_enabled {
            self.effort = None;
            return;
        }
        let Some(item) = self
            .filtered
            .get(self.selected)
            .and_then(|&index| self.items.get(index))
        else {
            self.effort = None;
            return;
        };
        let levels = match &item.supported_efforts {
            Some(levels) if levels.is_empty() => Vec::new(),
            Some(levels) => {
                let mut levels = levels.clone();
                levels.sort();
                levels.dedup();
                levels
            }
            None => Effort::ALL.to_vec(),
        };
        if levels.is_empty() {
            self.effort = None;
            return;
        }
        let desired = self
            .effort_preferred
            .or(item.effort)
            .unwrap_or(Effort::Medium);
        let selected = levels
            .iter()
            .rposition(|&level| level <= desired)
            .unwrap_or(0);
        self.effort = Some(EffortSlider { levels, selected });
    }

    fn apply_filter(&mut self, prefer_active: bool) {
        let previous = self.filtered.get(self.selected).copied();
        let query = Query::parse(&self.filter);
        self.filtered = if query.is_empty() {
            (0..self.items.len()).collect()
        } else {
            ranked_indices(&query, &self.search_cache)
        };
        if self.filtered.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let active_pos = self
            .filtered
            .iter()
            .position(|&index| self.items.get(index).is_some_and(|item| item.active));
        if prefer_active && let Some(active_pos) = active_pos {
            self.selected = active_pos;
        } else if let Some(previous) = previous
            && let Some(position) = self.filtered.iter().position(|&index| index == previous)
        {
            self.selected = position;
        } else if let Some(active_pos) = active_pos {
            self.selected = active_pos;
        } else {
            self.selected = self.selected.min(self.filtered.len() - 1);
        }
        self.sync_scroll(Self::MAX_VISIBLE_ROWS);
        self.sync_effort();
    }
}

/// Full-pane, multi-column list browser with instant filtering and optional content search.
#[derive(Clone, Debug)]
pub(crate) struct Browser {
    pub(crate) target: WidgetTarget,
    pub(crate) title: String,
    pub(crate) empty_message: String,
    pub(crate) search_empty_message: String,
    pub(crate) columns: Vec<BrowserColumn>,
    pub(crate) supports_search: bool,
    pub(crate) mode: BrowserMode,
    pub(crate) query: String,
    pub(crate) items: Vec<BrowserItem>,
    pub(crate) search_items: Vec<BrowserItem>,
    pub(crate) filtered: Vec<usize>,
    pub(crate) selected: usize,
    pub(crate) scroll: usize,
    pub(crate) state: BrowserState,
    pub(crate) search_error: Option<String>,
    pub(crate) hovered: Option<String>,
    pub(crate) row_bounds: Vec<(String, u16, u16)>,
    search_cache: Vec<SearchFields>,
}

impl Browser {
    pub(crate) fn new(
        target: WidgetTarget,
        title: impl Into<String>,
        empty_message: impl Into<String>,
        search_empty_message: impl Into<String>,
        columns: Vec<BrowserColumn>,
        supports_search: bool,
        items: Vec<BrowserItem>,
    ) -> Self {
        let mut browser = Self {
            target,
            title: title.into(),
            empty_message: empty_message.into(),
            search_empty_message: search_empty_message.into(),
            columns,
            supports_search,
            mode: BrowserMode::Filter,
            query: String::new(),
            items: Vec::new(),
            search_items: Vec::new(),
            filtered: Vec::new(),
            selected: 0,
            scroll: 0,
            state: BrowserState::Ready,
            search_error: None,
            hovered: None,
            row_bounds: Vec::new(),
            search_cache: Vec::new(),
        };
        browser.set_items(items);
        browser
    }

    pub(crate) fn loading(
        target: WidgetTarget,
        title: impl Into<String>,
        empty_message: impl Into<String>,
        search_empty_message: impl Into<String>,
        columns: Vec<BrowserColumn>,
        supports_search: bool,
        message: impl Into<String>,
    ) -> Self {
        let mut browser = Self::new(
            target,
            title,
            empty_message,
            search_empty_message,
            columns,
            supports_search,
            Vec::new(),
        );
        browser.state = BrowserState::Loading(message.into());
        browser
    }

    pub(crate) fn set_loading(&mut self, message: impl Into<String>) {
        self.state = BrowserState::Loading(message.into());
    }

    pub(crate) fn set_error(&mut self, error: impl Into<String>) {
        self.state = BrowserState::Error(error.into());
    }

    pub(crate) fn with_initial_query(mut self, query: impl Into<String>) -> Self {
        let query = query.into();
        if !query.is_empty() {
            self.query = query;
            self.apply_filter(false);
        }
        self
    }

    pub(crate) fn set_items(&mut self, items: Vec<BrowserItem>) {
        self.items = items;
        self.search_cache = self
            .items
            .iter()
            .map(|item| {
                let mut fields = SearchFields::new();
                fields.push(WEIGHT_VALUE, &item.value);
                for (index, cell) in item.cells.iter().enumerate() {
                    fields.push(
                        if index == 0 {
                            WEIGHT_TITLE
                        } else {
                            WEIGHT_METADATA
                        },
                        cell,
                    );
                }
                if let Some(subtitle) = &item.subtitle {
                    fields.push(WEIGHT_METADATA, subtitle);
                }
                if let Some(detail) = &item.detail {
                    fields.push(WEIGHT_METADATA, detail);
                }
                if !item.search_text.is_empty() {
                    fields.push(WEIGHT_SEARCH, &item.search_text);
                }
                fields
            })
            .collect();
        self.state = BrowserState::Ready;
        self.apply_filter(true);
    }

    pub(crate) fn set_search_results(&mut self, items: Vec<BrowserItem>) {
        self.search_items = items;
        self.search_error = None;
        self.selected = 0;
        self.scroll = 0;
    }

    pub(crate) fn set_search_error(&mut self, error: impl Into<String>) {
        self.search_items.clear();
        self.search_error = Some(error.into());
        self.selected = 0;
        self.scroll = 0;
    }

    pub(crate) fn is_showing_search_results(&self) -> bool {
        self.mode == BrowserMode::Search && !self.query.trim().is_empty()
    }

    pub(crate) fn visible_len(&self) -> usize {
        if self.is_showing_search_results() {
            self.search_items.len()
        } else {
            self.filtered.len()
        }
    }

    pub(crate) fn visible_item(&self, position: usize) -> Option<&BrowserItem> {
        if self.is_showing_search_results() {
            self.search_items.get(position)
        } else {
            self.filtered
                .get(position)
                .and_then(|&index| self.items.get(index))
        }
    }

    pub(crate) fn selected_item(&self) -> Option<&BrowserItem> {
        self.visible_item(self.selected)
    }

    pub(crate) fn update_hover(&mut self, _column: u16, row: u16) {
        self.hovered = self
            .row_bounds
            .iter()
            .find(|(_, top, bottom)| row >= *top && row < *bottom)
            .map(|(value, _, _)| value.clone());
    }

    pub(crate) fn hovered_item(&self) -> Option<&BrowserItem> {
        let hovered = self.hovered.as_deref()?;
        if !self.row_bounds.iter().any(|(value, _, _)| value == hovered) {
            return None;
        }
        self.items
            .iter()
            .chain(self.search_items.iter())
            .find(|item| item.value == hovered)
    }

    pub(crate) fn sync_scroll(&mut self, viewport_items: usize) {
        let count = self.visible_len();
        if viewport_items == 0 || count == 0 {
            self.scroll = 0;
            return;
        }
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + viewport_items {
            self.scroll = self.selected + 1 - viewport_items;
        }
        let max_scroll = count.saturating_sub(viewport_items);
        self.scroll = self.scroll.min(max_scroll);
    }

    pub(crate) fn apply_command(&mut self, command: &KeyCommand) -> WidgetEvent {
        if matches!(command, KeyCommand::Cancel) {
            return WidgetEvent::Cancel;
        }
        if !matches!(self.state, BrowserState::Ready) {
            return WidgetEvent::None;
        }
        match command {
            KeyCommand::Archive | KeyCommand::DeleteSelected => {
                if self.target == WidgetTarget::Session
                    && let Some(item) = self.selected_item()
                {
                    return WidgetEvent::Archive {
                        target: self.target,
                        value: item.value.clone(),
                    };
                }
            }
            KeyCommand::ToggleSearch => return self.toggle_mode(),
            KeyCommand::MoveUp => self.move_selection(-1),
            KeyCommand::MoveDown => self.move_selection(1),
            KeyCommand::PageUp => self.move_selection(-10),
            KeyCommand::PageDown => self.move_selection(10),
            KeyCommand::Home => {
                self.selected = 0;
                self.scroll = 0;
            }
            KeyCommand::End => {
                let count = self.visible_len();
                if count > 0 {
                    self.selected = count - 1;
                }
            }
            KeyCommand::Accept => {
                if let Some(item) = self.selected_item() {
                    return WidgetEvent::Select {
                        target: self.target,
                        value: item.value.clone(),
                        effort: None,
                    };
                }
            }
            KeyCommand::DeleteQueryChar => {
                self.query.pop();
                return self.on_query_changed();
            }
            KeyCommand::ClearQuery => return self.clear_query(),
            _ => {}
        }
        WidgetEvent::None
    }

    pub(crate) fn handle_text_input(&mut self, key: KeyEvent) -> WidgetEvent {
        if !matches!(self.state, BrowserState::Ready) {
            return WidgetEvent::None;
        }
        if !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && let KeyCode::Char(ch) = key.code
        {
            self.query.push(ch);
            return self.on_query_changed();
        }
        WidgetEvent::None
    }

    #[cfg(test)]
    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> WidgetEvent {
        let bindings = crate::keybindings::KeyBindings::defaults();
        if let Some(resolved) = bindings.resolve(key, KeyContext::Browser) {
            if resolved.context == KeyContext::Global {
                return WidgetEvent::None;
            }
            for command in resolved.commands {
                let event = self.apply_command(command);
                if !matches!(event, WidgetEvent::None) {
                    return event;
                }
            }
            return WidgetEvent::None;
        }
        self.handle_text_input(key)
    }

    fn toggle_mode(&mut self) -> WidgetEvent {
        self.mode = match self.mode {
            BrowserMode::Filter => BrowserMode::Search,
            BrowserMode::Search => BrowserMode::Filter,
        };
        self.search_error = None;
        match self.mode {
            BrowserMode::Filter => {
                self.apply_filter(self.query.trim().is_empty());
                WidgetEvent::None
            }
            BrowserMode::Search => {
                if self.query.trim().is_empty() {
                    self.search_items.clear();
                    self.apply_filter(true);
                    WidgetEvent::None
                } else {
                    WidgetEvent::Search {
                        target: self.target,
                        query: self.query.clone(),
                    }
                }
            }
        }
    }

    fn clear_query(&mut self) -> WidgetEvent {
        self.query.clear();
        self.search_items.clear();
        self.search_error = None;
        self.apply_filter(true);
        WidgetEvent::None
    }

    fn on_query_changed(&mut self) -> WidgetEvent {
        match self.mode {
            BrowserMode::Filter => {
                self.apply_filter(false);
                WidgetEvent::None
            }
            BrowserMode::Search => {
                if self.query.trim().is_empty() {
                    self.search_items.clear();
                    self.search_error = None;
                    self.apply_filter(true);
                    WidgetEvent::None
                } else {
                    WidgetEvent::Search {
                        target: self.target,
                        query: self.query.clone(),
                    }
                }
            }
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let count = self.visible_len();
        if count == 0 {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let max_index = count - 1;
        if delta < 0 {
            self.selected = self.selected.saturating_sub(delta.unsigned_abs());
        } else {
            self.selected = self
                .selected
                .saturating_add(delta.unsigned_abs())
                .min(max_index);
        }
    }

    fn apply_filter(&mut self, prefer_active: bool) {
        let previous = self.filtered.get(self.selected).copied();
        let query = Query::parse(&self.query);
        self.filtered = if query.is_empty() {
            (0..self.items.len()).collect()
        } else {
            ranked_indices(&query, &self.search_cache)
        };
        if self.filtered.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let active_pos = self
            .filtered
            .iter()
            .position(|&index| self.items.get(index).is_some_and(|item| item.active));
        if prefer_active && let Some(active_pos) = active_pos {
            self.selected = active_pos;
        } else if let Some(previous) = previous
            && let Some(position) = self.filtered.iter().position(|&index| index == previous)
        {
            self.selected = position;
        } else if let Some(active_pos) = active_pos {
            self.selected = active_pos;
        } else {
            self.selected = self.selected.min(self.filtered.len() - 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn sample_items() -> Vec<PickerItem> {
        vec![
            PickerItem {
                value: "gpt-4.1".into(),
                label: "gpt-4.1".into(),
                detail: Some("128k ctx".into()),
                active: false,
                supported_efforts: None,
                effort: None,
                insert_range: None,
            },
            PickerItem {
                value: "claude-sonnet-4".into(),
                label: "claude-sonnet-4".into(),
                detail: Some("Claude Sonnet 4 · 200k ctx".into()),
                active: true,
                supported_efforts: None,
                effort: None,
                insert_range: None,
            },
            PickerItem {
                value: "gemini-2.5-pro".into(),
                label: "gemini-2.5-pro".into(),
                detail: Some("1000k ctx".into()),
                active: false,
                supported_efforts: None,
                effort: None,
                insert_range: None,
            },
        ]
    }

    fn sample_browser_items() -> Vec<BrowserItem> {
        vec![
            BrowserItem {
                value: "s1".into(),
                cells: vec!["Fix cursor color".into(), "2026-12-18 10:00".into()],
                subtitle: None,
                detail: Some("id: s1 · master".into()),
                hover_detail: None,
                search_text: "cursor theme".into(),
                active: false,
            },
            BrowserItem {
                value: "s2".into(),
                cells: vec!["Add session browser".into(), "2026-12-18 12:00".into()],
                subtitle: None,
                detail: Some("id: s2 · main".into()),
                hover_detail: None,
                search_text: "session widget".into(),
                active: true,
            },
        ]
    }

    fn picker_item(value: &str, label: &str, detail: Option<&str>, active: bool) -> PickerItem {
        PickerItem {
            value: value.into(),
            label: label.into(),
            detail: detail.map(ToOwned::to_owned),
            active,
            supported_efforts: None,
            effort: None,
            insert_range: None,
        }
    }

    fn browser_item(
        value: &str,
        title: &str,
        detail: Option<&str>,
        search_text: &str,
        active: bool,
    ) -> BrowserItem {
        BrowserItem {
            value: value.into(),
            cells: vec![title.into(), "2026-12-18 10:00".into()],
            subtitle: None,
            detail: detail.map(ToOwned::to_owned),
            hover_detail: None,
            search_text: search_text.into(),
            active,
        }
    }

    #[test]
    fn picker_fuzzy_ranking_prefers_exact_and_prefix_title_over_metadata() {
        let items = vec![
            picker_item(
                "detail",
                "other",
                Some("gpt metadata from a very long detail field"),
                false,
            ),
            picker_item("prefix", "gpt-4.1", Some("128k ctx"), false),
            picker_item(
                "exact",
                "gpt",
                Some("long detail that must not outrank the title"),
                false,
            ),
        ];
        let mut picker = Picker::ready(WidgetTarget::Model, "Select model", "No models", items);
        for ch in "gpt".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        let ordered: Vec<&str> = picker
            .filtered
            .iter()
            .filter_map(|&index| picker.items.get(index).map(|item| item.value.as_str()))
            .collect();
        assert_eq!(ordered, vec!["exact", "prefix", "detail"]);
    }

    #[test]
    fn picker_fuzzy_handles_subsequence_typo_multi_term_and_punctuation() {
        let items = vec![
            picker_item("claude", "Claude-Sonnet-4", Some("200k ctx"), false),
            picker_item("gemini", "Gemini-2.5-Pro", Some("1000k ctx"), false),
            picker_item("gpt", "gpt-4.1", Some("128k ctx"), false),
        ];
        let mut picker = Picker::ready(WidgetTarget::Model, "Select model", "No models", items);
        for ch in "clsn".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            picker.selected_item().map(|item| item.value.as_str()),
            Some("claude")
        );
        picker.filter.clear();
        for ch in "cluade".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            picker.selected_item().map(|item| item.value.as_str()),
            Some("claude")
        );
        picker.filter.clear();
        for ch in "gemini pro".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            picker.selected_item().map(|item| item.value.as_str()),
            Some("gemini")
        );
        picker.filter.clear();
        for ch in "-_/".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(picker.filtered, vec![0, 1, 2]);
        picker.filter.clear();
        for ch in "not-found".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(picker.filtered.len(), 0);
        assert_eq!(picker.selected, 0);
    }

    #[test]
    fn picker_preserves_selected_item_across_ranking_and_navigation() {
        let items = vec![
            picker_item("alpha-long", "alpha-long", None, true),
            picker_item("a", "a", None, false),
            picker_item("beta", "beta", None, false),
        ];
        let mut picker = Picker::ready(WidgetTarget::Model, "Select model", "No models", items);
        assert_eq!(
            picker.selected_item().map(|item| item.value.as_str()),
            Some("alpha-long")
        );
        for ch in "a".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(picker.filtered, vec![1, 0, 2]);
        assert_eq!(
            picker.selected_item().map(|item| item.value.as_str()),
            Some("alpha-long")
        );
        assert_eq!(picker.selected, 1);
        picker.handle_key(key(KeyCode::Up));
        assert_eq!(picker.selected, 0);
        assert_eq!(
            picker.selected_item().map(|item| item.value.as_str()),
            Some("a")
        );
        assert_eq!(
            picker.handle_key(key(KeyCode::Enter)),
            WidgetEvent::Select {
                target: WidgetTarget::Model,
                value: "a".into(),
                effort: None,
            }
        );
    }

    #[test]
    fn widget_ranking_is_stable_for_equal_scores() {
        let items = vec![
            picker_item("one", "same", None, false),
            picker_item("two", "same", None, false),
            picker_item("three", "same", None, false),
        ];
        let mut picker = Picker::ready(WidgetTarget::Model, "Select model", "No models", items);
        for ch in "same".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(picker.filtered, vec![0, 1, 2]);
    }

    #[test]
    fn browser_fuzzy_ranks_title_and_preserves_selected_item() {
        let items = vec![
            browser_item("search", "Unrelated", Some("metadata"), "target", true),
            browser_item("exact", "Target", None, "", false),
            browser_item("prefix", "TargetZX", None, "", false),
        ];
        let mut browser = Browser::new(
            WidgetTarget::Session,
            "Sessions",
            "No sessions",
            "No matching content",
            vec![BrowserColumn::fill("Name")],
            true,
            items,
        );
        assert_eq!(
            browser.selected_item().map(|item| item.value.as_str()),
            Some("search")
        );
        for ch in "target".chars() {
            browser.handle_key(key(KeyCode::Char(ch)));
        }
        let ordered: Vec<&str> = browser
            .filtered
            .iter()
            .filter_map(|&index| browser.items.get(index).map(|item| item.value.as_str()))
            .collect();
        assert_eq!(ordered, vec!["exact", "prefix", "search"]);
        assert_eq!(
            browser.selected_item().map(|item| item.value.as_str()),
            Some("search")
        );
        assert_eq!(browser.selected, 2);
        browser.handle_key(key(KeyCode::Up));
        assert_eq!(
            browser.selected_item().map(|item| item.value.as_str()),
            Some("prefix")
        );
        browser.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(browser.filtered, vec![0, 1, 2]);
        assert_eq!(
            browser.selected_item().map(|item| item.value.as_str()),
            Some("search")
        );
        for ch in "--__".chars() {
            browser.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(browser.filtered, vec![0, 1, 2]);
        browser.query.clear();
        for ch in "zzzz".chars() {
            browser.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(browser.visible_len(), 0);
        assert_eq!(browser.selected, 0);
    }

    #[test]
    fn picker_preselects_active_item_and_selects_on_enter() {
        let mut picker = Picker::ready(
            WidgetTarget::Model,
            "Select model",
            "No models",
            sample_items(),
        );
        assert_eq!(picker.selected, 1);

        picker.handle_key(key(KeyCode::Down));
        assert_eq!(picker.selected, 2);

        let event = picker.handle_key(key(KeyCode::Enter));
        assert_eq!(
            event,
            WidgetEvent::Select {
                target: WidgetTarget::Model,
                value: "gemini-2.5-pro".into(),
                effort: None,
            }
        );
    }

    #[test]
    fn picker_effort_slider_clamps_adjusts_and_hides_without_levels() {
        let mut picker = Picker::loading(
            WidgetTarget::Model,
            "Select model",
            "No models",
            "Loading...",
        )
        .with_effort_slider(None);
        picker.set_items(vec![
            PickerItem {
                value: "a".into(),
                label: "a".into(),
                detail: None,
                active: true,
                supported_efforts: Some(vec![Effort::Low, Effort::High]),
                effort: Some(Effort::Medium),
                insert_range: None,
            },
            PickerItem {
                value: "b".into(),
                label: "b".into(),
                detail: None,
                active: false,
                supported_efforts: Some(Vec::new()),
                effort: None,
                insert_range: None,
            },
            PickerItem {
                value: "c".into(),
                label: "c".into(),
                detail: None,
                active: false,
                supported_efforts: Some(vec![Effort::Medium, Effort::High]),
                effort: None,
                insert_range: None,
            },
        ]);
        assert_eq!(
            picker.effort.as_ref().map(|slider| slider.levels.clone()),
            Some(vec![Effort::Low, Effort::High])
        );
        assert_eq!(
            picker
                .effort
                .as_ref()
                .and_then(EffortSlider::selected_effort),
            Some(Effort::Low)
        );

        picker.handle_key(key(KeyCode::Right));
        assert_eq!(
            picker
                .effort
                .as_ref()
                .and_then(EffortSlider::selected_effort),
            Some(Effort::High)
        );
        picker.handle_key(key(KeyCode::Right));
        assert_eq!(
            picker
                .effort
                .as_ref()
                .and_then(EffortSlider::selected_effort),
            Some(Effort::High)
        );
        assert_eq!(
            picker.handle_key(key(KeyCode::Enter)),
            WidgetEvent::Select {
                target: WidgetTarget::Model,
                value: "a".into(),
                effort: Some(Effort::High),
            }
        );

        picker.handle_key(key(KeyCode::Down));
        assert!(picker.effort.is_none());
        assert_eq!(
            picker.handle_key(key(KeyCode::Enter)),
            WidgetEvent::Select {
                target: WidgetTarget::Model,
                value: "b".into(),
                effort: None,
            }
        );

        picker.handle_key(key(KeyCode::Down));
        assert_eq!(
            picker
                .effort
                .as_ref()
                .and_then(EffortSlider::selected_effort),
            Some(Effort::High)
        );
    }

    #[test]
    fn picker_effort_slider_defaults_to_middle_supported_level() {
        let mut picker = Picker::loading(
            WidgetTarget::Model,
            "Select model",
            "No models",
            "Loading...",
        )
        .with_effort_slider(None);
        picker.set_items(vec![PickerItem {
            value: "d".into(),
            label: "d".into(),
            detail: None,
            active: true,
            supported_efforts: Some(vec![Effort::Medium, Effort::High]),
            effort: None,
            insert_range: None,
        }]);
        assert_eq!(
            picker
                .effort
                .as_ref()
                .and_then(EffortSlider::selected_effort),
            Some(Effort::Medium)
        );
    }

    #[test]
    fn large_widget_lists_filter_within_budget() {
        let long_detail = "metadata ".repeat(30);
        let picker_items: Vec<PickerItem> = (0..2000)
            .map(|index| {
                picker_item(
                    &format!("model-{index}"),
                    &format!("Model {index}"),
                    Some(&long_detail),
                    index == 1234,
                )
            })
            .collect();
        let mut picker = Picker::ready(
            WidgetTarget::Model,
            "Select model",
            "No models",
            picker_items,
        );
        let started = std::time::Instant::now();
        for ch in "mod1234".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        let elapsed = started.elapsed();
        assert!(picker.filtered.contains(&1234));
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "picker filtering took {elapsed:?}"
        );

        let browser_items: Vec<BrowserItem> = (0..1000)
            .map(|index| {
                browser_item(
                    &format!("session-{index}"),
                    &format!("Session {index}"),
                    Some(&long_detail),
                    &format!("search {index}"),
                    index == 321,
                )
            })
            .collect();
        let mut browser = Browser::new(
            WidgetTarget::Session,
            "Sessions",
            "No sessions",
            "No matching content",
            vec![BrowserColumn::fill("Name")],
            true,
            browser_items,
        );
        let started = std::time::Instant::now();
        for ch in "sess321".chars() {
            browser.handle_key(key(KeyCode::Char(ch)));
        }
        let elapsed = started.elapsed();
        assert_eq!(
            browser.selected_item().map(|item| item.value.as_str()),
            Some("session-321")
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "browser filtering took {elapsed:?}"
        );
    }

    #[test]
    fn picker_filters_case_insensitively_and_cancels_on_escape() {
        let mut picker = Picker::ready(
            WidgetTarget::Model,
            "Select model",
            "No models",
            sample_items(),
        );
        for ch in "SONNET".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(picker.filtered, vec![1]);
        assert_eq!(picker.selected, 0);

        let event = picker.handle_key(key(KeyCode::Esc));
        assert_eq!(event, WidgetEvent::Cancel);
    }

    #[test]
    fn loading_picker_ignores_enter_but_cancels_on_ctrl_c() {
        let mut picker = Picker::loading(
            WidgetTarget::Model,
            "Select model",
            "No models",
            "Loading...",
        );
        assert_eq!(picker.handle_key(key(KeyCode::Enter)), WidgetEvent::None);
        assert_eq!(
            picker.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            WidgetEvent::Cancel
        );
    }

    #[test]
    fn browser_filters_and_toggles_content_search_mode() {
        let mut browser = Browser::new(
            WidgetTarget::Session,
            "Sessions",
            "No sessions",
            "No matching content",
            vec![
                BrowserColumn::fill("Name"),
                BrowserColumn::fixed("Created", 16),
            ],
            true,
            sample_browser_items(),
        );
        assert_eq!(browser.selected, 1);

        for ch in "cursor".chars() {
            assert_eq!(
                browser.handle_key(key(KeyCode::Char(ch))),
                WidgetEvent::None
            );
        }
        assert_eq!(browser.visible_len(), 1);
        assert_eq!(
            browser.selected_item().map(|item| item.value.as_str()),
            Some("s1")
        );

        let search_event = browser.handle_key(key(KeyCode::Tab));
        assert_eq!(browser.mode, BrowserMode::Search);
        assert_eq!(
            search_event,
            WidgetEvent::Search {
                target: WidgetTarget::Session,
                query: "cursor".into(),
            }
        );

        browser.set_search_results(vec![BrowserItem {
            value: "s2".into(),
            cells: vec!["Add session browser".into(), "2026-12-18 12:00".into()],
            subtitle: Some("user: mention cursor here".into()),
            detail: None,
            hover_detail: None,
            search_text: String::new(),
            active: true,
        }]);
        assert_eq!(
            browser.handle_key(key(KeyCode::Enter)),
            WidgetEvent::Select {
                target: WidgetTarget::Session,
                value: "s2".into(),
                effort: None,
            }
        );
    }

    #[test]
    fn read_only_popup_scrolls_and_closes_without_selection() {
        let rows = (0..15)
            .map(|i| PopupRow {
                cells: vec![format!("C-{i}"), format!("cmd_{i}"), format!("desc {i}")],
                custom: i == 0,
            })
            .collect();
        let mut popup = Popup::new(
            "Keybindings",
            "No keybindings.",
            vec![
                BrowserColumn::fixed("Key", 10),
                BrowserColumn::fixed("Command", 16),
                BrowserColumn::fill("Description"),
            ],
            rows,
        );
        popup.sync_scroll(5);
        assert_eq!(popup.scroll, 0);

        assert_eq!(
            popup.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)),
            WidgetEvent::None
        );
        assert_eq!(popup.scroll, 1);

        assert_eq!(
            popup.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)),
            WidgetEvent::None
        );
        assert_eq!(popup.scroll, 6);

        assert_eq!(
            popup.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE)),
            WidgetEvent::None
        );
        assert_eq!(popup.scroll, 10);

        assert_eq!(
            popup.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE)),
            WidgetEvent::None
        );
        assert_eq!(popup.scroll, 0);

        let copied = popup.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(matches!(
            copied,
            WidgetEvent::CopyPopup(ref text) if text.contains("C-0\tcmd_0\tdesc 0")
        ));

        // Read-only popup closes on q or Esc without emitting Select.
        assert_eq!(
            popup.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
            WidgetEvent::Cancel
        );
        assert_eq!(
            popup.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            WidgetEvent::Cancel
        );
    }
}
