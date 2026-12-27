//! Helix-style keybinding parser, registry, and command dispatch metadata.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use anyhow::{Result, bail, ensure};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::settings::KeyActionSpec;

/// Normalized key combination (modifiers + key code) in Helix notation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct KeyStroke {
    pub(crate) code: KeyCode,
    pub(crate) modifiers: KeyModifiers,
}

impl KeyStroke {
    /// Normalize a crossterm [`KeyEvent`] into a [`KeyStroke`].
    #[must_use]
    pub(crate) fn from_key_event(key: KeyEvent) -> Self {
        Self::normalize(key.code, key.modifiers)
    }

    /// Parse a Helix-style key string such as `"C-g"`, `"S-ret"`, `"A-ret"`, `"pageup"`, or `"esc"`.
    pub(crate) fn parse(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        ensure!(!trimmed.is_empty(), "keybinding key must not be empty");

        let mut modifiers = KeyModifiers::NONE;
        let mut rest = trimmed;
        loop {
            if let Some(next) = rest.strip_prefix("C-").or_else(|| rest.strip_prefix("c-"))
                && !next.is_empty()
            {
                modifiers |= KeyModifiers::CONTROL;
                rest = next;
            } else if let Some(next) = rest.strip_prefix("A-").or_else(|| rest.strip_prefix("a-"))
                && !next.is_empty()
            {
                modifiers |= KeyModifiers::ALT;
                rest = next;
            } else if let Some(next) = rest.strip_prefix("S-").or_else(|| rest.strip_prefix("s-"))
                && !next.is_empty()
            {
                modifiers |= KeyModifiers::SHIFT;
                rest = next;
            } else {
                break;
            }
        }

        let code = parse_key_code(rest)?;
        Ok(Self::normalize(code, modifiers))
    }

    /// Format this keystroke in canonical Helix notation (for example, `C-g`, `S-ret`, `esc`).
    #[must_use]
    pub(crate) fn display(self) -> String {
        let mut out = String::new();
        if self.modifiers.contains(KeyModifiers::CONTROL) {
            out.push_str("C-");
        }
        if self.modifiers.contains(KeyModifiers::ALT) {
            out.push_str("A-");
        }
        if self.modifiers.contains(KeyModifiers::SHIFT) {
            out.push_str("S-");
        }
        match self.code {
            KeyCode::Enter => out.push_str("ret"),
            KeyCode::Esc => out.push_str("esc"),
            KeyCode::Tab => out.push_str("tab"),
            KeyCode::BackTab => out.push_str("S-tab"),
            KeyCode::Backspace => out.push_str("backspace"),
            KeyCode::Delete => out.push_str("del"),
            KeyCode::Insert => out.push_str("ins"),
            KeyCode::Up => out.push_str("up"),
            KeyCode::Down => out.push_str("down"),
            KeyCode::Left => out.push_str("left"),
            KeyCode::Right => out.push_str("right"),
            KeyCode::Home => out.push_str("home"),
            KeyCode::End => out.push_str("end"),
            KeyCode::PageUp => out.push_str("pageup"),
            KeyCode::PageDown => out.push_str("pagedown"),
            KeyCode::F(n) => {
                let _ = write!(out, "f{n}");
            }
            KeyCode::Char(' ') => out.push_str("space"),
            KeyCode::Char(ch) => out.push(ch),
            _ => out.push('?'),
        }
        out
    }

    fn normalize(code: KeyCode, raw_modifiers: KeyModifiers) -> Self {
        let mut modifiers =
            raw_modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
        match code {
            KeyCode::BackTab => Self {
                code: KeyCode::BackTab,
                modifiers: modifiers - KeyModifiers::SHIFT,
            },
            KeyCode::Tab if modifiers.contains(KeyModifiers::SHIFT) => Self {
                code: KeyCode::BackTab,
                modifiers: modifiers - KeyModifiers::SHIFT,
            },
            KeyCode::Char(ch) => {
                if modifiers.contains(KeyModifiers::CONTROL)
                    || modifiers.contains(KeyModifiers::ALT)
                {
                    if ch.is_ascii_uppercase() {
                        modifiers |= KeyModifiers::SHIFT;
                    }
                    Self {
                        code: KeyCode::Char(ch.to_ascii_lowercase()),
                        modifiers,
                    }
                } else if ch.is_ascii_alphabetic() {
                    let normalized = if modifiers.contains(KeyModifiers::SHIFT) {
                        ch.to_ascii_uppercase()
                    } else {
                        ch
                    };
                    Self {
                        code: KeyCode::Char(normalized),
                        modifiers: KeyModifiers::NONE,
                    }
                } else {
                    Self {
                        code: KeyCode::Char(ch),
                        modifiers: KeyModifiers::NONE,
                    }
                }
            }
            other => Self {
                code: other,
                modifiers,
            },
        }
    }
}

/// One or more keystrokes that form a keybinding chord.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct KeySequence(Vec<KeyStroke>);

impl KeySequence {
    fn parse(spec: &str) -> Result<Self> {
        let mut strokes = Vec::new();
        for token in spec.split_whitespace() {
            strokes.push(KeyStroke::parse(token)?);
        }
        ensure!(!strokes.is_empty(), "keybinding key must not be empty");
        Ok(Self(strokes))
    }

    fn concat(&self, other: &Self) -> Self {
        let mut strokes = self.0.clone();
        strokes.extend_from_slice(&other.0);
        Self(strokes)
    }

    fn as_slice(&self) -> &[KeyStroke] {
        &self.0
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn starts_with(&self, prefix: &[KeyStroke]) -> bool {
        self.0.starts_with(prefix)
    }

    fn display(&self) -> String {
        format_key_sequence(&self.0)
    }
}

pub(crate) fn format_key_sequence(strokes: &[KeyStroke]) -> String {
    strokes
        .iter()
        .map(|stroke| stroke.display())
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_key_code(name: &str) -> Result<KeyCode> {
    let mut chars = name.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return Ok(KeyCode::Char(ch));
    }
    let lower = name.to_ascii_lowercase();
    let code = match lower.as_str() {
        "ret" | "enter" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Esc,
        "tab" => KeyCode::Tab,
        "backtab" => KeyCode::BackTab,
        "backspace" | "bs" => KeyCode::Backspace,
        "del" | "delete" => KeyCode::Delete,
        "ins" | "insert" => KeyCode::Insert,
        "space" => KeyCode::Char(' '),
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        "minus" => KeyCode::Char('-'),
        _ => {
            if let Some(num) = lower.strip_prefix('f')
                && let Ok(n @ 1..=12) = num.parse::<u8>()
            {
                KeyCode::F(n)
            } else {
                bail!("unknown key '{name}'");
            }
        }
    };
    Ok(code)
}

/// Context where a keybinding applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum KeyContext {
    Global,
    Shared,
    Composer,
    Picker,
    Browser,
    Queue,
    Mcp,
    Popup,
}

impl KeyContext {
    /// Context sections shown by `/keybindings` and documented in the README.
    pub(crate) const DOCUMENTED: &'static [Self] = &[
        Self::Global,
        Self::Composer,
        Self::Picker,
        Self::Browser,
        Self::Queue,
        Self::Mcp,
        Self::Popup,
    ];

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "global" => Some(Self::Global),
            "shared" | "navigation" | "nav" => Some(Self::Shared),
            "composer" | "conversation" | "main" => Some(Self::Composer),
            "picker" => Some(Self::Picker),
            "browser" => Some(Self::Browser),
            "queue" => Some(Self::Queue),
            "mcp" => Some(Self::Mcp),
            "popup" => Some(Self::Popup),
            _ => None,
        }
    }

    #[must_use]
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Shared => "shared",
            Self::Composer => "composer",
            Self::Picker => "picker",
            Self::Browser => "browser",
            Self::Queue => "queue",
            Self::Mcp => "mcp",
            Self::Popup => "popup",
        }
    }

    #[must_use]
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Global => "Global",
            Self::Shared => "Shared navigation",
            Self::Composer => "Composer",
            Self::Picker => "Picker",
            Self::Browser => "Browser",
            Self::Queue => "Queue",
            Self::Mcp => "MCP",
            Self::Popup => "Popup",
        }
    }

    #[must_use]
    pub(crate) fn is_widget(self) -> bool {
        matches!(
            self,
            Self::Picker | Self::Browser | Self::Queue | Self::Mcp | Self::Popup
        )
    }
}

const WIDGET_CONTEXTS: &[KeyContext] = &[
    KeyContext::Picker,
    KeyContext::Browser,
    KeyContext::Queue,
    KeyContext::Mcp,
    KeyContext::Popup,
];
const COMPOSER_CONTEXTS: &[KeyContext] = &[KeyContext::Composer];
const GLOBAL_COMPOSER_CONTEXTS: &[KeyContext] = &[KeyContext::Global, KeyContext::Composer];
const ALL_CONTEXTS: &[KeyContext] = &[
    KeyContext::Global,
    KeyContext::Composer,
    KeyContext::Picker,
    KeyContext::Browser,
    KeyContext::Queue,
    KeyContext::Mcp,
    KeyContext::Popup,
];
const PICKER_BROWSER_CONTEXTS: &[KeyContext] = &[KeyContext::Picker, KeyContext::Browser];
const BROWSER_QUEUE_CONTEXTS: &[KeyContext] = &[KeyContext::Browser, KeyContext::Queue];
const PICKER_COMPOSER_CONTEXTS: &[KeyContext] = &[KeyContext::Composer, KeyContext::Picker];
const BROWSER_CONTEXTS: &[KeyContext] = &[KeyContext::Browser];
const QUEUE_CONTEXTS: &[KeyContext] = &[KeyContext::Queue];
const QUEUE_MCP_CONTEXTS: &[KeyContext] = &[KeyContext::Queue, KeyContext::Mcp];
const MCP_CONTEXTS: &[KeyContext] = &[KeyContext::Mcp];
const POPUP_CONTEXTS: &[KeyContext] = &[KeyContext::Popup];

