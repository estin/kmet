//! Typed errors for command summary requests.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Every failure mode of the command summary service.
///
/// Kmet never shows these errors. It falls back to the raw Bash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum SummaryError {
    /// The feature is disabled in the configuration.
    Disabled,
    /// The model, tokenizer, or native runtime could not be loaded.
    Unavailable(String),
    /// The command is empty.
    EmptyCommand,
    /// The model returned no usable text.
    EmptyOutput,
    /// The summary is longer than `max_chars`.
    TooLong {
        /// Length in characters.
        len: usize,
        /// Configured limit.
        max: usize,
    },
    /// The model repeated the prompt or the command.
    PromptEcho,
    /// The model produced something that looks like a shell command.
    ShellLike,
    /// Inference did not finish before the deadline.
    Timeout,
    /// The daemon queue or active request limit is full.
    Busy,
    /// The request was cancelled because the client went away.
    Cancelled,
    /// The protocol version or daemon identity does not match.
    Handshake(String),
    /// The wire message could not be parsed or was not valid.
    Protocol(String),
    /// A socket or file operation failed.
    Io(String),
    /// The model returned an inference error.
    Inference(String),
}

impl SummaryError {
    /// Short stable code for logs and tests.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Unavailable(_) => "unavailable",
            Self::EmptyCommand => "empty_command",
            Self::EmptyOutput => "empty_output",
            Self::TooLong { .. } => "too_long",
            Self::PromptEcho => "prompt_echo",
            Self::ShellLike => "shell_like",
            Self::Timeout => "timeout",
            Self::Busy => "busy",
            Self::Cancelled => "cancelled",
            Self::Handshake(_) => "handshake",
            Self::Protocol(_) => "protocol",
            Self::Io(_) => "io",
            Self::Inference(_) => "inference",
        }
    }
}

impl fmt::Display for SummaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => f.write_str("command summaries are disabled"),
            Self::Unavailable(reason) => write!(f, "summary service unavailable: {reason}"),
            Self::EmptyCommand => f.write_str("empty command"),
            Self::EmptyOutput => f.write_str("empty summary"),
            Self::TooLong { len, max } => write!(f, "summary too long: {len} > {max}"),
            Self::PromptEcho => f.write_str("summary echoes the prompt"),
            Self::ShellLike => f.write_str("summary looks like a shell command"),
            Self::Timeout => f.write_str("summary timed out"),
            Self::Busy => f.write_str("summary service is busy"),
            Self::Cancelled => f.write_str("summary request cancelled"),
            Self::Handshake(reason) => write!(f, "handshake failed: {reason}"),
            Self::Protocol(reason) => write!(f, "protocol error: {reason}"),
            Self::Io(reason) => write!(f, "summary io error: {reason}"),
            Self::Inference(reason) => write!(f, "inference error: {reason}"),
        }
    }
}

impl std::error::Error for SummaryError {}

impl From<std::io::Error> for SummaryError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}
