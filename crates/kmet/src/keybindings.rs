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

/// Bindable commands supported in `[keys]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KeyCommand {
    Submit,
    InsertNewline,
    InterruptOrQuit,
    InterruptOrClear,
    Quit,
    QuitIfEmpty,
    OpenEditor,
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
    NoOp,
    /// Run a slash command (configured as `:model` or `/model`).
    Slash(String),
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
            "interrupt_or_quit" => Self::InterruptOrQuit,
            "interrupt_or_clear" => Self::InterruptOrClear,
            "quit" => Self::Quit,
            "quit_if_empty" => Self::QuitIfEmpty,
            "open_editor" => Self::OpenEditor,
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
            "no_op" => Self::NoOp,
            other => bail!("unknown keybinding command '{other}'"),
        };
        Ok(command)
    }

    /// Canonical command label shown in `/keybindings`.
    #[must_use]
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Submit => "submit".into(),
            Self::InsertNewline => "insert_newline".into(),
            Self::InterruptOrQuit => "interrupt_or_quit".into(),
            Self::InterruptOrClear => "interrupt_or_clear".into(),
            Self::Quit => "quit".into(),
            Self::QuitIfEmpty => "quit_if_empty".into(),
            Self::OpenEditor => "open_editor".into(),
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
            Self::NoOp => "no_op".into(),
            Self::Slash(cmd) => format!(":{cmd}"),
        }
    }

    /// Short description shown in `/keybindings`.
    #[must_use]
    pub(crate) fn description(&self) -> String {
        match self {
            Self::Submit => "Send the prompt".into(),
            Self::InsertNewline => "Insert a newline".into(),
            Self::InterruptOrQuit => "Interrupt running turn, or exit when idle".into(),
            Self::InterruptOrClear => "Interrupt running turn, or clear the draft".into(),
            Self::Quit => "Exit Kmet".into(),
            Self::QuitIfEmpty => "Exit when idle and draft is empty".into(),
            Self::OpenEditor => "Edit the draft in $VISUAL or $EDITOR".into(),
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
            Self::NoOp => "Unbound".into(),
            Self::Slash(cmd) => format!("Run /{cmd}"),
        }
    }
}

/// One active binding displayed in the `/keybindings` popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeyBindingEntry {
    pub(crate) key: String,
    pub(crate) command: String,
    pub(crate) description: String,
    pub(crate) custom: bool,
}

#[derive(Clone, Debug)]
struct StoredBinding {
    commands: Vec<KeyCommand>,
    custom: bool,
    order: usize,
}

/// Active keybinding table combining built-in defaults with `[keys]` overrides.
#[derive(Clone, Debug)]
pub(crate) struct KeyBindings {
    map: HashMap<KeyStroke, StoredBinding>,
}

const DEFAULT_BINDINGS: &[(&str, &str)] = &[
    ("ret", "submit"),
    ("S-ret", "insert_newline"),
    ("A-ret", "insert_newline"),
    ("C-j", "insert_newline"),
    ("C-c", "interrupt_or_quit"),
    ("esc", "interrupt_or_clear"),
    ("C-d", "quit_if_empty"),
    ("C-g", "open_editor"),
    ("C-o", "toggle_output"),
    ("C-q", "show_queue"),
    ("C-t", "next_theme"),
    ("A-.", "increase_effort"),
    ("A-,", "decrease_effort"),
    ("C-a", "move_line_start"),
    ("C-e", "move_line_end"),
    ("home", "move_line_start"),
    ("end", "move_line_end"),
    ("left", "move_left"),
    ("right", "move_right"),
    ("up", "move_up_or_scroll_up"),
    ("down", "move_down_or_scroll_down"),
    ("C-p", "history_prev"),
    ("C-n", "history_next"),
    ("backspace", "delete_char_backward"),
    ("del", "delete_char_forward"),
    ("pageup", "scroll_up_page"),
    ("pagedown", "scroll_down_page"),
];

impl KeyBindings {
    /// Built-in default keybindings.
    #[must_use]
    pub(crate) fn defaults() -> Self {
        let mut map = HashMap::with_capacity(DEFAULT_BINDINGS.len());
        for (order, (key, cmd)) in DEFAULT_BINDINGS.iter().enumerate() {
            if let (Ok(stroke), Ok(command)) = (KeyStroke::parse(key), KeyCommand::parse(cmd)) {
                map.insert(
                    stroke,
                    StoredBinding {
                        commands: vec![command],
                        custom: false,
                        order,
                    },
                );
            }
        }
        Self { map }
    }

    /// Build keybindings by overlaying `[keys]` config onto built-in defaults.
    pub(crate) fn from_settings(overrides: &BTreeMap<String, KeyActionSpec>) -> Result<Self> {
        let mut bindings = Self::defaults();
        let mut next_order = DEFAULT_BINDINGS.len();
        for (raw_key, spec) in overrides {
            let stroke = KeyStroke::parse(raw_key)?;
            let commands = parse_action_spec(spec)?;
            let order = bindings
                .map
                .get(&stroke)
                .map_or(next_order, |existing| existing.order);
            if order == next_order {
                next_order += 1;
            }
            if commands.len() == 1 && commands[0] == KeyCommand::NoOp {
                bindings.map.remove(&stroke);
            } else {
                bindings.map.insert(
                    stroke,
                    StoredBinding {
                        commands,
                        custom: true,
                        order,
                    },
                );
            }
        }
        Ok(bindings)
    }

    /// Look up the command sequence bound to `key`.
    #[must_use]
    pub(crate) fn lookup(&self, key: KeyEvent) -> Option<&[KeyCommand]> {
        let stroke = KeyStroke::from_key_event(key);
        self.map
            .get(&stroke)
            .map(|binding| binding.commands.as_slice())
    }

    /// Return all active keybindings in stable display order.
    #[must_use]
    pub(crate) fn entries(&self) -> Vec<KeyBindingEntry> {
        let mut rows: Vec<(usize, KeyBindingEntry)> = self
            .map
            .iter()
            .map(|(stroke, binding)| {
                let command = binding
                    .commands
                    .iter()
                    .map(KeyCommand::label)
                    .collect::<Vec<_>>()
                    .join(", ");
                let description = binding
                    .commands
                    .iter()
                    .map(KeyCommand::description)
                    .collect::<Vec<_>>()
                    .join("; ");
                (
                    binding.order,
                    KeyBindingEntry {
                        key: stroke.display(),
                        command,
                        description,
                        custom: binding.custom,
                    },
                )
            })
            .collect();
        rows.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.key.cmp(&right.1.key))
        });
        rows.into_iter().map(|(_, entry)| entry).collect()
    }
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