/// Bindable commands supported in `[keys]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KeyCommand {
    Submit,
    InsertNewline,
    Interrupt,
    InterruptOrClear,
    Quit,
    QuitIfEmpty,
    OpenEditor,
    CompletePrompt,
    ToggleOutput,
    NextTheme,
    IncreaseEffort,
    DecreaseEffort,
    MoveLineStart,
    MoveLineEnd,
    MoveLeft,
    MoveRight,
    MoveUpOrScrollUp,
    MoveDownOrScrollDown,
    HistoryPrev,
    HistoryNext,
    DeleteCharBackward,
    DeleteCharForward,
    ScrollUpPage,
    ScrollDownPage,
    ScrollUp,
    ScrollDown,
    ClearInput,
    ShowKeybindings,
    ShowQueue,
    CopyLastOutput,
    CopyPopup,
    NoOp,
    /// Run a slash command (configured as `:model` or `/model`).
    Slash(String),
    MoveUp,
    MoveDown,
    PageUp,
    PageDown,
    Home,
    End,
    Accept,
    Cancel,
    ClearQuery,
    DeleteQueryChar,
    ToggleSearch,
    Archive,
    DeleteSelected,
    QueueRemove,
    QueueRemoveAll,
    ShowDetails,
    Disconnect,
}

impl KeyCommand {
    /// Parse a Helix-style command name or `:slash` command.
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        ensure!(!trimmed.is_empty(), "keybinding command must not be empty");
        if let Some(slash) = trimmed
            .strip_prefix(':')
            .or_else(|| trimmed.strip_prefix('/'))
        {
            let slash = slash.trim();
            ensure!(
                !slash.is_empty(),
                "slash command binding '{trimmed}' must name a command"
            );
            return Ok(Self::Slash(slash.to_string()));
        }
        let command = match trimmed {
            "submit" => Self::Submit,
            "insert_newline" => Self::InsertNewline,
            "interrupt" | "interrupt_or_quit" | "interrupt_or_exit" => Self::Interrupt,
            "interrupt_or_clear" => Self::InterruptOrClear,
            "quit" | "exit" | "exit_kmet" => Self::Quit,
            "quit_if_empty" => Self::QuitIfEmpty,
            "open_editor" => Self::OpenEditor,
            "complete_prompt" | "complete" | "prompt_completion" => Self::CompletePrompt,
            "toggle_output" => Self::ToggleOutput,
            "next_theme" => Self::NextTheme,
            "increase_effort" => Self::IncreaseEffort,
            "decrease_effort" => Self::DecreaseEffort,
            "move_line_start" => Self::MoveLineStart,
            "move_line_end" => Self::MoveLineEnd,
            "move_left" => Self::MoveLeft,
            "move_right" => Self::MoveRight,
            "move_up_or_scroll_up" => Self::MoveUpOrScrollUp,
            "move_down_or_scroll_down" => Self::MoveDownOrScrollDown,
            "history_prev" => Self::HistoryPrev,
            "history_next" => Self::HistoryNext,
            "delete_char_backward" => Self::DeleteCharBackward,
            "delete_char_forward" => Self::DeleteCharForward,
            "scroll_up_page" => Self::ScrollUpPage,
            "scroll_down_page" => Self::ScrollDownPage,
            "scroll_up" => Self::ScrollUp,
            "scroll_down" => Self::ScrollDown,
            "clear_input" => Self::ClearInput,
            "show_keybindings" => Self::ShowKeybindings,
            "show_queue" | "show_queued" | "queued_messages" | "queue" => Self::ShowQueue,
            "copy_last_output" => Self::CopyLastOutput,
            "copy_popup" | "copy_popup_content" | "copy_info" | "copy" => Self::CopyPopup,
            "no_op" => Self::NoOp,
            "move_up" | "move_selection_up" | "select_prev" | "previous" => Self::MoveUp,
            "move_down" | "move_selection_down" | "select_next" | "next" => Self::MoveDown,
            "page_up" | "pageup" | "move_page_up" => Self::PageUp,
            "page_down" | "pagedown" | "move_page_down" => Self::PageDown,
            "home" | "move_home" | "first" | "first_item" | "top" => Self::Home,
            "end" | "move_end" | "last" | "last_item" | "bottom" => Self::End,
            "accept" | "select" | "confirm_selection" => Self::Accept,
            "cancel" | "close" | "dismiss" => Self::Cancel,
            "clear_query" | "clear_filter" => Self::ClearQuery,
            "delete_query_char" | "query_backspace" | "backspace_query" => Self::DeleteQueryChar,
            "toggle_search" | "toggle_search_mode" | "toggle_browser_search" => Self::ToggleSearch,
            "archive" | "archive_selected" | "archive_session" | "delete_session" => Self::Archive,
            "delete_selected" | "delete" => Self::DeleteSelected,
            "queue_remove" | "remove_selected" | "remove_queued" | "remove" | "delete_queued" => {
                Self::QueueRemove
            }
            "queue_remove_all" | "remove_all_queued" | "clear_queue" => Self::QueueRemoveAll,
            "show_details" | "open_details" | "open_detail" | "toggle_details" | "details" => {
                Self::ShowDetails
            }
            "disconnect" | "mcp_disconnect" => Self::Disconnect,
            other => bail!("unknown keybinding command '{other}'"),
        };
        Ok(command)
    }

    fn allowed_contexts(&self) -> &'static [KeyContext] {
        match self {
            Self::Submit
            | Self::InsertNewline
            | Self::InterruptOrClear
            | Self::QuitIfEmpty
            | Self::OpenEditor
            | Self::CompletePrompt
            | Self::MoveLineStart
            | Self::MoveLineEnd
            | Self::MoveUpOrScrollUp
            | Self::MoveDownOrScrollDown
            | Self::HistoryPrev
            | Self::HistoryNext
            | Self::DeleteCharBackward
            | Self::DeleteCharForward
            | Self::ScrollUpPage
            | Self::ScrollDownPage
            | Self::ScrollUp
            | Self::ScrollDown
            | Self::ClearInput => COMPOSER_CONTEXTS,
            Self::Interrupt | Self::Quit | Self::ShowKeybindings | Self::ShowQueue => {
                GLOBAL_COMPOSER_CONTEXTS
            }
            Self::Slash(_) => GLOBAL_COMPOSER_CONTEXTS,
            Self::ToggleOutput
            | Self::NextTheme
            | Self::IncreaseEffort
            | Self::DecreaseEffort
            | Self::CopyLastOutput
            | Self::NoOp => ALL_CONTEXTS,
            Self::MoveLeft | Self::MoveRight => PICKER_COMPOSER_CONTEXTS,
            Self::MoveUp
            | Self::MoveDown
            | Self::PageUp
            | Self::PageDown
            | Self::Home
            | Self::End
            | Self::Cancel => WIDGET_CONTEXTS,
            Self::Accept | Self::ClearQuery | Self::DeleteQueryChar => PICKER_BROWSER_CONTEXTS,
            Self::ToggleSearch | Self::Archive => BROWSER_CONTEXTS,
            Self::DeleteSelected => BROWSER_QUEUE_CONTEXTS,
            Self::QueueRemove | Self::QueueRemoveAll => QUEUE_CONTEXTS,
            Self::ShowDetails => QUEUE_MCP_CONTEXTS,
            Self::Disconnect => MCP_CONTEXTS,
            Self::CopyPopup => POPUP_CONTEXTS,
        }
    }

    /// Return true when this command is valid in the given binding or widget context.
    #[must_use]
    pub(crate) fn valid_in(&self, context: KeyContext) -> bool {
        if matches!(self, Self::NoOp) {
            return true;
        }
        let allowed = self.allowed_contexts();
        if context == KeyContext::Shared {
            return WIDGET_CONTEXTS
                .iter()
                .all(|widget| allowed.contains(widget));
        }
        allowed.contains(&context)
    }

    /// Canonical command label shown in `/keybindings`.
    #[must_use]
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Submit => "submit".into(),
            Self::InsertNewline => "insert_newline".into(),
            Self::Interrupt => "interrupt".into(),
            Self::InterruptOrClear => "interrupt_or_clear".into(),
            Self::Quit => "exit".into(),
            Self::QuitIfEmpty => "quit_if_empty".into(),
            Self::OpenEditor => "open_editor".into(),
            Self::CompletePrompt => "complete_prompt".into(),
            Self::ToggleOutput => "toggle_output".into(),
            Self::NextTheme => "next_theme".into(),
            Self::IncreaseEffort => "increase_effort".into(),
            Self::DecreaseEffort => "decrease_effort".into(),
            Self::MoveLineStart => "move_line_start".into(),
            Self::MoveLineEnd => "move_line_end".into(),
            Self::MoveLeft => "move_left".into(),
            Self::MoveRight => "move_right".into(),
            Self::MoveUpOrScrollUp => "move_up_or_scroll_up".into(),
            Self::MoveDownOrScrollDown => "move_down_or_scroll_down".into(),
            Self::HistoryPrev => "history_prev".into(),
            Self::HistoryNext => "history_next".into(),
            Self::DeleteCharBackward => "delete_char_backward".into(),
            Self::DeleteCharForward => "delete_char_forward".into(),
            Self::ScrollUpPage => "scroll_up_page".into(),
            Self::ScrollDownPage => "scroll_down_page".into(),
            Self::ScrollUp => "scroll_up".into(),
            Self::ScrollDown => "scroll_down".into(),
            Self::ClearInput => "clear_input".into(),
            Self::ShowKeybindings => "show_keybindings".into(),
            Self::ShowQueue => "show_queue".into(),
            Self::CopyLastOutput => "copy_last_output".into(),
            Self::CopyPopup => "copy_popup".into(),
            Self::NoOp => "no_op".into(),
            Self::Slash(cmd) => format!(":{cmd}"),
            Self::MoveUp => "move_up".into(),
            Self::MoveDown => "move_down".into(),
            Self::PageUp => "page_up".into(),
            Self::PageDown => "page_down".into(),
            Self::Home => "home".into(),
            Self::End => "end".into(),
            Self::Accept => "accept".into(),
            Self::Cancel => "cancel".into(),
            Self::ClearQuery => "clear_query".into(),
            Self::DeleteQueryChar => "delete_query_char".into(),
            Self::ToggleSearch => "toggle_search".into(),
            Self::Archive => "archive".into(),
            Self::DeleteSelected => "delete_selected".into(),
            Self::QueueRemove => "queue_remove".into(),
            Self::QueueRemoveAll => "queue_remove_all".into(),
            Self::ShowDetails => "show_details".into(),
            Self::Disconnect => "disconnect".into(),
        }
    }

    /// Short description for a binding in a specific context.
    #[must_use]
    pub(crate) fn description_for(&self, context: KeyContext) -> String {
        match (self, context) {
            (Self::MoveLeft, KeyContext::Picker) => "Decrease model effort".into(),
            (Self::MoveRight, KeyContext::Picker) => "Increase model effort".into(),
            (Self::MoveUp, KeyContext::Popup) => "Scroll popup up".into(),
            (Self::MoveDown, KeyContext::Popup) => "Scroll popup down".into(),
            (Self::Accept, KeyContext::Picker) => "Select highlighted item".into(),
            (Self::Accept, KeyContext::Browser) => "Open highlighted item".into(),
            (Self::Cancel, KeyContext::Popup) => "Close the popup".into(),
            (Self::Cancel, KeyContext::Queue) => "Close the widget or detail view".into(),
            (Self::Cancel, KeyContext::Picker | KeyContext::Browser) => "Close the widget".into(),
            (Self::DeleteSelected, KeyContext::Browser) => {
                "Archive the selected session after confirmation".into()
            }
            (Self::DeleteSelected, KeyContext::Queue) => {
                "Remove the selected queued message".into()
            }
            _ => match self {
                Self::Submit => "Send the prompt".into(),
                Self::InsertNewline => "Insert a newline".into(),
                Self::Interrupt => "Interrupt the running turn".into(),
                Self::InterruptOrClear => "Interrupt running turn, or clear the draft".into(),
                Self::Quit => "Exit Kmet".into(),
                Self::QuitIfEmpty => "Exit when idle and draft is empty".into(),
                Self::OpenEditor => "Edit the draft in $VISUAL or $EDITOR".into(),
                Self::CompletePrompt => "Request prompt completion".into(),
                Self::ToggleOutput => "Expand or collapse thinking and tool output".into(),
                Self::NextTheme => "Cycle Dark, Midnight, and Light themes".into(),
                Self::IncreaseEffort => "Increase model reasoning effort".into(),
                Self::DecreaseEffort => "Decrease model reasoning effort".into(),
                Self::MoveLineStart => "Move cursor to start of input".into(),
                Self::MoveLineEnd => "Move cursor to end of input".into(),
                Self::MoveLeft => "Move cursor left".into(),
                Self::MoveRight => "Move cursor right".into(),
                Self::MoveUpOrScrollUp => {
                    "Move up in draft, previous prompt history, or scroll up".into()
                }
                Self::MoveDownOrScrollDown => {
                    "Move down in draft, next prompt history, or scroll down".into()
                }
                Self::HistoryPrev => "Recall previous prompt from history".into(),
                Self::HistoryNext => "Recall next prompt from history".into(),
                Self::DeleteCharBackward => "Delete character before cursor".into(),
                Self::DeleteCharForward => "Delete character at cursor".into(),
                Self::ScrollUpPage => "Scroll conversation up".into(),
                Self::ScrollDownPage => "Scroll conversation down".into(),
                Self::ScrollUp => "Scroll conversation up one line".into(),
                Self::ScrollDown => "Scroll conversation down one line".into(),
                Self::ClearInput => "Clear the draft prompt".into(),
                Self::ShowKeybindings => "Open the keybindings popup".into(),
                Self::ShowQueue => "Open the queued messages list".into(),
                Self::CopyLastOutput => "Copy the last model output to clipboard".into(),
                Self::CopyPopup => "Copy popup content to clipboard".into(),
                Self::NoOp => "Unbound".into(),
                Self::Slash(cmd) => format!("Run /{cmd}"),
                Self::MoveUp => "Move selection up".into(),
                Self::MoveDown => "Move selection down".into(),
                Self::PageUp => "Move up one page".into(),
                Self::PageDown => "Move down one page".into(),
                Self::Home => "Move to first item or top".into(),
                Self::End => "Move to last item or bottom".into(),
                Self::Accept => "Accept highlighted item".into(),
                Self::Cancel => "Cancel or close".into(),
                Self::ClearQuery => "Clear the widget query".into(),
                Self::DeleteQueryChar => "Delete character before query cursor".into(),
                Self::ToggleSearch => "Toggle browser content search mode".into(),
                Self::Archive => "Archive selected session after confirmation".into(),
                Self::DeleteSelected => "Delete selected item after confirmation".into(),
                Self::QueueRemove => "Remove selected queued message".into(),
                Self::QueueRemoveAll => "Remove all queued messages after confirmation".into(),
                Self::ShowDetails => "Open or close selected item details".into(),
                Self::Disconnect => "Disconnect selected MCP server".into(),
            },
        }
    }
}

