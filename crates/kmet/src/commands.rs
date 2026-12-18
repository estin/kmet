//! Slash command registry and autosuggest matching with inline hints.

/// Metadata for a built-in slash command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlashCommandSpec {
    pub(crate) name: &'static str,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) args_hint: &'static str,
    pub(crate) description: &'static str,
    pub(crate) takes_args: bool,
}

/// All built-in slash commands in display order.
pub(crate) const COMMANDS: &[SlashCommandSpec] = &[
    SlashCommandSpec {
        name: "model",
        aliases: &["models"],
        args_hint: "[id]",
        description: "Choose or switch the active model",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "session",
        aliases: &["sessions"],
        args_hint: "[filter]",
        description: "Browse, search, and switch sessions",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "rename",
        aliases: &[],
        args_hint: "<name>",
        description: "Rename the current session",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "copy",
        aliases: &[],
        args_hint: "",
        description: "Copy the last model output",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "clear",
        aliases: &["new"],
        args_hint: "",
        description: "Start a fresh conversation",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "editor",
        aliases: &["edit"],
        args_hint: "",
        description: "Edit the draft in an external editor",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "keybindings",
        aliases: &["keys"],
        args_hint: "",
        description: "View active keybindings in a read-only popup",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "resume",
        aliases: &[],
        args_hint: "<id>",
        description: "Resume a saved session by id",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "search",
        aliases: &[],
        args_hint: "<query>",
        description: "Search saved sessions by content",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "delete",
        aliases: &[],
        args_hint: "<id>",
        description: "Delete a saved session",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "export",
        aliases: &[],
        args_hint: "<id> <md|json|jsonl> [path]",
        description: "Export a session to a file or chat",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "help",
        aliases: &[],
        args_hint: "",
        description: "Show slash commands in a read-only popup",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "quit",
        aliases: &["exit"],
        args_hint: "",
        description: "Exit Kmet",
        takes_args: false,
    },
];

/// Look up a command by exact name or alias (case-insensitive).
#[must_use]
pub(crate) fn find_command(name: &str) -> Option<&'static SlashCommandSpec> {
    let lower = name.to_ascii_lowercase();
    COMMANDS
        .iter()
        .find(|spec| spec.name == lower || spec.aliases.contains(&lower.as_str()))
}

