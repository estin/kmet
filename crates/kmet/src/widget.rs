//! Generalized interactive widgets for slash commands.

use ante_protocol_shape::ModelSpec;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Identifies which command owns an interactive picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WidgetTarget {
    Model,
}

/// Async data request triggered when a widget opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WidgetLoad {
    Models,
}

/// Async result delivered back to an open widget.
#[derive(Debug)]
pub(crate) enum WidgetUpdate {
    Models(Result<Vec<ModelSpec>, String>),
}

/// One selectable entry in a [`Picker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PickerItem {
    pub(crate) value: String,
    pub(crate) label: String,
    pub(crate) detail: Option<String>,
    pub(crate) active: bool,
}

/// Lifecycle state of a [`Picker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PickerState {
    Loading(String),
    Ready,
    Error(String),
}

/// Result of routing a key event to an [`InteractiveWidget`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WidgetEvent {
    None,
    Cancel,
    Select {
        target: WidgetTarget,
        item: PickerItem,
    },
}

/// Active interactive UI widget rendered above the composer.
#[derive(Clone, Debug)]
pub(crate) enum InteractiveWidget {
    Picker(Picker),
}

impl InteractiveWidget {
    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> WidgetEvent {
        match self {
            Self::Picker(picker) => picker.handle_key(key),
        }
    }

    pub(crate) fn desired_height(&self, max_height: u16) -> u16 {
        match self {
            Self::Picker(picker) => picker.desired_height(max_height),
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
    pub(crate) scroll: usize,
    pub(crate) state: PickerState,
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
            scroll: 0,
            state: PickerState::Loading(loading_message.into()),
        }
    }

    #[cfg(test)]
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
        self.state = PickerState::Ready;
        self.apply_filter(true);
    }

    pub(crate) fn set_error(&mut self, error: impl Into<String>) {
        self.state = PickerState::Error(error.into());
    }

    pub(crate) fn desired_height(&self, max_height: u16) -> u16 {
        let rows = match &self.state {
            PickerState::Loading(_) | PickerState::Error(_) => 3,
            PickerState::Ready => {
                // Top border + header + filter line + list rows (at least 1 for empty message).
                let list_rows = self.filtered.len().clamp(1, Self::MAX_VISIBLE_ROWS);
                u16::try_from(list_rows + 3).unwrap_or(u16::MAX)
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

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> WidgetEvent {
        if key.code == KeyCode::Esc
            || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c'))
        {
            return WidgetEvent::Cancel;
        }

        if !matches!(self.state, PickerState::Ready) {
            return WidgetEvent::None;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('p' | 'k') => self.move_selection(-1),
                KeyCode::Char('n' | 'j') => self.move_selection(1),
                KeyCode::Char('u') => {
                    self.filter.clear();
                    self.apply_filter(true);
                }
                _ => {}
            }
            return WidgetEvent::None;
        }

        match key.code {
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::PageUp => self.move_selection(-5),
            KeyCode::PageDown => self.move_selection(5),
            KeyCode::Home => {
                self.selected = 0;
                self.scroll = 0;
            }
            KeyCode::End => {
                if !self.filtered.is_empty() {
                    self.selected = self.filtered.len() - 1;
                }
            }
            KeyCode::Enter => {
                if let Some(&item_index) = self.filtered.get(self.selected)
                    && let Some(item) = self.items.get(item_index)
                {
                    return WidgetEvent::Select {
                        target: self.target,
                        item: item.clone(),
                    };
                }
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.apply_filter(false);
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::ALT) => {
                self.filter.push(ch);
                self.apply_filter(false);
            }
            _ => {}
        }
        WidgetEvent::None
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
    }

    fn apply_filter(&mut self, prefer_active: bool) {
        let query = self.filter.trim().to_ascii_lowercase();
        self.filtered.clear();
        for (index, item) in self.items.iter().enumerate() {
            if query.is_empty() || item_matches(item, &query) {
                self.filtered.push(index);
            }
        }
        if self.filtered.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        if prefer_active
            && let Some(active_pos) = self
                .filtered
                .iter()
                .position(|&index| self.items.get(index).is_some_and(|item| item.active))
        {
            self.selected = active_pos;
        } else {
            self.selected = self.selected.min(self.filtered.len() - 1);
        }
        self.sync_scroll(Self::MAX_VISIBLE_ROWS);
    }
}

fn item_matches(item: &PickerItem, query_lower: &str) -> bool {
    item.label.to_ascii_lowercase().contains(query_lower)
        || item.value.to_ascii_lowercase().contains(query_lower)
        || item
            .detail
            .as_deref()
            .is_some_and(|detail| detail.to_ascii_lowercase().contains(query_lower))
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
            },
            PickerItem {
                value: "claude-sonnet-4".into(),
                label: "claude-sonnet-4".into(),
                detail: Some("Claude Sonnet 4 · 200k ctx".into()),
                active: true,
            },
            PickerItem {
                value: "gemini-2.5-pro".into(),
                label: "gemini-2.5-pro".into(),
                detail: Some("1000k ctx".into()),
                active: false,
            },
        ]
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
                item: sample_items()[2].clone(),
            }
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
}