/// One active or unbound binding displayed in `/keybindings`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeyBindingEntry {
    pub(crate) key: String,
    pub(crate) command: String,
    pub(crate) context: String,
    pub(crate) description: String,
    pub(crate) custom: bool,
    pub(crate) unbound: bool,
}

/// One context section in the `/keybindings` popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeyBindingSection {
    pub(crate) context: KeyContext,
    pub(crate) entries: Vec<KeyBindingEntry>,
}

/// Result of resolving a key press in a context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedBinding<'a> {
    pub(crate) commands: &'a [KeyCommand],
    pub(crate) context: KeyContext,
}

/// Result of feeding a partial key chain to the keybinding table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SequenceResolution<'a> {
    Complete(ResolvedBinding<'a>),
    CompleteAndPending(ResolvedBinding<'a>),
    Pending,
    None,
}

/// One available next keystroke shown by the key-chain hint popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeyHintEntry {
    pub(crate) key: String,
    pub(crate) command: String,
    pub(crate) description: String,
}

/// Owned hint view rendered in the bottom-right key-chain popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeyHints {
    pub(crate) prefix: String,
    pub(crate) entries: Vec<KeyHintEntry>,
}

enum LayerMatch<'a> {
    Exact {
        commands: &'a [KeyCommand],
        longer: Vec<(&'a KeySequence, &'a StoredBinding)>,
    },
    Pending(Vec<(&'a KeySequence, &'a StoredBinding)>),
    Blocked,
    Miss,
}

#[derive(Clone, Debug)]
struct StoredBinding {
    /// `None` means the default or custom binding was explicitly unbound with `no_op`.
    commands: Option<Vec<KeyCommand>>,
    default_command: Option<KeyCommand>,
    custom: bool,
    order: usize,
}

/// Active keybinding table combining built-in defaults with `[keys]` overrides.
#[derive(Clone, Debug)]
pub(crate) struct KeyBindings {
    map: HashMap<(KeyContext, KeySequence), StoredBinding>,
}

