//! Slash command registry and autosuggest matching with inline hints.

use crate::skills::{Skill, SkillCatalog};

/// Metadata for a built-in slash command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlashCommandSpec {
    pub(crate) name: &'static str,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) args_hint: &'static str,
    pub(crate) description: &'static str,
    pub(crate) takes_args: bool,
}

/// One autosuggest choice: a built-in command or a loaded skill command.
#[derive(Clone, Copy)]
pub(crate) enum SlashChoice<'a> {
    Builtin(&'static SlashCommandSpec),
    Skill(&'a Skill),
}

impl SlashChoice<'_> {
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Builtin(spec) => spec.name,
            Self::Skill(skill) => &skill.name,
        }
    }

    pub(crate) fn args_hint(&self) -> &str {
        match self {
            Self::Builtin(spec) => spec.args_hint,
            Self::Skill(_) => "[args]",
        }
    }

    pub(crate) fn description(&self) -> &str {
        match self {
            Self::Builtin(spec) => spec.description,
            Self::Skill(skill) => &skill.description,
        }
    }

    pub(crate) fn takes_args(&self) -> bool {
        match self {
            Self::Builtin(spec) => spec.takes_args,
            Self::Skill(_) => true,
        }
    }

    pub(crate) fn is_skill(&self) -> bool {
        matches!(self, Self::Skill(_))
    }
}

