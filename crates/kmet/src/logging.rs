//! Session-scoped file logging for inspecting runtime events and errors.

use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::Result;
use chrono::{SecondsFormat, Utc};

use crate::session_store::create_dir_private;

/// Severity level for session log entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    #[must_use]
    const fn label(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Default)]
struct LoggerState {
    path: Option<PathBuf>,
    file: Option<File>,
}

/// Shared append-only logger bound to the active session directory.
#[derive(Clone, Default)]
pub(crate) struct SessionLogger {
    state: Arc<Mutex<LoggerState>>,
}

impl SessionLogger {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Bind the logger to a log file path, creating parent directories and the file if needed.
    pub(crate) fn bind_path(&self, path: &Path) -> Result<PathBuf> {
        let absolute = absolute_path(path);
        if let Some(parent) = absolute.parent() {
            create_dir_private(parent)?;
        }
        let file = open_log_file(&absolute)?;
        if let Ok(mut guard) = self.state.lock() {
            guard.path = Some(absolute.clone());
            guard.file = Some(file);
        }
        Ok(absolute)
    }

    /// Current absolute log file path, if bound.
    #[must_use]
    pub(crate) fn path(&self) -> Option<PathBuf> {
        self.state.lock().ok().and_then(|guard| guard.path.clone())
    }

    /// Write a single formatted log line to the bound file.
    pub(crate) fn log(&self, level: LogLevel, target: &str, message: &str) {
        let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let sanitized = sanitize_message(message);
        let line = format!("{timestamp} {} [{target}] {sanitized}\n", level.label());
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        if guard.file.is_none()
            && let Some(path) = guard.path.clone()
        {
            guard.file = open_log_file(&path).ok();
        }
        if let Some(file) = guard.file.as_mut() {
            let _ = file.write_all(line.as_bytes());
            let _ = file.flush();
        }
    }

    pub(crate) fn info(&self, target: &str, message: impl AsRef<str>) {
        self.log(LogLevel::Info, target, message.as_ref());
    }

    pub(crate) fn warn(&self, target: &str, message: impl AsRef<str>) {
        self.log(LogLevel::Warn, target, message.as_ref());
    }

    pub(crate) fn error(&self, target: &str, message: impl AsRef<str>) {
        self.log(LogLevel::Error, target, message.as_ref());
    }

    #[allow(dead_code)]
    pub(crate) fn debug(&self, target: &str, message: impl AsRef<str>) {
        self.log(LogLevel::Debug, target, message.as_ref());
    }
}

/// Resolve a path to an absolute path without requiring the file itself to exist yet.
#[must_use]
pub(crate) fn absolute_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    if let Some(parent) = joined.parent()
        && let Ok(canonical_parent) = fs::canonicalize(parent)
        && let Some(name) = joined.file_name()
    {
        return canonical_parent.join(name);
    }
    joined
}

/// Read up to the last `limit` lines from a log file.
pub(crate) fn read_tail_lines(path: &Path, limit: usize) -> Result<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| !line.is_empty())
        .map(ToString::to_string)
        .collect();
    if lines.len() > limit {
        lines.drain(..lines.len() - limit);
    }
    Ok(lines)
}

fn open_log_file(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

fn sanitize_message(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    for ch in message.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn binds_absolute_path_and_writes_sanitized_lines() -> Result<()> {
        let temp = TempDir::new()?;
        let logger = SessionLogger::new();
        let target_path = temp.path().join("nested").join("session.log");
        let bound = logger.bind_path(&target_path)?;
        assert!(bound.is_absolute());
        assert_eq!(logger.path().as_deref(), Some(bound.as_path()));

        logger.info("session", "started");
        logger.warn("retry", "first line\nsecond line\r\ttrimmed");
        logger.error("llm", "request failed");

        let lines = read_tail_lines(&bound, 10)?;
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("INFO [session] started"));
        assert!(lines[1].contains("WARN [retry] first line\\nsecond line\\r trimmed"));
        assert!(lines[2].contains("ERROR [llm] request failed"));
        Ok(())
    }

    #[test]
    fn read_tail_lines_returns_latest_entries_and_handles_missing_file() -> Result<()> {
        let temp = TempDir::new()?;
        let missing = temp.path().join("missing.log");
        assert_eq!(read_tail_lines(&missing, 5)?, Vec::<String>::new());

        let logger = SessionLogger::new();
        let path = logger.bind_path(&temp.path().join("session.log"))?;
        for idx in 1..=7 {
            logger.info("test", format!("entry {idx}"));
        }

        let tail = read_tail_lines(&path, 3)?;
        assert_eq!(tail.len(), 3);
        assert!(tail[0].contains("entry 5"));
        assert!(tail[1].contains("entry 6"));
        assert!(tail[2].contains("entry 7"));
        Ok(())
    }

    #[test]
    fn rebind_switches_output_to_new_session_log_file() -> Result<()> {
        let temp = TempDir::new()?;
        let logger = SessionLogger::new();
        let first = logger.bind_path(&temp.path().join("ses_1").join("session.log"))?;
        logger.info("session", "first session");

        let second = logger.bind_path(&temp.path().join("ses_2").join("session.log"))?;
        logger.info("session", "second session");

        assert_ne!(first, second);
        let first_lines = read_tail_lines(&first, 10)?;
        let second_lines = read_tail_lines(&second, 10)?;
        assert_eq!(first_lines.len(), 1);
        assert!(first_lines[0].contains("first session"));
        assert_eq!(second_lines.len(), 1);
        assert!(second_lines[0].contains("second session"));
        Ok(())
    }
}