const DEFAULT_BINDINGS: &[(KeyContext, &str, &str)] = &[
    // Global actions. These are available in the composer and, where safe, in widgets.
    (KeyContext::Global, "C-c", "interrupt"),
    (KeyContext::Global, "C-c C-c", "exit"),
    (KeyContext::Global, "C-o", "toggle_output"),
    (KeyContext::Global, "C-q", "show_queue"),
    (KeyContext::Global, "C-t", "next_theme"),
    (KeyContext::Global, "A-.", "increase_effort"),
    (KeyContext::Global, "A-,", "decrease_effort"),
    // Main conversation and composer.
    (KeyContext::Composer, "ret", "submit"),
    (KeyContext::Composer, "S-ret", "insert_newline"),
    (KeyContext::Composer, "A-ret", "insert_newline"),
    (KeyContext::Composer, "C-j", "insert_newline"),
    (KeyContext::Composer, "esc", "interrupt_or_clear"),
    (KeyContext::Composer, "C-d", "quit_if_empty"),
    (KeyContext::Composer, "C-g", "open_editor"),
    (KeyContext::Composer, "C-a", "move_line_start"),
    (KeyContext::Composer, "C-e", "move_line_end"),
    (KeyContext::Composer, "home", "move_line_start"),
    (KeyContext::Composer, "end", "move_line_end"),
    (KeyContext::Composer, "left", "move_left"),
    (KeyContext::Composer, "right", "move_right"),
    (KeyContext::Composer, "up", "move_up_or_scroll_up"),
    (KeyContext::Composer, "down", "move_down_or_scroll_down"),
    (KeyContext::Composer, "C-p", "history_prev"),
    (KeyContext::Composer, "C-n", "history_next"),
    (KeyContext::Composer, "backspace", "delete_char_backward"),
    (KeyContext::Composer, "del", "delete_char_forward"),
    (KeyContext::Composer, "pageup", "scroll_up_page"),
    (KeyContext::Composer, "pagedown", "scroll_down_page"),
    (KeyContext::Composer, "tab", "complete_prompt"),
    // Shared navigation for widgets. Widget-specific bindings override these.
    (KeyContext::Shared, "up", "move_up"),
    (KeyContext::Shared, "down", "move_down"),
    (KeyContext::Shared, "C-p", "move_up"),
    (KeyContext::Shared, "C-k", "move_up"),
    (KeyContext::Shared, "C-n", "move_down"),
    (KeyContext::Shared, "C-j", "move_down"),
    (KeyContext::Shared, "pageup", "page_up"),
    (KeyContext::Shared, "pagedown", "page_down"),
    (KeyContext::Shared, "home", "home"),
    (KeyContext::Shared, "end", "end"),
    (KeyContext::Shared, "esc", "cancel"),
    (KeyContext::Shared, "C-c", "cancel"),
    // Picker.
    (KeyContext::Picker, "ret", "accept"),
    (KeyContext::Picker, "left", "move_left"),
    (KeyContext::Picker, "right", "move_right"),
    (KeyContext::Picker, "C-u", "clear_query"),
    (KeyContext::Picker, "backspace", "delete_query_char"),
    // Browser.
    (KeyContext::Browser, "ret", "accept"),
    (KeyContext::Browser, "tab", "toggle_search"),
    (KeyContext::Browser, "C-a", "archive"),
    (KeyContext::Browser, "del", "archive"),
    (KeyContext::Browser, "C-u", "clear_query"),
    (KeyContext::Browser, "backspace", "delete_query_char"),
    // Queued messages list.
    (KeyContext::Queue, "ret", "show_details"),
    (KeyContext::Queue, "v", "show_details"),
    (KeyContext::Queue, "q", "cancel"),
    (KeyContext::Queue, "d", "queue_remove"),
    (KeyContext::Queue, "del", "queue_remove"),
    (KeyContext::Queue, "D", "queue_remove_all"),
    (KeyContext::Queue, "C-x", "queue_remove_all"),
    (KeyContext::Queue, "C-d", "queue_remove_all"),
    (KeyContext::Queue, "j", "move_down"),
    (KeyContext::Queue, "k", "move_up"),
    // MCP server list.
    (KeyContext::Mcp, "ret", "show_details"),
    (KeyContext::Mcp, "v", "show_details"),
    (KeyContext::Mcp, "q", "cancel"),
    (KeyContext::Mcp, "d", "disconnect"),
    (KeyContext::Mcp, "x", "disconnect"),
    (KeyContext::Mcp, "del", "disconnect"),
    // Read-only popup.
    (KeyContext::Popup, "ret", "cancel"),
    (KeyContext::Popup, "q", "cancel"),
    (KeyContext::Popup, "j", "move_down"),
    (KeyContext::Popup, "k", "move_up"),
    (KeyContext::Popup, "y", "copy_popup"),
    (KeyContext::Popup, "g", "home"),
    (KeyContext::Popup, "G", "end"),
    (KeyContext::Popup, "C-u", "page_up"),
    (KeyContext::Popup, "C-d", "page_down"),
];

impl KeyBindings {
    /// Built-in default keybindings.
    #[must_use]
    pub(crate) fn defaults() -> Self {
        let mut map = HashMap::with_capacity(DEFAULT_BINDINGS.len());
        for (order, &(context, key, cmd)) in DEFAULT_BINDINGS.iter().enumerate() {
            if let (Ok(sequence), Ok(command)) = (KeySequence::parse(key), KeyCommand::parse(cmd)) {
                map.insert(
                    (context, sequence),
                    StoredBinding {
                        commands: Some(vec![command.clone()]),
                        default_command: Some(command),
                        custom: false,
                        order,
                    },
                );
            }
        }
        Self { map }
    }

    /// Build keybindings by overlaying `[keys]` config onto built-in defaults.
    ///
    /// A key may be prefixed with a context name, for example `"picker:C-j"` or
    /// `"browser:C-a"`. Multiple whitespace-separated strokes form a key chain,
    /// for example `"composer:g g"`. Nested tables are expanded into chains too.
    pub(crate) fn from_settings(overrides: &BTreeMap<String, KeyActionSpec>) -> Result<Self> {
        let parsed = parse_override_entries(overrides)?;

        let mut bindings = Self::defaults();
        let mut next_order = DEFAULT_BINDINGS.len();
        for binding in parsed {
            let ParsedBindingOverride {
                raw_key,
                explicit_context,
                sequence,
                commands,
            } = binding;
            let context = if let Some(context) = explicit_context {
                validate_commands(context, &commands, &raw_key)?;
                context
            } else {
                let context = infer_legacy_context(&sequence, &commands, &raw_key)?;
                validate_commands(context, &commands, &raw_key)?;
                context
            };
            let key = (context, sequence.clone());
            let existing_order = bindings.map.get(&key).map(|slot| slot.order);
            let default_command = bindings
                .map
                .get(&key)
                .and_then(|slot| slot.default_command.clone());
            let order = existing_order.unwrap_or_else(|| {
                let order = next_order;
                next_order += 1;
                order
            });
            if commands.len() == 1 && commands[0] == KeyCommand::NoOp {
                if let Some(slot) = bindings.map.get_mut(&key) {
                    if slot.default_command.is_some() {
                        slot.commands = None;
                        slot.custom = true;
                    } else {
                        bindings.map.remove(&key);
                    }
                } else {
                    let inherited_default = if context.is_widget() {
                        bindings
                            .map
                            .get(&(KeyContext::Shared, sequence.clone()))
                            .and_then(|slot| slot.default_command.clone())
                            .or_else(|| {
                                bindings
                                    .map
                                    .get(&(KeyContext::Global, sequence.clone()))
                                    .and_then(|slot| slot.default_command.clone())
                            })
                    } else if context == KeyContext::Composer {
                        bindings
                            .map
                            .get(&(KeyContext::Global, sequence.clone()))
                            .and_then(|slot| slot.default_command.clone())
                    } else {
                        None
                    };
                    bindings.map.insert(
                        key,
                        StoredBinding {
                            commands: None,
                            default_command: inherited_default,
                            custom: true,
                            order,
                        },
                    );
                }
            } else {
                bindings.map.insert(
                    key,
                    StoredBinding {
                        commands: Some(commands),
                        default_command,
                        custom: true,
                        order,
                    },
                );
            }
        }
        Ok(bindings)
    }