/// Format a command name with its aliases for display (for example, `/model (/models)`).
#[must_use]
pub(crate) fn command_label(spec: &SlashCommandSpec) -> String {
    if spec.aliases.is_empty() {
        return format!("/{}", spec.name);
    }
    let aliases = spec
        .aliases
        .iter()
        .map(|alias| format!("/{alias}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("/{} ({aliases})", spec.name)
}

/// Lightweight autosuggest state attached to the composer.
#[derive(Clone, Debug, Default)]
pub(crate) struct SlashSuggest {
    pub(crate) selected: usize,
    pub(crate) scroll: usize,
    pub(crate) dismissed: bool,
}

impl SlashSuggest {
    pub(crate) const MAX_VISIBLE_ROWS: usize = 6;

    /// Reset selection and reopen suggestions after the input text changes.
    pub(crate) fn reset(&mut self) {
        self.selected = 0;
        self.scroll = 0;
        self.dismissed = false;
    }

    /// Hide the suggestion dropdown without altering the draft.
    pub(crate) fn dismiss(&mut self) {
        self.dismissed = true;
    }

    /// Return ranked command matches for the current draft, or empty when inactive.
    #[must_use]
    pub(crate) fn matches(&self, input: &str) -> Vec<&'static SlashCommandSpec> {
        if self.dismissed || input.contains('\n') || input.chars().any(char::is_whitespace) {
            return Vec::new();
        }
        let Some(query) = input.strip_prefix('/') else {
            return Vec::new();
        };
        if query.is_empty() {
            return COMMANDS.iter().collect();
        }
        let query_lower = query.to_ascii_lowercase();
        let mut name_prefix = Vec::new();
        let mut alias_prefix = Vec::new();
        let mut substring = Vec::new();

        for spec in COMMANDS {
            if spec.name.starts_with(&query_lower) {
                name_prefix.push(spec);
            } else if spec
                .aliases
                .iter()
                .any(|alias| alias.starts_with(&query_lower))
            {
                alias_prefix.push(spec);
            } else if spec.name.contains(&query_lower)
                || spec
                    .aliases
                    .iter()
                    .any(|alias| alias.contains(&query_lower))
                || spec.description.to_ascii_lowercase().contains(&query_lower)
            {
                substring.push(spec);
            }
        }

        name_prefix.extend(alias_prefix);
        name_prefix.extend(substring);
        name_prefix
    }

    /// Return the currently highlighted suggestion, clamping `selected` cleanly.
    #[must_use]
    pub(crate) fn selected_match(&self, input: &str) -> Option<&'static SlashCommandSpec> {
        let matches = self.matches(input);
        if matches.is_empty() {
            return None;
        }
        let index = self.selected.min(matches.len() - 1);
        Some(matches[index])
    }

    /// Move selection up by one row, wrapping to the bottom.
    pub(crate) fn move_up(&mut self, len: usize) {
        if len == 0 {
            self.selected = 0;
            return;
        }
        if self.selected == 0 || self.selected >= len {
            self.selected = len - 1;
        } else {
            self.selected -= 1;
        }
    }

    /// Move selection down by one row, wrapping to the top.
    pub(crate) fn move_down(&mut self, len: usize) {
        if len == 0 {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected + 1) % len;
    }

    /// Keep `selected` and `scroll` within bounds for the visible row count.
    pub(crate) fn sync_scroll(&mut self, len: usize, visible_rows: usize) {
        if len == 0 {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        self.selected = self.selected.min(len - 1);
        if visible_rows == 0 {
            self.scroll = 0;
            return;
        }
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + visible_rows {
            self.scroll = self.selected + 1 - visible_rows;
        }
        let max_scroll = len.saturating_sub(visible_rows);
        self.scroll = self.scroll.min(max_scroll);
    }

    /// Desired vertical height (including top border and header) for the suggestion pane.
    #[must_use]
    pub(crate) fn desired_height(&self, input: &str, max_height: u16) -> u16 {
        let count = self.matches(input).len();
        if count == 0 {
            return 0;
        }
        let rows = count.min(Self::MAX_VISIBLE_ROWS);
        // 1 top border + 1 header + visible rows
        let height = u16::try_from(rows.saturating_add(2)).unwrap_or(u16::MAX);
        height.min(max_height)
    }

    /// Inline ghost hint appended after the cursor in the composer.
    #[must_use]
    pub(crate) fn inline_hint(&self, input: &str) -> Option<String> {
        if input.contains('\n') {
            return None;
        }
        let slash = input.strip_prefix('/')?;
        if let Some((cmd, rest)) = slash.split_once(char::is_whitespace) {
            if !rest.is_empty() {
                return None;
            }
            let spec = find_command(cmd)?;
            return (!spec.args_hint.is_empty()).then(|| spec.args_hint.to_string());
        }

        let spec = self.selected_match(input)?;
        let query_lower = slash.to_ascii_lowercase();
        if slash.is_empty() {
            let mut hint = spec.name.to_string();
            if !spec.args_hint.is_empty() {
                hint.push(' ');
                hint.push_str(spec.args_hint);
            }
            return Some(hint);
        }
        if spec.name.starts_with(&query_lower) {
            let suffix = &spec.name[slash.len()..];
            let mut hint = suffix.to_string();
            if !spec.args_hint.is_empty() {
                hint.push(' ');
                hint.push_str(spec.args_hint);
            }
            return (!hint.is_empty()).then_some(hint);
        }
        if spec.aliases.contains(&query_lower.as_str()) && !spec.args_hint.is_empty() {
            return Some(format!(" {}", spec.args_hint));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_rank_name_prefix_before_alias_and_substring() {
        let suggest = SlashSuggest::default();
        let all = suggest.matches("/");
        assert_eq!(all.len(), COMMANDS.len());

        let m = suggest.matches("/mo");
        assert_eq!(m.first().map(|spec| spec.name), Some("model"));

        let alias = suggest.matches("/exi");
        assert_eq!(alias.first().map(|spec| spec.name), Some("quit"));

        let desc = suggest.matches("/clipboard");
        assert_eq!(desc.len(), 0);
        let desc_output = suggest.matches("/output");
        assert_eq!(desc_output.first().map(|spec| spec.name), Some("copy"));
    }

    #[test]
    fn inline_hint_completes_prefix_and_shows_argument_hint() {
        let suggest = SlashSuggest::default();
        assert_eq!(suggest.inline_hint("/ren").as_deref(), Some("ame <name>"));
        assert_eq!(suggest.inline_hint("/rename").as_deref(), Some(" <name>"));
        assert_eq!(suggest.inline_hint("/rename ").as_deref(), Some("<name>"));
        assert_eq!(suggest.inline_hint("/rename my chat"), None);
        assert_eq!(suggest.inline_hint("/cop").as_deref(), Some("y"));
        assert_eq!(suggest.inline_hint("/copy"), None);
    }

    #[test]
    fn dismissed_hides_matches_until_reset() {
        let mut suggest = SlashSuggest::default();
        assert_ne!(suggest.matches("/m").len(), 0);
        suggest.dismiss();
        assert_eq!(suggest.matches("/m").len(), 0);
        assert_eq!(suggest.inline_hint("/m"), None);
        suggest.reset();
        assert_ne!(suggest.matches("/m").len(), 0);
    }
}
