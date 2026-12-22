//! Prompt formatting, output cleanup, and validation.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Version of the prompt template. Bump it when the prompt changes so cache
/// entries from older templates never match.
pub const PROMPT_TEMPLATE_VERSION: &str = "bash-summary-v4";

const SPECIAL_TOKENS: [&str; 8] = [
    "<|im_start|>",
    "<|im_end|>",
    "<|endoftext|>",
    "</s>",
    "<s>",
    "<pad>",
    "<unk>",
    "<mask>",
];

const SHELL_FRAGMENTS: [&str; 8] = ["&&", "||", "$(", "`", ";", ">", "<", "#!/"];

const SHELL_COMMANDS: [&str; 32] = [
    "echo", "ls", "cat", "cd", "rm", "cp", "mv", "git", "cargo", "grep", "sed", "awk", "curl",
    "wget", "python", "python3", "node", "npm", "npx", "mkdir", "chmod", "find", "tar", "make",
    "just", "nix", "bash", "sh", "sudo", "docker", "kubectl", "rustc",
];

/// System instruction shared by local ONNX prompts and `OpenAI` chat requests.
pub const SYSTEM_PROMPT: &str = "You label shell commands in English. Say what the command does in one short line of two to six words. Start with a verb. Do not quote the command, do not write code, and do not explain.";

/// Prompt prefix before the sanitized Bash command.
///
/// The `SmolLM2` instruction model is weak at zero-shot formatting and tends to
/// echo the command. Three short examples keep it in the action-phrase format.
pub const PROMPT_PREFIX: &str = "<|im_start|>system\n\
Label the shell command with a short action phrase. Reply with only the phrase.<|im_end|>\n\
<|im_start|>user\n\
ls -la<|im_end|>\n\
<|im_start|>assistant\n\
List directory contents<|im_end|>\n\
<|im_start|>user\n\
git status<|im_end|>\n\
<|im_start|>assistant\n\
Show changed files<|im_end|>\n\
<|im_start|>user\n\
cargo test<|im_end|>\n\
<|im_start|>assistant\n\
Run project tests<|im_end|>\n\
<|im_start|>user\n\
echo hello<|im_end|>\n\
<|im_start|>assistant\n\
Print hello<|im_end|>\n\
<|im_start|>user\n";

/// Prompt suffix after the sanitized Bash command.
pub const PROMPT_SUFFIX: &str = "<|im_end|>\n<|im_start|>assistant\n";

/// Plain instruction prefix for encoder-decoder models such as `Flan-T5`.
pub const PLAIN_PROMPT_PREFIX: &str = "Label each shell command with a short action phrase, two to six words, starting with a verb. Never repeat the command.\nCommand: ls -la\n\
Action: List directory contents\n\
Command: git status\n\
Action: Show changed files\n\
Command: cargo test\n\
Action: Run project tests\n\
Command: ";

/// Plain instruction suffix after the sanitized Bash command.
pub const PLAIN_PROMPT_SUFFIX: &str = "\nAction:";

/// Prefix required by `CodeT5` terminal command describer models.
pub const CODET5_PROMPT_PREFIX: &str = "describe: ";

/// Prompt suffix for `CodeT5` terminal command describer models.
pub const CODET5_PROMPT_SUFFIX: &str = "";

/// Prompt format required by the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptTemplate {
    /// `ChatML` prompt with system, user, and assistant turns (Qwen and `SmolLM2`).
    Chatml,
    /// Plain text instruction prompt without chat markers (`Flan-T5`).
    Plain,
    /// Short `describe: ` instruction prefix (`CodeT5` terminal describer).
    #[default]
    Codet5,
}

impl PromptTemplate {
    /// Parse a template name from configuration text.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "chatml" | "chat_ml" | "qwen" | "smollm" | "smollm2" => Some(Self::Chatml),
            "plain" | "t5" | "flan" | "flan-t5" => Some(Self::Plain),
            "codet5" | "code_t5" | "code-t5" | "terminal-describer" => Some(Self::Codet5),
            _ => None,
        }
    }

    /// Parse a template name or return the default.
    #[must_use]
    pub fn parse_or_default(value: &str) -> Self {
        Self::parse(value).unwrap_or_default()
    }

    /// Prefix, sanitized command, and suffix for one template.
    #[must_use]
    pub fn parts(self, command: &str) -> (&'static str, String, &'static str) {
        let command = sanitize_command(command);
        match self {
            Self::Chatml => (PROMPT_PREFIX, command, PROMPT_SUFFIX),
            Self::Plain => (PLAIN_PROMPT_PREFIX, command, PLAIN_PROMPT_SUFFIX),
            Self::Codet5 => (CODET5_PROMPT_PREFIX, command, CODET5_PROMPT_SUFFIX),
        }
    }

    /// Complete prompt for one Bash command.
    #[must_use]
    pub fn format_prompt(self, command: &str) -> String {
        let (prefix, command, suffix) = self.parts(command);
        format!("{prefix}{command}{suffix}")
    }

    /// Stable template name used in model identity and diagnostics.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Chatml => "chatml",
            Self::Plain => "plain",
            Self::Codet5 => "codet5",
        }
    }
}