    /// Resolve a single key press in a context.
    ///
    /// Widget contexts use this order: active widget binding, shared navigation
    /// binding, then a safe global binding. A binding in a higher layer that is
    /// explicitly unbound with `no_op` stops resolution and does not fall through.
    #[must_use]
    #[cfg(test)]
    pub(crate) fn resolve(
        &self,
        key: KeyEvent,
        context: KeyContext,
    ) -> Option<ResolvedBinding<'_>> {
        let stroke = KeyStroke::from_key_event(key);
        match self.resolve_sequence(context, &[stroke]) {
            SequenceResolution::Complete(binding)
            | SequenceResolution::CompleteAndPending(binding) => Some(binding),
            SequenceResolution::Pending | SequenceResolution::None => None,
        }
    }

    /// Resolve a partial or complete key chain in a context.
    #[must_use]
    pub(crate) fn resolve_sequence<'a>(
        &'a self,
        context: KeyContext,
        prefix: &[KeyStroke],
    ) -> SequenceResolution<'a> {
        let Some(first) = prefix.first().copied() else {
            return SequenceResolution::None;
        };
        for layer in Self::resolution_layers(context, first) {
            match self.match_layer(layer, context, prefix) {
                LayerMatch::Exact { commands, longer } => {
                    let resolved = ResolvedBinding {
                        commands,
                        context: layer,
                    };
                    return if longer.is_empty() {
                        SequenceResolution::Complete(resolved)
                    } else {
                        SequenceResolution::CompleteAndPending(resolved)
                    };
                }
                LayerMatch::Pending(_) => return SequenceResolution::Pending,
                LayerMatch::Blocked => return SequenceResolution::None,
                LayerMatch::Miss => {}
            }
        }
        SequenceResolution::None
    }

    /// Return available next strokes for a pending key chain.
    #[must_use]
    pub(crate) fn pending_hints(
        &self,
        context: KeyContext,
        prefix: &[KeyStroke],
    ) -> Vec<KeyHintEntry> {
        let Some(first) = prefix.first().copied() else {
            return Vec::new();
        };
        for layer in Self::resolution_layers(context, first) {
            let mut candidates = match self.match_layer(layer, context, prefix) {
                LayerMatch::Exact { longer, .. } if !longer.is_empty() => longer,
                LayerMatch::Pending(candidates) => candidates,
                LayerMatch::Exact { .. } | LayerMatch::Blocked => return Vec::new(),
                LayerMatch::Miss => continue,
            };
            candidates.sort_by(|(seq_a, slot_a), (seq_b, slot_b)| {
                slot_a
                    .order
                    .cmp(&slot_b.order)
                    .then_with(|| seq_a.display().cmp(&seq_b.display()))
            });
            return candidates
                .into_iter()
                .filter_map(|(sequence, slot)| {
                    let commands = slot.commands.as_deref()?;
                    let remaining = sequence.as_slice().get(prefix.len()..)?;
                    let command = commands
                        .iter()
                        .map(KeyCommand::label)
                        .collect::<Vec<_>>()
                        .join(", ");
                    let description = commands
                        .iter()
                        .map(|command| command.description_for(context))
                        .collect::<Vec<_>>()
                        .join("; ");
                    Some(KeyHintEntry {
                        key: format_key_sequence(remaining),
                        command,
                        description,
                    })
                })
                .collect();
        }
        Vec::new()
    }

    fn resolution_layers(context: KeyContext, first: KeyStroke) -> Vec<KeyContext> {
        match context {
            KeyContext::Global | KeyContext::Shared => vec![context],
            KeyContext::Composer => vec![KeyContext::Composer, KeyContext::Global],
            widget if widget.is_widget() => {
                let mut layers = vec![widget, KeyContext::Shared];
                if global_fallback_stroke_allowed(first) {
                    layers.push(KeyContext::Global);
                }
                layers
            }
            _ => vec![context],
        }
    }

    fn match_layer<'a>(
        &'a self,
        layer: KeyContext,
        target: KeyContext,
        prefix: &[KeyStroke],
    ) -> LayerMatch<'a> {
        let mut exact = None;
        let mut longer = Vec::new();
        for ((slot_context, sequence), slot) in &self.map {
            if *slot_context != layer
                || sequence.len() < prefix.len()
                || !sequence.starts_with(prefix)
            {
                continue;
            }
            if sequence.len() == prefix.len() {
                exact = Some(slot);
            } else if let Some(commands) = slot.commands.as_deref()
                && commands.iter().all(|command| command.valid_in(target))
            {
                longer.push((sequence, slot));
            }
        }
        if let Some(slot) = exact {
            if let Some(commands) = slot.commands.as_deref() {
                return if commands.iter().all(|command| command.valid_in(target)) {
                    LayerMatch::Exact { commands, longer }
                } else {
                    LayerMatch::Blocked
                };
            }
            if !longer.is_empty() {
                return LayerMatch::Pending(longer);
            }
            return LayerMatch::Blocked;
        }
        if longer.is_empty() {
            LayerMatch::Miss
        } else {
            LayerMatch::Pending(longer)
        }
    }

    /// Legacy lookup used by existing callers and tests: resolve in the composer context.
    #[must_use]
    #[cfg(test)]
    pub(crate) fn lookup(&self, key: KeyEvent) -> Option<&[KeyCommand]> {
        self.resolve(key, KeyContext::Composer)
            .map(|resolved| resolved.commands)
    }

    /// Return all active keybindings in stable display order.
    #[must_use]
    #[cfg(test)]
    pub(crate) fn entries(&self) -> Vec<KeyBindingEntry> {
        let mut rows = self
            .active_rows()
            .into_iter()
            .map(|(_, _, entry)| entry)
            .collect::<Vec<_>>();
        rows.sort_by(|left, right| {
            left.context
                .cmp(&right.context)
                .then_with(|| left.key.cmp(&right.key))
        });
        rows
    }

    /// Return context sections for `/keybindings` documentation.
    #[must_use]
    pub(crate) fn documentation_sections(&self) -> Vec<KeyBindingSection> {
        let mut sections = Vec::with_capacity(KeyContext::DOCUMENTED.len());
        for &context in KeyContext::DOCUMENTED {
            let mut entries = self
                .context_rows(context)
                .into_iter()
                .map(|(_, _, entry)| entry)
                .collect::<Vec<_>>();
            if context.is_widget() {
                let overridden = self
                    .map
                    .keys()
                    .filter(|(binding_context, _)| *binding_context == context)
                    .map(|(_, sequence)| sequence.clone())
                    .collect::<Vec<_>>();
                for (_, sequence, entry) in self.context_rows(KeyContext::Shared) {
                    if !overridden
                        .iter()
                        .any(|widget_sequence| sequences_overlap(widget_sequence, &sequence))
                    {
                        entries.push(entry);
                    }
                }
            }
            sections.push(KeyBindingSection { context, entries });
        }
        sections
    }

    #[cfg(test)]
    fn active_rows(&self) -> Vec<(usize, KeySequence, KeyBindingEntry)> {
        let mut rows = Vec::new();
        for &context in KeyContext::DOCUMENTED
            .iter()
            .chain(std::iter::once(&KeyContext::Shared))
        {
            rows.extend(
                self.context_rows(context)
                    .into_iter()
                    .filter(|(_, _, entry)| !entry.unbound),
            );
        }
        rows.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.2.context.cmp(&right.2.context))
                .then_with(|| left.2.key.cmp(&right.2.key))
        });
        rows
    }

    fn context_rows(&self, context: KeyContext) -> Vec<(usize, KeySequence, KeyBindingEntry)> {
        let mut rows = Vec::new();
        for ((slot_context, sequence), slot) in &self.map {
            if *slot_context != context {
                continue;
            }
            rows.push((
                slot.order,
                sequence.clone(),
                binding_entry(context, sequence, slot),
            ));
        }
        rows.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.2.key.cmp(&right.2.key))
        });
        rows
    }
}

fn binding_entry(
    context: KeyContext,
    sequence: &KeySequence,
    slot: &StoredBinding,
) -> KeyBindingEntry {
    let key = sequence.display();
    if let Some(commands) = &slot.commands {
        let command = commands
            .iter()
            .map(KeyCommand::label)
            .collect::<Vec<_>>()
            .join(", ");
        let description = commands
            .iter()
            .map(|command| command.description_for(context))
            .collect::<Vec<_>>()
            .join("; ");
        KeyBindingEntry {
            key,
            command,
            context: context.label().to_string(),
            description,
            custom: slot.custom,
            unbound: false,
        }
    } else {
        let description = slot.default_command.as_ref().map_or_else(
            || "Unbound".into(),
            |command| format!("Unbound default: {}", command.description_for(context)),
        );
        KeyBindingEntry {
            key,
            command: "unbound".into(),
            context: context.label().to_string(),
            description,
            custom: true,
            unbound: true,
        }
    }
}

struct ParsedBindingOverride {
    raw_key: String,
    explicit_context: Option<KeyContext>,
    sequence: KeySequence,
    commands: Vec<KeyCommand>,
}

fn parse_override_entries(
    overrides: &BTreeMap<String, KeyActionSpec>,
) -> Result<Vec<ParsedBindingOverride>> {
    let mut parsed = Vec::new();
    for (raw_key, spec) in overrides {
        if let Some(context) = KeyContext::parse(raw_key) {
            let KeyActionSpec::Chain(children) = spec else {
                bail!("keybinding context '{raw_key}' must contain a table of keys");
            };
            ensure!(
                !children.is_empty(),
                "keybinding context '{raw_key}' must not be empty"
            );
            for (child_key, child_spec) in children {
                let child_sequence = parse_child_key_sequence(child_key)?;
                let child_raw = format!("{raw_key}:{child_key}");
                collect_spec_overrides(
                    &child_raw,
                    Some(context),
                    &child_sequence,
                    child_spec,
                    &mut parsed,
                )?;
            }
            continue;
        }
        let (explicit_context, sequence) = parse_binding_key(raw_key)?;
        collect_spec_overrides(raw_key, explicit_context, &sequence, spec, &mut parsed)?;
    }
    Ok(parsed)
}

fn collect_spec_overrides(
    raw_key: &str,
    explicit_context: Option<KeyContext>,
    sequence: &KeySequence,
    spec: &KeyActionSpec,
    out: &mut Vec<ParsedBindingOverride>,
) -> Result<()> {
    match spec {
        KeyActionSpec::One(_) | KeyActionSpec::Many(_) => {
            out.push(ParsedBindingOverride {
                raw_key: raw_key.to_string(),
                explicit_context,
                sequence: sequence.clone(),
                commands: parse_action_spec(spec)?,
            });
        }
        KeyActionSpec::Chain(children) => {
            ensure!(
                !children.is_empty(),
                "keybinding chain for '{raw_key}' must not be empty"
            );
            for (child_key, child_spec) in children {
                let child_sequence = parse_child_key_sequence(child_key)?;
                let combined = sequence.concat(&child_sequence);
                let combined_raw = format!("{raw_key} {child_key}");
                collect_spec_overrides(
                    &combined_raw,
                    explicit_context,
                    &combined,
                    child_spec,
                    out,
                )?;
            }
        }
    }
    Ok(())
}