fn skill_choices(skills: &SkillCatalog) -> impl Iterator<Item = SlashChoice<'_>> {
    skills
        .skills()
        .iter()
        .filter(|skill| find_command(&skill.name).is_none())
        .map(SlashChoice::Skill)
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
        aliases: &["name"],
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
        description: "View keybindings grouped by context",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "resume",
        aliases: &[],
        args_hint: "[id]",
        description: "Browse sessions or resume one by id",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "mcp",
        aliases: &[],
        args_hint: "",
        description: "Inspect MCP servers and disconnect them",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "queue",
        aliases: &["queued"],
        args_hint: "",
        description: "Inspect and remove queued messages",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "info",
        aliases: &[],
        args_hint: "",
        description: "Show details about the session",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "logs",
        aliases: &["log"],
        args_hint: "",
        description: "Show recent session logs and log file path",
        takes_args: false,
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
        args_hint: "[id] [md|json|jsonl] [path]",
        description: "Export a session to a file or chat",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "skill",
        aliases: &[],
        args_hint: "<name> [args]",
        description: "Use a loaded skill in the conversation",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "skills",
        aliases: &[],
        args_hint: "",
        description: "List loaded skills",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "help",
        aliases: &[],
        args_hint: "",
        description: "Show slash commands in a read-only popup",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "exit",
        aliases: &["quit"],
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
    pub(crate) fn matches<'a>(
        &self,
        input: &str,
        skills: &'a SkillCatalog,
    ) -> Vec<SlashChoice<'a>> {
        if self.dismissed || input.contains('\n') || input.chars().any(char::is_whitespace) {
            return Vec::new();
        }
        let Some(query) = input.strip_prefix('/') else {
            return Vec::new();
        };
        if query.is_empty() {
            let mut all: Vec<SlashChoice<'a>> = COMMANDS.iter().map(SlashChoice::Builtin).collect();
            all.extend(skill_choices(skills));
            return all;
        }
        let query_lower = query.to_ascii_lowercase();
        let mut name_prefix = Vec::new();
        let mut alias_prefix = Vec::new();
        let mut substring = Vec::new();

        for spec in COMMANDS {
            if spec.name.starts_with(&query_lower) {
                name_prefix.push(SlashChoice::Builtin(spec));
            } else if spec
                .aliases
                .iter()
                .any(|alias| alias.starts_with(&query_lower))
            {
                alias_prefix.push(SlashChoice::Builtin(spec));
            } else if spec.name.contains(&query_lower)
                || spec
                    .aliases
                    .iter()
                    .any(|alias| alias.contains(&query_lower))
                || spec.description.to_ascii_lowercase().contains(&query_lower)
            {
                substring.push(SlashChoice::Builtin(spec));
            }
        }

        let mut skill_prefix = Vec::new();
        let mut skill_substring = Vec::new();
        for choice in skill_choices(skills) {
            if choice.name().starts_with(&query_lower) {
                skill_prefix.push(choice);
            } else if choice.name().contains(&query_lower)
                || choice
                    .description()
                    .to_ascii_lowercase()
                    .contains(&query_lower)
            {
                skill_substring.push(choice);
            }
        }

        let mut out = name_prefix;
        out.extend(alias_prefix);
        out.extend(skill_prefix);
        out.extend(substring);
        out.extend(skill_substring);
        out
    }

    /// Return the currently highlighted suggestion, clamping `selected` cleanly.
    #[must_use]
    pub(crate) fn selected_match<'a>(
        &self,
        input: &str,
        skills: &'a SkillCatalog,
    ) -> Option<SlashChoice<'a>> {
        let matches = self.matches(input, skills);
        let last = matches.len().checked_sub(1)?;
        matches.get(self.selected.min(last)).copied()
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
    pub(crate) fn desired_height(
        &self,
        input: &str,
        skills: &SkillCatalog,
        max_height: u16,
    ) -> u16 {
        let count = self.matches(input, skills).len();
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
    pub(crate) fn inline_hint(&self, input: &str, skills: &SkillCatalog) -> Option<String> {
        if input.contains('\n') {
            return None;
        }
        let slash = input.strip_prefix('/')?;
        if let Some((cmd, rest)) = slash.split_once(char::is_whitespace) {
            if !rest.is_empty() {
                return None;
            }
            if let Some(spec) = find_command(cmd) {
                return (!spec.args_hint.is_empty()).then(|| spec.args_hint.to_string());
            }
            return skills.get(cmd).map(|_| "[args]".to_string());
        }

        let choice = self.selected_match(input, skills)?;
        let query_lower = slash.to_ascii_lowercase();
        if slash.is_empty() {
            let mut hint = choice.name().to_string();
            let args = choice.args_hint();
            if !args.is_empty() {
                hint.push(' ');
                hint.push_str(args);
            }
            return Some(hint);
        }
        if choice.name().starts_with(&query_lower) {
            let suffix = &choice.name()[slash.len()..];
            let mut hint = suffix.to_string();
            let args = choice.args_hint();
            if !args.is_empty() {
                hint.push(' ');
                hint.push_str(args);
            }
            return (!hint.is_empty()).then_some(hint);
        }
        if let SlashChoice::Builtin(spec) = choice
            && spec.aliases.contains(&query_lower.as_str())
            && !spec.args_hint.is_empty()
        {
            return Some(format!(" {}", spec.args_hint));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_command_uses_name_as_alias() -> anyhow::Result<()> {
        let spec =
            find_command("rename").ok_or_else(|| anyhow::anyhow!("rename command should exist"))?;
        assert_eq!(spec.name, "rename");
        assert_eq!(spec.aliases, &["name"]);
        assert_eq!(command_label(spec), "/rename (/name)");
        assert_eq!(find_command("name").map(|found| found.name), Some("rename"));
        Ok(())
    }

    #[test]
    fn exit_command_uses_quit_as_alias() -> anyhow::Result<()> {
        let spec =
            find_command("exit").ok_or_else(|| anyhow::anyhow!("exit command should exist"))?;
        assert_eq!(spec.name, "exit");
        assert_eq!(spec.aliases, &["quit"]);
        assert_eq!(command_label(spec), "/exit (/quit)");
        assert_eq!(find_command("quit").map(|found| found.name), Some("exit"));

        let suggest = SlashSuggest::default();
        let skills = SkillCatalog::default();
        let alias = suggest.matches("/qui", &skills);
        assert_eq!(alias.first().map(SlashChoice::name), Some("exit"));
        Ok(())
    }

    #[test]
    fn matches_rank_name_prefix_before_alias_and_substring() {
        let suggest = SlashSuggest::default();
        let skills = SkillCatalog::default();
        let all = suggest.matches("/", &skills);
        assert_eq!(all.len(), COMMANDS.len());

        let m = suggest.matches("/mo", &skills);
        assert_eq!(m.first().map(SlashChoice::name), Some("model"));

        let alias = suggest.matches("/exi", &skills);
        assert_eq!(alias.first().map(SlashChoice::name), Some("exit"));

        let desc = suggest.matches("/clipboard", &skills);
        assert_eq!(desc.len(), 0);
        let desc_output = suggest.matches("/output", &skills);
        assert_eq!(desc_output.first().map(SlashChoice::name), Some("copy"));
    }

    #[test]
    fn inline_hint_completes_prefix_and_shows_argument_hint() {
        let suggest = SlashSuggest::default();
        let skills = SkillCatalog::default();
        assert_eq!(
            suggest.inline_hint("/ren", &skills).as_deref(),
            Some("ame <name>")
        );
        assert_eq!(
            suggest.inline_hint("/rename", &skills).as_deref(),
            Some(" <name>")
        );
        assert_eq!(
            suggest.inline_hint("/rename ", &skills).as_deref(),
            Some("<name>")
        );
        assert_eq!(suggest.inline_hint("/rename my chat", &skills), None);
        assert_eq!(suggest.inline_hint("/cop", &skills).as_deref(), Some("y"));
        assert_eq!(suggest.inline_hint("/copy", &skills), None);
    }

    #[test]
    fn dismissed_hides_matches_until_reset() {
        let mut suggest = SlashSuggest::default();
        let skills = SkillCatalog::default();
        assert_ne!(suggest.matches("/m", &skills).len(), 0);
        suggest.dismiss();
        assert_eq!(suggest.matches("/m", &skills).len(), 0);
        assert_eq!(suggest.inline_hint("/m", &skills), None);
        suggest.reset();
        assert_ne!(suggest.matches("/m", &skills).len(), 0);
    }

    #[test]
    fn logs_command_uses_log_as_alias() -> anyhow::Result<()> {
        let spec = find_command("logs").ok_or_else(|| anyhow::anyhow!("missing logs command"))?;
        assert_eq!(spec.name, "logs");
        assert_eq!(find_command("log"), Some(spec));
        assert_eq!(command_label(spec), "/logs (/log)");
        Ok(())
    }
}