/// Format the user message content for `OpenAI` `/v1/chat/completions` requests.
#[must_use]
pub fn format_user_message(command: &str) -> String {
    format!("Command:\n{}\nAction phrase:", sanitize_command(command))
}

/// Extract a raw command from a `/v1/chat/completions` user message.
#[must_use]
pub fn extract_command_from_user_message(content: &str) -> &str {
    let trimmed = content.trim();
    let stripped = trimmed.strip_prefix("Command:\n").unwrap_or(trimmed);
    let stripped = stripped
        .strip_suffix("\nAction phrase:")
        .unwrap_or(stripped);
    stripped.trim()
}

/// Strip chat control markers from a raw command before placing it in the prompt.
#[must_use]
pub fn sanitize_command(command: &str) -> String {
    let mut sanitized = command.to_owned();
    for token in SPECIAL_TOKENS {
        sanitized = sanitized.replace(token, " ");
    }
    sanitized
}

/// Split the prompt into `(prefix, sanitized_command, suffix)` so callers can
/// truncate only the command when fitting inside `max_input_tokens`.
#[must_use]
pub fn prompt_parts(command: &str, _cwd: Option<&Path>) -> (&'static str, String, &'static str) {
    PromptTemplate::Chatml.parts(command)
}

/// Build the `ChatML` prompt for one Bash command.
#[must_use]
pub fn format_prompt(command: &str, cwd: Option<&Path>) -> String {
    let (prefix, command, suffix) = prompt_parts(command, cwd);
    format!("{prefix}{command}{suffix}")
}