fn parse_child_key_sequence(raw: &str) -> Result<KeySequence> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty(),
        "nested keybinding key must not be empty"
    );
    KeySequence::parse(trimmed)
}

fn sequences_overlap(left: &KeySequence, right: &KeySequence) -> bool {
    left.starts_with(right.as_slice()) || right.starts_with(left.as_slice())
}

fn parse_binding_key(raw: &str) -> Result<(Option<KeyContext>, KeySequence)> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "keybinding key must not be empty");
    if let Some((prefix, rest)) = trimmed.split_once(':') {
        if let Some(context) = KeyContext::parse(prefix) {
            ensure!(
                !rest.trim().is_empty(),
                "keybinding '{trimmed}' must name a key after its context"
            );
            return Ok((Some(context), KeySequence::parse(rest)?));
        }
        if !prefix.is_empty()
            && prefix
                .chars()
                .all(|ch| ch.is_ascii_alphabetic() || ch == '_')
        {
            bail!("unknown keybinding context '{prefix}'");
        }
    }
    if let Some((prefix, rest)) = trimmed.split_once('.')
        && !rest.trim().is_empty()
        && let Some(context) = KeyContext::parse(prefix)
    {
        return Ok((Some(context), KeySequence::parse(rest)?));
    }
    Ok((None, KeySequence::parse(trimmed)?))
}

fn infer_legacy_context(
    sequence: &KeySequence,
    commands: &[KeyCommand],
    raw_key: &str,
) -> Result<KeyContext> {
    let stroke = sequence
        .as_slice()
        .first()
        .copied()
        .ok_or_else(|| anyhow::anyhow!("keybinding '{raw_key}' must contain a key"))?;
    let default_contexts = default_contexts_for(stroke);
    let mut candidates = Vec::new();
    for context in [
        KeyContext::Composer,
        KeyContext::Global,
        KeyContext::Shared,
        KeyContext::Picker,
        KeyContext::Browser,
        KeyContext::Queue,
        KeyContext::Popup,
    ] {
        if default_contexts.contains(&context) {
            candidates.push(context);
        }
    }
    for fallback in [KeyContext::Global, KeyContext::Composer] {
        if !candidates.contains(&fallback) {
            candidates.push(fallback);
        }
    }
    for &context in &candidates {
        if commands.iter().all(|command| command.valid_in(context)) {
            return Ok(context);
        }
    }
    let invalid = commands
        .iter()
        .find(|command| !candidates.iter().any(|context| command.valid_in(*context)))
        .or_else(|| commands.first())
        .map_or_else(|| "command".into(), KeyCommand::label);
    bail!(
        "command '{invalid}' is not valid in the context for key '{raw_key}'; qualify the key with a context such as 'picker:{}'",
        sequence.display()
    );
}

fn default_contexts_for(stroke: KeyStroke) -> Vec<KeyContext> {
    let mut contexts = Vec::new();
    for &(context, key, _) in DEFAULT_BINDINGS {
        if let Ok(sequence) = KeySequence::parse(key)
            && sequence.as_slice().first().copied() == Some(stroke)
            && !contexts.contains(&context)
        {
            contexts.push(context);
        }
    }
    contexts
}

fn validate_commands(context: KeyContext, commands: &[KeyCommand], raw_key: &str) -> Result<()> {
    for command in commands {
        if command.valid_in(context) {
            continue;
        }
        let label = command.label();
        if context == KeyContext::Shared {
            bail!(
                "command '{label}' is not valid in shared navigation context for key '{raw_key}'; shared commands must work in every widget context"
            );
        }
        let allowed = command
            .allowed_contexts()
            .iter()
            .map(|context| context.label())
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "command '{label}' is not valid in {} context for key '{raw_key}' (valid contexts: {allowed})",
            context.label()
        );
    }
    Ok(())
}

fn global_fallback_stroke_allowed(stroke: KeyStroke) -> bool {
    let modified = stroke
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    !matches!(stroke.code, KeyCode::Char(_)) || modified
}

