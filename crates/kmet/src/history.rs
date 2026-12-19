//! User prompt history with draft preservation and optional JSONL persistence.

use std::{
    env,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
};

const DEFAULT_MAX_ENTRIES: usize = 500;

/// In-memory prompt history with optional append-only JSONL persistence.
#[derive(Clone, Debug)]
pub(crate) struct PromptHistory {
    entries: Vec<String>,
    cursor: Option<usize>,
    scratch: String,
    max_entries: usize,
    path: Option<PathBuf>,
}

impl Default for PromptHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl PromptHistory {
    /// Create an empty in-memory prompt history.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            entries: Vec::new(),
            cursor: None,
            scratch: String::new(),
            max_entries: DEFAULT_MAX_ENTRIES,
            path: None,
        }
    }

    /// Resolve the default persistent history file (`$XDG_DATA_HOME/kmet/history.jsonl`).
    #[must_use]
    pub(crate) fn default_path() -> Option<PathBuf> {
        if let Some(data) = env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
            return Some(PathBuf::from(data).join("kmet").join("history.jsonl"));
        }
        env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(|home| {
                PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("kmet")
                    .join("history.jsonl")
            })
    }

    /// Load prompt history from a JSONL file, keeping up to `DEFAULT_MAX_ENTRIES` entries.
    #[must_use]
    pub(crate) fn load(path: PathBuf) -> Self {
        let mut history = Self::new();
        if let Ok(file) = fs::File::open(&path) {
            let reader = BufReader::new(file);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(entry) = serde_json::from_str::<String>(&line) {
                    history.push_in_memory(&entry);
                }
            }
        }
        history.path = Some(path);
        history
    }

    /// Record a submitted or reset prompt in history (skipping blank or consecutive duplicate entries).
    pub(crate) fn push(&mut self, text: &str) {
        if !self.push_in_memory(text) {
            self.stop_browsing();
            return;
        }
        self.stop_browsing();
        if let Some(path) = self.path.as_deref() {
            append_line(path, text);
        }
    }

    /// Seed history in memory from restored session prompts without writing to disk.
    pub(crate) fn seed(&mut self, prompts: impl IntoIterator<Item = String>) {
        for prompt in prompts {
            self.push_in_memory(&prompt);
        }
        self.stop_browsing();
    }

    /// Whether the composer is currently viewing a recalled history entry.
    #[must_use]
    pub(crate) const fn is_browsing(&self) -> bool {
        self.cursor.is_some()
    }

    /// Exit history browsing mode and discard the temporary scratch buffer.
    pub(crate) fn stop_browsing(&mut self) {
        self.cursor = None;
        self.scratch.clear();
    }

    /// Move to an older prompt in history, saving `current_input` on first step.
    ///
    /// Returns `Some(text)` when the composer text should be replaced, or `None` if history is empty.
    pub(crate) fn prev(&mut self, current_input: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let next_index = match self.cursor {
            None => {
                self.scratch = current_input.to_string();
                self.entries.len() - 1
            }
            Some(0) => 0,
            Some(index) => index - 1,
        };
        self.cursor = Some(next_index);
        self.entries.get(next_index).cloned()
    }

    /// Move to a newer prompt in history, restoring the saved draft past the newest entry.
    pub(crate) fn next(&mut self) -> Option<String> {
        let index = self.cursor?;
        if index + 1 < self.entries.len() {
            let next_index = index + 1;
            self.cursor = Some(next_index);
            self.entries.get(next_index).cloned()
        } else {
            self.cursor = None;
            Some(std::mem::take(&mut self.scratch))
        }
    }

    fn push_in_memory(&mut self, text: &str) -> bool {
        if text.trim().is_empty() {
            return false;
        }
        if self.entries.last().is_some_and(|last| last == text) {
            return false;
        }
        self.entries.push(text.to_string());
        if self.entries.len() > self.max_entries {
            let excess = self.entries.len() - self.max_entries;
            self.entries.drain(..excess);
        }
        true
    }
}

fn append_line(path: &Path, text: &str) {
    if let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_err()
    {
        return;
    }
    let Ok(encoded) = serde_json::to_string(text) else {
        return;
    };
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if let Ok(mut file) = options.open(path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        let _ = writeln!(file, "{encoded}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prev_and_next_navigate_entries_and_restore_draft() {
        let mut history = PromptHistory::new();
        assert_eq!(history.prev("draft"), None);

        history.push("first prompt");
        history.push("first prompt"); // consecutive duplicate ignored
        history.push("   "); // whitespace ignored
        history.push("second prompt");

        assert_eq!(
            history.prev("draft in progress").as_deref(),
            Some("second prompt")
        );
        assert!(history.is_browsing());
        assert_eq!(
            history.prev("second prompt").as_deref(),
            Some("first prompt")
        );
        // Clamps at oldest entry.
        assert_eq!(
            history.prev("first prompt").as_deref(),
            Some("first prompt")
        );

        assert_eq!(history.next().as_deref(), Some("second prompt"));
        assert_eq!(history.next().as_deref(), Some("draft in progress"));
        assert!(!history.is_browsing());
        assert_eq!(history.next(), None);
    }

    #[test]
    fn persists_and_reloads_multiline_prompts() -> anyhow::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let path = dir.path().join("history.jsonl");

        let mut writer = PromptHistory::load(path.clone());
        writer.push("line one\nline two");
        writer.push("second");

        let mut reader = PromptHistory::load(path);
        assert_eq!(reader.prev("").as_deref(), Some("second"));
        assert_eq!(reader.prev("").as_deref(), Some("line one\nline two"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn history_file_is_private() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new()?;
        let path = dir.path().join("history.jsonl");
        let mut history = PromptHistory::load(path.clone());
        history.push("secret prompt");
        let mode = fs::metadata(&path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        Ok(())
    }
}