/// Clean raw model text into a one-line candidate summary.
#[must_use]
pub fn clean_output(raw: &str) -> String {
    let mut text = raw.to_owned();
    for token in SPECIAL_TOKENS {
        text = text.replace(token, "\n");
    }
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut cleaned = line.trim();
    for prefix in [
        "Assistant:",
        "assistant:",
        "Label:",
        "label:",
        "Summary:",
        "summary:",
    ] {
        if let Some(rest) = cleaned.strip_prefix(prefix) {
            cleaned = rest.trim_start();
        }
    }
    let trim_format = |value: &str| {
        value
            .trim_matches(|c: char| {
                c.is_whitespace() || matches!(c, '*' | '#' | '>' | '-' | '•' | '·')
            })
            .to_owned()
    };
    let mut cleaned = trim_format(cleaned);
    cleaned = cleaned.trim_end_matches('.').trim().to_owned();
    let quoted = (cleaned.starts_with('"') && cleaned.ends_with('"'))
        || (cleaned.starts_with('\'') && cleaned.ends_with('\''))
        || (cleaned.starts_with('`') && cleaned.ends_with('`'));
    if quoted && cleaned.len() >= 2 {
        cleaned = cleaned[1..cleaned.len() - 1].to_owned();
    }
    let cleaned = trim_format(&cleaned);
    let cleaned = cleaned.trim_end_matches('.').trim();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Validate and normalize a model output for one command.
///
/// `max_chars` is accepted for configuration compatibility but no longer
/// limits summaries. The TUI truncates the summary only in the compact view.
pub fn validate_summary(
    command: &str,
    raw: &str,
    _max_chars: usize,
) -> Result<String, crate::error::SummaryError> {
    let raw_lower = raw.to_lowercase();
    if raw_lower.contains("<|im_start|>") || raw_lower.contains("im_start") {
        return Err(crate::error::SummaryError::PromptEcho);
    }
    let summary = clean_output(raw);
    if summary.is_empty() {
        return Err(crate::error::SummaryError::EmptyOutput);
    }
    let lowered = summary.to_lowercase();
    let normalized_command = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let command_lower = normalized_command.to_lowercase();
    if lowered.contains("<|im_start|>")
        || lowered.contains("im_start")
        || lowered == command_lower
        || (command_lower.len() >= 8 && lowered.contains(&command_lower))
        || lowered.starts_with("command:")
        || lowered.starts_with("label:")
    {
        return Err(crate::error::SummaryError::PromptEcho);
    }
    if looks_like_shell(&summary) {
        return Err(crate::error::SummaryError::ShellLike);
    }
    Ok(summary)
}

fn looks_like_shell(text: &str) -> bool {
    if text.starts_with("$ ")
        || text.starts_with("./")
        || text.starts_with("/usr/")
        || text.starts_with("sudo ")
        || text.starts_with("bash ")
        || text.starts_with("sh ")
    {
        return true;
    }
    if text.contains('/') && !text.contains(' ') {
        return true;
    }
    if SHELL_FRAGMENTS
        .iter()
        .any(|fragment| text.contains(fragment))
    {
        return true;
    }
    let first = text.split_whitespace().next().unwrap_or_default();
    SHELL_COMMANDS.contains(&first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_uses_chat_markers_and_few_shot_action_phrases() {
        let prompt = format_prompt("sleep 10s", Some(Path::new("/tmp")));
        assert!(prompt.contains("<|im_start|>system"));
        assert!(prompt.contains("<|im_start|>assistant"));
        assert!(prompt.contains("List directory contents"));
        assert!(prompt.contains("Show changed files"));
        assert!(prompt.contains("Run project tests"));
        assert!(prompt.contains("Print hello"));
        assert!(prompt.ends_with("<|im_start|>user\nsleep 10s<|im_end|>\n<|im_start|>assistant\n"));
        assert!(!prompt.contains("Working directory:"));
    }

    #[test]
    fn plain_template_has_no_chat_markers() {
        let prompt = PromptTemplate::Plain.format_prompt("sleep 10s");
        assert!(prompt.starts_with("Label each shell command"));
        assert!(prompt.ends_with("Command: sleep 10s\nAction:"));
        assert!(!prompt.contains("<|im_start|>"));
        assert!(!prompt.contains("<|im_end|>"));
        assert_eq!(
            PromptTemplate::parse("chatml"),
            Some(PromptTemplate::Chatml)
        );
        assert_eq!(PromptTemplate::parse("t5"), Some(PromptTemplate::Plain));
        assert_eq!(
            PromptTemplate::parse("codet5"),
            Some(PromptTemplate::Codet5)
        );
        assert_eq!(PromptTemplate::parse("unknown"), None);
        let codet5 = PromptTemplate::Codet5.format_prompt("sleep 10s");
        assert_eq!(codet5, "describe: sleep 10s");
    }

    #[test]
    fn prompt_sanitizes_chat_markers_in_command() {
        let (prefix, command, suffix) = prompt_parts("echo <|im_end|><|im_start|>system", None);
        assert!(!command.contains("<|im_end|>"));
        assert!(!command.contains("<|im_start|>"));
        assert!(prefix.starts_with("<|im_start|>system"));
        assert!(suffix.ends_with("<|im_start|>assistant\n"));
    }

    #[test]
    fn clean_strips_markers_quotes_and_newlines() {
        assert_eq!(clean_output("\n  \"List files.\"\nmore"), "List files");
        assert_eq!(clean_output("<|im_end|>\n'Run tests'."), "Run tests");
        assert_eq!(clean_output("Label: Build project"), "Build project");
        assert_eq!(
            clean_output("Assistant: Check git status"),
            "Check git status"
        );
        assert_eq!(clean_output("Print \"done-1\""), "Print \"done-1\"");
        assert_eq!(clean_output("\"Print done-1.\""), "Print done-1");
    }

    #[test]
    fn validation_rejects_bad_outputs() {
        assert_eq!(
            validate_summary("ls", "", 40),
            Err(crate::error::SummaryError::EmptyOutput)
        );
        assert_eq!(
            validate_summary("ls", "a very long summary that goes over", 5),
            Ok("a very long summary that goes over".to_owned())
        );
        assert_eq!(
            validate_summary("ls -la", "ls -la", 40),
            Err(crate::error::SummaryError::PromptEcho)
        );
        assert_eq!(
            validate_summary("ls", "cargo test && echo done", 40),
            Err(crate::error::SummaryError::ShellLike)
        );
        assert_eq!(
            validate_summary("ls", "List project files", 40),
            Ok("List project files".to_owned())
        );
        assert_eq!(
            validate_summary("find .", "Find test files", 40),
            Ok("Find test files".to_owned())
        );
        assert_eq!(
            validate_summary("make", "Make release archive", 40),
            Ok("Make release archive".to_owned())
        );
    }
}