fn parse_action_spec(spec: &KeyActionSpec) -> Result<Vec<KeyCommand>> {
    match spec {
        KeyActionSpec::One(raw) => Ok(vec![KeyCommand::parse(raw)?]),
        KeyActionSpec::Many(list) => {
            ensure!(
                !list.is_empty(),
                "keybinding command list must not be empty"
            );
            list.iter().map(|raw| KeyCommand::parse(raw)).collect()
        }
        KeyActionSpec::Chain(_) => {
            bail!("keybinding chain must end with a command or command list")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_aliases_and_default_ctrl_c_chain_are_configured() -> Result<()> {
        for alias in ["interrupt", "interrupt_or_quit", "interrupt_or_exit"] {
            let interrupt = KeyCommand::parse(alias)?;
            assert_eq!(interrupt, KeyCommand::Interrupt);
            assert_eq!(interrupt.label(), "interrupt");
        }
        for alias in ["quit", "exit", "exit_kmet"] {
            let command = KeyCommand::parse(alias)?;
            assert_eq!(command, KeyCommand::Quit);
            assert_eq!(command.label(), "exit");
        }

        let defaults = KeyBindings::defaults();
        let ctrl_c =
            KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(
            defaults
                .resolve(
                    KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                    KeyContext::Composer,
                )
                .map(|binding| (binding.commands, binding.context)),
            Some((&[KeyCommand::Interrupt][..], KeyContext::Global))
        );
        assert_eq!(
            defaults.resolve_sequence(KeyContext::Composer, &[ctrl_c]),
            SequenceResolution::CompleteAndPending(ResolvedBinding {
                commands: &[KeyCommand::Interrupt],
                context: KeyContext::Global,
            })
        );
        assert_eq!(
            defaults.resolve_sequence(KeyContext::Composer, &[ctrl_c, ctrl_c]),
            SequenceResolution::Complete(ResolvedBinding {
                commands: &[KeyCommand::Quit],
                context: KeyContext::Global,
            })
        );
        let hints = defaults.pending_hints(KeyContext::Composer, &[ctrl_c]);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].key, "C-c");
        assert_eq!(hints[0].command, "exit");
        Ok(())
    }

    #[test]
    fn copy_popup_is_bound_in_popup_context() -> Result<()> {
        for alias in ["copy_popup", "copy_popup_content", "copy_info", "copy"] {
            let command = KeyCommand::parse(alias)?;
            assert_eq!(command, KeyCommand::CopyPopup);
            assert_eq!(command.label(), "copy_popup");
        }
        let defaults = KeyBindings::defaults();
        let y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(
            defaults
                .resolve(y, KeyContext::Popup)
                .map(|binding| (binding.commands, binding.context)),
            Some((&[KeyCommand::CopyPopup][..], KeyContext::Popup))
        );
        assert!(defaults.resolve(y, KeyContext::Composer).is_none());

        let mut bad = BTreeMap::new();
        bad.insert("picker:y".into(), KeyActionSpec::One("copy_info".into()));
        assert!(KeyBindings::from_settings(&bad).is_err());
        Ok(())
    }

    #[test]
    fn parses_helix_key_notation_and_normalizes_case() -> Result<()> {
        let ctrl_g = KeyStroke::parse("C-g")?;
        assert_eq!(ctrl_g.display(), "C-g");
        assert_eq!(
            ctrl_g,
            KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL))
        );

        let alt_period = KeyStroke::parse("A-.")?;
        assert_eq!(alt_period.display(), "A-.");
        assert_eq!(
            alt_period,
            KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT))
        );
        let alt_comma = KeyStroke::parse("A-,")?;
        assert_eq!(alt_comma.display(), "A-,");
        assert_eq!(
            alt_comma,
            KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char(','), KeyModifiers::ALT))
        );

        let shift_ret = KeyStroke::parse("S-ret")?;
        assert_eq!(shift_ret.display(), "S-ret");
        assert_eq!(
            shift_ret,
            KeyStroke::from_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT))
        );

        let ctrl_shift_t = KeyStroke::parse("C-S-t")?;
        assert_eq!(ctrl_shift_t.display(), "C-S-t");
        assert_eq!(
            ctrl_shift_t,
            KeyStroke::from_key_event(KeyEvent::new(
                KeyCode::Char('T'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ))
        );
        Ok(())
    }

    #[test]
    fn overrides_unbind_with_no_op_and_support_macros_and_slash_commands() -> Result<()> {
        let mut overrides = BTreeMap::new();
        overrides.insert("C-t".into(), KeyActionSpec::One("no_op".into()));
        overrides.insert("A-t".into(), KeyActionSpec::One("next_theme".into()));
        overrides.insert("C-p".into(), KeyActionSpec::One(":model".into()));
        overrides.insert(
            "C-k".into(),
            KeyActionSpec::Many(vec!["clear_input".into(), ":clear".into()]),
        );

        let bindings = KeyBindings::from_settings(&overrides)?;
        assert!(
            bindings
                .lookup(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
                .is_none()
        );
        assert_eq!(
            bindings.lookup(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT)),
            Some(&[KeyCommand::NextTheme][..])
        );
        assert_eq!(
            bindings.lookup(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            Some(&[KeyCommand::Slash("model".into())][..])
        );
        assert_eq!(
            bindings.lookup(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)),
            Some(&[KeyCommand::ClearInput, KeyCommand::Slash("clear".into())][..])
        );
        assert!(
            bindings
                .entries()
                .iter()
                .any(|e| e.key == "C-p" && e.custom)
        );
        assert!(!bindings.entries().iter().any(|e| e.key == "C-t"));
        let sections = bindings.documentation_sections();
        let global = sections
            .iter()
            .find(|section| section.context == KeyContext::Global)
            .ok_or_else(|| anyhow::anyhow!("missing global section"))?;
        let unbound = global
            .entries
            .iter()
            .find(|entry| entry.key == "C-t")
            .ok_or_else(|| anyhow::anyhow!("missing unbound default"))?;
        assert!(unbound.unbound);
        assert!(unbound.custom);
        assert_eq!(unbound.command, "unbound");
        Ok(())
    }

    #[test]
    fn rejects_invalid_key_or_unknown_command() {
        let mut bad_key = BTreeMap::new();
        bad_key.insert("C-notakey".into(), KeyActionSpec::One("quit".into()));
        assert!(KeyBindings::from_settings(&bad_key).is_err());

        let mut bad_cmd = BTreeMap::new();
        bad_cmd.insert("C-x".into(), KeyActionSpec::One("does_not_exist".into()));
        assert!(KeyBindings::from_settings(&bad_cmd).is_err());
    }

    #[test]
    fn parses_context_scoped_keys_and_rejects_incompatible_commands() -> Result<()> {
        let mut overrides = BTreeMap::new();
        overrides.insert("picker:j".into(), KeyActionSpec::One("move_down".into()));
        overrides.insert("browser:g".into(), KeyActionSpec::One("home".into()));
        overrides.insert("shared:C-r".into(), KeyActionSpec::One("page_down".into()));
        overrides.insert(
            "conversation:C-y".into(),
            KeyActionSpec::One("clear_input".into()),
        );

        let bindings = KeyBindings::from_settings(&overrides)?;
        assert_eq!(
            bindings.resolve(
                KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
                KeyContext::Picker
            ),
            Some(ResolvedBinding {
                commands: &[KeyCommand::MoveDown],
                context: KeyContext::Picker,
            })
        );
        assert!(
            bindings
                .resolve(
                    KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
                    KeyContext::Browser
                )
                .is_some()
        );
        assert_eq!(
            bindings
                .resolve(
                    KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
                    KeyContext::Popup
                )
                .map(|resolved| (resolved.commands, resolved.context)),
            Some((&[KeyCommand::PageDown][..], KeyContext::Shared))
        );
        assert_eq!(
            bindings
                .resolve(
                    KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
                    KeyContext::Composer
                )
                .map(|resolved| resolved.commands),
            Some(&[KeyCommand::ClearInput][..])
        );

        let mut bad = BTreeMap::new();
        bad.insert("picker:C-a".into(), KeyActionSpec::One("archive".into()));
        let error = KeyBindings::from_settings(&bad)
            .err()
            .map_or_else(String::new, |error| error.to_string());
        assert!(error.contains("not valid in picker context"));
        assert!(error.contains("archive"));

        let mut bad_global = BTreeMap::new();
        bad_global.insert("global:C-m".into(), KeyActionSpec::One("move_down".into()));
        assert!(KeyBindings::from_settings(&bad_global).is_err());

        let mut bad_macro = BTreeMap::new();
        bad_macro.insert(
            "browser:C-m".into(),
            KeyActionSpec::Many(vec!["clear_query".into(), "queue_remove".into()]),
        );
        assert!(KeyBindings::from_settings(&bad_macro).is_err());

        let mut bad_shared = BTreeMap::new();
        bad_shared.insert("shared:C-a".into(), KeyActionSpec::One("accept".into()));
        assert!(KeyBindings::from_settings(&bad_shared).is_err());

        let mut bad_context = BTreeMap::new();
        bad_context.insert("widget:C-a".into(), KeyActionSpec::One("cancel".into()));
        assert!(KeyBindings::from_settings(&bad_context).is_err());

        let mut bad_slash = BTreeMap::new();
        bad_slash.insert("picker:C-x".into(), KeyActionSpec::One(":clear".into()));
        assert!(KeyBindings::from_settings(&bad_slash).is_err());
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn resolution_follows_widget_shared_global_order_and_unbound_blocks_fallback() -> Result<()> {
        let defaults = KeyBindings::defaults();
        assert_eq!(
            defaults
                .resolve(
                    KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
                    KeyContext::Picker
                )
                .map(|resolved| (resolved.commands, resolved.context)),
            Some((&[KeyCommand::MoveUp][..], KeyContext::Shared))
        );
        assert_eq!(
            defaults
                .resolve(
                    KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                    KeyContext::Browser
                )
                .map(|resolved| (resolved.commands, resolved.context)),
            Some((&[KeyCommand::ToggleSearch][..], KeyContext::Browser))
        );
        assert!(
            defaults
                .resolve(
                    KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
                    KeyContext::Picker
                )
                .is_some_and(|resolved| resolved.context == KeyContext::Global)
        );
        assert!(
            defaults
                .resolve(
                    KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
                    KeyContext::Browser
                )
                .is_some_and(|resolved| resolved.context == KeyContext::Global)
        );
        assert!(
            defaults
                .resolve(
                    KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
                    KeyContext::Browser
                )
                .is_none()
        );
        assert!(
            defaults
                .resolve(
                    KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
                    KeyContext::Picker
                )
                .is_none()
        );

        let mut overrides = BTreeMap::new();
        overrides.insert("picker:up".into(), KeyActionSpec::One("move_down".into()));
        overrides.insert("shared:down".into(), KeyActionSpec::One("move_up".into()));
        overrides.insert("picker:esc".into(), KeyActionSpec::One("no_op".into()));
        overrides.insert("global:C-m".into(), KeyActionSpec::One("next_theme".into()));
        let bindings = KeyBindings::from_settings(&overrides)?;
        assert_eq!(
            bindings
                .resolve(
                    KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
                    KeyContext::Picker
                )
                .map(|resolved| (resolved.commands, resolved.context)),
            Some((&[KeyCommand::MoveDown][..], KeyContext::Picker))
        );
        assert_eq!(
            bindings
                .resolve(
                    KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                    KeyContext::Picker
                )
                .map(|resolved| (resolved.commands, resolved.context)),
            Some((&[KeyCommand::MoveUp][..], KeyContext::Shared))
        );
        assert_eq!(
            bindings
                .resolve(
                    KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                    KeyContext::Browser
                )
                .map(|resolved| (resolved.commands, resolved.context)),
            Some((&[KeyCommand::MoveUp][..], KeyContext::Shared))
        );
        assert!(
            bindings
                .resolve(
                    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                    KeyContext::Picker
                )
                .is_none()
        );
        assert!(
            bindings
                .resolve(
                    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                    KeyContext::Browser
                )
                .is_some()
        );
        assert!(
            bindings
                .resolve(
                    KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL),
                    KeyContext::Queue
                )
                .is_some_and(|resolved| resolved.context == KeyContext::Global)
        );
        assert!(
            bindings
                .resolve(
                    KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE),
                    KeyContext::Queue
                )
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn documentation_sections_include_widget_shared_custom_and_unbound_rows() -> Result<()> {
        let mut overrides = BTreeMap::new();
        overrides.insert("browser:tab".into(), KeyActionSpec::One("no_op".into()));
        overrides.insert(
            "picker:C-k".into(),
            KeyActionSpec::Many(vec!["clear_query".into(), "move_down".into()]),
        );
        overrides.insert("browser:C-r".into(), KeyActionSpec::One("archive".into()));
        let bindings = KeyBindings::from_settings(&overrides)?;
        let sections = bindings.documentation_sections();
        let contexts: Vec<KeyContext> = sections.iter().map(|section| section.context).collect();
        assert_eq!(contexts, KeyContext::DOCUMENTED);

        let picker = sections
            .iter()
            .find(|section| section.context == KeyContext::Picker)
            .ok_or_else(|| anyhow::anyhow!("missing picker section"))?;
        let shared_up = picker
            .entries
            .iter()
            .find(|entry| entry.key == "up")
            .ok_or_else(|| anyhow::anyhow!("missing shared up in picker"))?;
        assert_eq!(shared_up.context, "shared");
        assert_eq!(shared_up.command, "move_up");
        let custom = picker
            .entries
            .iter()
            .find(|entry| entry.key == "C-k")
            .ok_or_else(|| anyhow::anyhow!("missing custom picker macro"))?;
        assert_eq!(custom.context, "picker");
        assert_eq!(custom.command, "clear_query, move_down");
        assert!(custom.custom);

        let browser = sections
            .iter()
            .find(|section| section.context == KeyContext::Browser)
            .ok_or_else(|| anyhow::anyhow!("missing browser section"))?;
        let tab = browser
            .entries
            .iter()
            .find(|entry| entry.key == "tab")
            .ok_or_else(|| anyhow::anyhow!("missing unbound tab"))?;
        assert!(tab.unbound);
        assert_eq!(tab.command, "unbound");
        assert_eq!(tab.context, "browser");
        assert!(
            browser
                .entries
                .iter()
                .any(|entry| entry.key == "C-r" && entry.command == "archive" && entry.custom)
        );
        assert!(
            browser
                .entries
                .iter()
                .any(|entry| entry.key == "up" && entry.context == "shared")
        );
        for section in &sections {
            for entry in &section.entries {
                assert_ne!(entry.key, "");
                assert_ne!(entry.command, "");
                assert_ne!(entry.context, "");
                assert_ne!(entry.description, "");
            }
        }
        Ok(())
    }
    #[test]
    fn key_chains_resolve_flat_and_nested_bindings_with_hints() -> Result<()> {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "composer:g g".into(),
            KeyActionSpec::One("move_line_start".into()),
        );
        let mut children = BTreeMap::new();
        children.insert("x".into(), KeyActionSpec::One("clear_input".into()));
        children.insert("y".into(), KeyActionSpec::One("move_line_end".into()));
        overrides.insert("composer:g".into(), KeyActionSpec::Chain(children));
        overrides.insert(
            "composer:q q q".into(),
            KeyActionSpec::One("history_prev".into()),
        );

        let bindings = KeyBindings::from_settings(&overrides)?;
        let g = KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        let gx = [
            g,
            KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
        ];
        assert_eq!(
            bindings.resolve_sequence(KeyContext::Composer, &[g]),
            SequenceResolution::Pending
        );
        let hints = bindings.pending_hints(KeyContext::Composer, &[g]);
        assert_eq!(hints.len(), 3);
        assert!(hints.iter().any(|hint| {
            hint.key == "g" && hint.command == "move_line_start" && !hint.description.is_empty()
        }));
        assert!(
            hints
                .iter()
                .any(|hint| hint.key == "x" && hint.command == "clear_input")
        );
        assert!(
            hints
                .iter()
                .any(|hint| hint.key == "y" && hint.command == "move_line_end")
        );

        let resolved = bindings.resolve_sequence(KeyContext::Composer, &gx);
        assert!(matches!(
            resolved,
            SequenceResolution::Complete(ResolvedBinding {
                commands: [KeyCommand::ClearInput],
                context: KeyContext::Composer,
            })
        ));

        let q = KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert_eq!(
            bindings.resolve_sequence(KeyContext::Composer, &[q]),
            SequenceResolution::Pending
        );
        let hints = bindings.pending_hints(KeyContext::Composer, &[q]);
        assert_eq!(hints.len(), 1);
        assert!(
            hints
                .iter()
                .any(|hint| hint.key == "q q" && hint.command == "history_prev")
        );
        assert_eq!(
            bindings.resolve_sequence(KeyContext::Composer, &[q, q]),
            SequenceResolution::Pending
        );
        let hints = bindings.pending_hints(KeyContext::Composer, &[q, q]);
        assert_eq!(hints.len(), 1);
        assert!(
            hints
                .iter()
                .any(|hint| hint.key == "q" && hint.command == "history_prev")
        );
        assert!(matches!(
            bindings.resolve_sequence(KeyContext::Composer, &[q, q, q]),
            SequenceResolution::Complete(ResolvedBinding {
                commands: [KeyCommand::HistoryPrev],
                context: KeyContext::Composer,
            })
        ));

        let sections = bindings.documentation_sections();
        let composer = sections
            .iter()
            .find(|section| section.context == KeyContext::Composer)
            .ok_or_else(|| anyhow::anyhow!("missing composer section"))?;
        assert!(
            composer.entries.iter().any(|entry| {
                entry.key == "g x" && entry.command == "clear_input" && entry.custom
            })
        );
        assert!(composer.entries.iter().any(|entry| {
            entry.key == "g g" && entry.command == "move_line_start" && entry.custom
        }));
        Ok(())
    }

    #[test]
    fn key_chain_prefix_overlap_runs_short_binding_and_keeps_chain_pending() -> Result<()> {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "composer:g".into(),
            KeyActionSpec::One("move_line_start".into()),
        );
        overrides.insert(
            "composer:g g".into(),
            KeyActionSpec::One("move_line_end".into()),
        );
        let bindings = KeyBindings::from_settings(&overrides)?;
        let g = KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        assert_eq!(
            bindings.resolve_sequence(KeyContext::Composer, &[g]),
            SequenceResolution::CompleteAndPending(ResolvedBinding {
                commands: &[KeyCommand::MoveLineStart],
                context: KeyContext::Composer,
            })
        );
        let hints = bindings.pending_hints(KeyContext::Composer, &[g]);
        assert_eq!(hints.len(), 1);
        assert!(
            hints
                .iter()
                .any(|hint| hint.key == "g" && hint.command == "move_line_end")
        );
        assert_eq!(
            bindings.resolve_sequence(KeyContext::Composer, &[g, g]),
            SequenceResolution::Complete(ResolvedBinding {
                commands: &[KeyCommand::MoveLineEnd],
                context: KeyContext::Composer,
            })
        );

        let mut unbound_prefix = BTreeMap::new();
        unbound_prefix.insert("global:C-c".into(), KeyActionSpec::One("no_op".into()));
        unbound_prefix.insert("global:C-c C-c".into(), KeyActionSpec::One("no_op".into()));
        unbound_prefix.insert(
            "global:C-c x".into(),
            KeyActionSpec::One("next_theme".into()),
        );
        let bindings = KeyBindings::from_settings(&unbound_prefix)?;
        let ctrl_c =
            KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let x = KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!(
            bindings.resolve_sequence(KeyContext::Composer, &[ctrl_c]),
            SequenceResolution::Pending
        );
        let hints = bindings.pending_hints(KeyContext::Composer, &[ctrl_c]);
        assert_eq!(hints.len(), 1);
        assert!(
            hints
                .iter()
                .any(|hint| hint.key == "x" && hint.command == "next_theme")
        );
        assert_eq!(
            bindings.resolve_sequence(KeyContext::Composer, &[ctrl_c, x]),
            SequenceResolution::Complete(ResolvedBinding {
                commands: &[KeyCommand::NextTheme],
                context: KeyContext::Global,
            })
        );
        Ok(())
    }

    #[test]
    fn key_binding_context_sections_scope_entries_and_nested_tables() -> Result<()> {
        let mut global = BTreeMap::new();
        global.insert("C-c C-c".into(), KeyActionSpec::One("no_op".into()));
        let mut ctrl_c_children = BTreeMap::new();
        ctrl_c_children.insert("C-x".into(), KeyActionSpec::One("exit".into()));
        global.insert("C-c".into(), KeyActionSpec::Chain(ctrl_c_children));
        let mut composer = BTreeMap::new();
        composer.insert("A-x".into(), KeyActionSpec::One("exit".into()));
        let mut overrides = BTreeMap::new();
        overrides.insert("global".into(), KeyActionSpec::Chain(global));
        overrides.insert("composer".into(), KeyActionSpec::Chain(composer));

        let bindings = KeyBindings::from_settings(&overrides)?;
        let ctrl_c =
            KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let ctrl_x =
            KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        let alt_x = KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));

        assert_eq!(
            bindings.resolve_sequence(KeyContext::Composer, &[ctrl_c]),
            SequenceResolution::CompleteAndPending(ResolvedBinding {
                commands: &[KeyCommand::Interrupt],
                context: KeyContext::Global,
            })
        );
        let hints = bindings.pending_hints(KeyContext::Composer, &[ctrl_c]);
        assert_eq!(hints.len(), 1);
        assert!(
            hints
                .iter()
                .any(|hint| hint.key == "C-x" && hint.command == "exit")
        );
        assert_eq!(
            bindings.resolve_sequence(KeyContext::Composer, &[ctrl_c, ctrl_x]),
            SequenceResolution::Complete(ResolvedBinding {
                commands: &[KeyCommand::Quit],
                context: KeyContext::Global,
            })
        );
        assert_eq!(
            bindings.resolve_sequence(KeyContext::Composer, &[alt_x]),
            SequenceResolution::Complete(ResolvedBinding {
                commands: &[KeyCommand::Quit],
                context: KeyContext::Composer,
            })
        );

        let mut bad = BTreeMap::new();
        bad.insert("global".into(), KeyActionSpec::One("exit".into()));
        let error = KeyBindings::from_settings(&bad)
            .err()
            .map_or_else(String::new, |error| error.to_string());
        assert!(error.contains("must contain a table"));
        Ok(())
    }

    #[test]
    fn key_chains_respect_widget_layer_priority() -> Result<()> {
        let mut overrides = BTreeMap::new();
        overrides.insert("picker:z z".into(), KeyActionSpec::One("move_down".into()));
        let bindings = KeyBindings::from_settings(&overrides)?;
        let z = KeyStroke::from_key_event(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE));
        assert_eq!(
            bindings.resolve_sequence(KeyContext::Picker, &[z]),
            SequenceResolution::Pending
        );
        assert_eq!(
            bindings.resolve_sequence(KeyContext::Picker, &[z, z]),
            SequenceResolution::Complete(ResolvedBinding {
                commands: &[KeyCommand::MoveDown],
                context: KeyContext::Picker,
            })
        );
        assert_eq!(
            bindings.resolve_sequence(KeyContext::Browser, &[z]),
            SequenceResolution::None
        );
        Ok(())
    }
}
