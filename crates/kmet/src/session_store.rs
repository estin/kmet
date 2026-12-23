//! Persistent JSONL session store with search, export, and transcript replay.

use std::{
    collections::HashSet,
    env,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

use aho_corasick::{AhoCorasick, AhoCorasickBuilder};
use ante_llm::types::{Content, ContentPart, Message, Role};
use ante_protocol_shape::{Effort, Id};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::settings::Settings;

const MAX_SESSION_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Configuration for opening a session store.
#[derive(Debug, Clone)]
pub struct SessionStoreConfig {
    pub dir: Option<PathBuf>,
    pub max_sessions: Option<usize>,
    pub transcript_limit_bytes: u64,
}

impl Default for SessionStoreConfig {
    fn default() -> Self {
        Self {
            dir: None,
            max_sessions: None,
            transcript_limit_bytes: 16 * 1024 * 1024,
        }
    }
}

impl SessionStoreConfig {
    #[must_use]
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            dir: settings.sessions.dir.clone(),
            max_sessions: settings.sessions.max_sessions,
            transcript_limit_bytes: settings.transcript_limit_bytes,
        }
    }
}

/// Metadata on line 1 of every session file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionMeta {
    pub id: Id,
    pub created_at: DateTime<Utc>,
    pub cwd: PathBuf,
    pub git_branch: Option<String>,
    pub provider: String,
    pub model: String,
    pub effort: Option<Effort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Why a full transcript replacement was recorded.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReplaceReason {
    ModelEdit,
    UserEdit,
    Resume,
}

/// One line in a JSONL session file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionRecord {
    Meta(SessionMeta),
    Title {
        timestamp: DateTime<Utc>,
        title: String,
    },
    Append {
        timestamp: DateTime<Utc>,
        messages: Vec<Message>,
    },
    Replace {
        timestamp: DateTime<Utc>,
        reason: ReplaceReason,
        messages: Vec<Message>,
    },
    Error {
        timestamp: DateTime<Utc>,
        message: String,
    },
}

/// Session summary returned by listing and search.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: Id,
    pub created_at: DateTime<Utc>,
    pub last_turn_at: DateTime<Utc>,
    pub title: Option<String>,
    pub cwd: PathBuf,
    pub git_branch: Option<String>,
    pub provider: String,
    pub model: String,
    pub path: PathBuf,
}

/// Filter for listing sessions.
#[derive(Debug, Clone, Default)]
pub struct ListFilter {
    pub cwd: Option<PathBuf>,
}

/// Search mode for content search.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchMode {
    #[default]
    Literal,
    Regex,
}

/// Search request.
#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub pattern: String,
    pub mode: SearchMode,
    pub case_sensitive: bool,
    pub cwd: Option<PathBuf>,
    pub limit: usize,
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self {
            pattern: String::new(),
            mode: SearchMode::Literal,
            case_sensitive: false,
            cwd: None,
            limit: 20,
        }
    }
}

/// One matching message from a session.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub summary: SessionSummary,
    pub message_index: usize,
    pub role: Role,
    pub snippet: String,
}

/// Export formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Json,
    Jsonl,
    Markdown,
}

/// Reconstructed session transcript.
#[derive(Debug, Clone)]
pub struct LoadedSession {
    pub meta: SessionMeta,
    pub last_turn_at: DateTime<Utc>,
    pub title: Option<String>,
    pub messages: Vec<Message>,
    pub last_error: Option<String>,
    pub path: PathBuf,
}

/// Exclusive lock for the session currently active in one Kmet process.
#[derive(Debug)]
pub(crate) struct SessionLock {
    file: File,
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Disk-backed session store.
pub struct SessionStore {
    root: PathBuf,
    archive_dir: PathBuf,
    max_sessions: Option<usize>,
    transcript_limit_bytes: u64,
}

impl SessionStore {
    /// Open the store and create its root directory when needed.
    pub fn open(config: SessionStoreConfig) -> Result<Self> {
        let SessionStoreConfig {
            dir,
            max_sessions,
            transcript_limit_bytes,
        } = config;
        ensure!(
            max_sessions != Some(0),
            "sessions.max_sessions must be at least 1"
        );
        let root = resolve_root(dir.as_deref())?;
        create_dir_private(&root)?;
        let archive_dir = root.join("archive");
        Ok(Self {
            root,
            archive_dir,
            max_sessions,
            transcript_limit_bytes,
        })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn archive_dir(&self) -> &Path {
        &self.archive_dir
    }

    /// Persistent directory for the live editable transcript of a session.
    pub fn transcript_dir(&self, id: &Id) -> Result<PathBuf> {
        let id_text = validate_session_id(id)?;
        Ok(self.root.join("transcripts").join(id_text))
    }

    /// Persistent log file path inside the session directory.
    pub fn log_path(&self, id: &Id) -> Result<PathBuf> {
        Ok(self.transcript_dir(id)?.join("session.log"))
    }

    /// Try to acquire the active-session lock. Returns `None` when another process holds it.
    pub(crate) fn try_lock_session(&self, id: &Id) -> Result<Option<SessionLock>> {
        let dir = self.transcript_dir(id)?;
        create_dir_private(&dir)?;
        let path = dir.join("active.lock");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options.open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(SessionLock { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    /// Create a new session file and return its path.
    pub fn create_session(&self, meta: SessionMeta) -> Result<PathBuf> {
        let id = validate_session_id(&meta.id)?;
        let created = meta.created_at.with_timezone(&Utc);
        let dir = self
            .root
            .join(created.format("%Y").to_string())
            .join(created.format("%m").to_string())
            .join(created.format("%d").to_string());
        create_dir_private(&dir)?;
        let stamp = created.format("%Y-%m-%dT%H-%M-%SZ");
        let path = dir.join(format!("session-{stamp}-{id}.jsonl"));
        let mut file = open_create_new(&path)?;
        serde_json::to_writer(&mut file, &SessionRecord::Meta(meta))?;
        file.write_all(b"\n")?;
        file.flush()?;
        self.prune_sessions()?;
        Ok(path)
    }

    /// Append newly produced transcript messages.
    pub fn append_messages(&self, id: &Id, messages: &[Message]) -> Result<()> {
        let path = self.find_session_path(id)?;
        append_record(
            &path,
            &SessionRecord::Append {
                timestamp: Utc::now(),
                messages: messages.to_vec(),
            },
        )
    }

    /// Append a full replacement snapshot after a valid `FreeHand` edit.
    pub fn record_replace(
        &self,
        id: &Id,
        messages: &[Message],
        reason: ReplaceReason,
    ) -> Result<()> {
        let path = self.find_session_path(id)?;
        let records = read_records(&path)?;
        let Some((meta, title)) = summarize_records(&records) else {
            bail!("Session file has no metadata: {}", path.display());
        };
        let last_error = records.iter().rev().find_map(|record| {
            matches!(record, SessionRecord::Error { .. }).then(|| record.clone())
        });
        let now = Utc::now();
        let mut rewritten = vec![SessionRecord::Meta(meta)];
        if let Some(title) = title {
            rewritten.push(SessionRecord::Title {
                timestamp: now,
                title,
            });
        }
        rewritten.push(SessionRecord::Replace {
            timestamp: now,
            reason,
            messages: messages.to_vec(),
        });
        if let Some(error) = last_error {
            rewritten.push(error);
        }
        write_records_atomic(&path, &rewritten)
    }

    /// Persist the active model and effort in the session metadata header.
    pub fn set_model(&self, id: &Id, model: &str, effort: Option<Effort>) -> Result<()> {
        let path = self.find_session_path(id)?;
        let mut records = read_records(&path)?;
        let Some((mut meta, _)) = summarize_records(&records) else {
            bail!("Session file has no metadata: {}", path.display());
        };
        if meta.model == model && meta.effort == effort {
            return Ok(());
        }
        meta.model = model.to_string();
        meta.effort = effort;
        let Some(SessionRecord::Meta(first)) = records.first_mut() else {
            bail!("Session file has no metadata: {}", path.display());
        };
        *first = meta;
        write_records_atomic(&path, &records)
    }

    /// Append a title update record.
    pub fn set_title(&self, id: &Id, title: &str) -> Result<()> {
        let path = self.find_session_path(id)?;
        append_record(
            &path,
            &SessionRecord::Title {
                timestamp: Utc::now(),
                title: title.to_string(),
            },
        )
    }

    /// Append a session error record.
    pub fn record_error(&self, id: &Id, message: &str) -> Result<()> {
        let path = self.find_session_path(id)?;
        append_record(
            &path,
            &SessionRecord::Error {
                timestamp: Utc::now(),
                message: message.to_string(),
            },
        )
    }

    /// List session summaries newest-first.
    pub fn list_sessions(&self, filter: &ListFilter) -> Result<Vec<SessionSummary>> {
        let mut sessions = Vec::new();
        for path in self.session_files()? {
            let Some(index) = read_index(&path)
                .with_context(|| format!("Read session metadata from {}", path.display()))?
            else {
                continue;
            };
            if !index.has_messages {
                continue;
            }
            if let Some(cwd) = &filter.cwd
                && &index.meta.cwd != cwd
            {
                continue;
            }
            let last_turn_at = index.last_turn_at.unwrap_or(index.meta.created_at);
            sessions.push(summary_from_parts(
                &index.meta,
                index.title,
                last_turn_at,
                path,
            ));
        }
        sessions.sort_by(|left, right| {
            right
                .last_turn_at
                .cmp(&left.last_turn_at)
                .then_with(|| right.created_at.cmp(&left.created_at))
                .then_with(|| right.path.cmp(&left.path))
        });
        Ok(sessions)
    }

    /// Load and reconstruct the active transcript for a session.
    pub fn load_transcript(&self, id: &Id) -> Result<LoadedSession> {
        let path = self.find_session_path(id)?;
        self.load_path(&path)
    }

    /// Move an active session file into the archive directory.
    pub fn archive(&self, id: &Id) -> Result<()> {
        let path = self.find_session_path(id)?;
        create_dir_private(&self.archive_dir)?;
        let file_name = path.file_name().context("Session path has no file name")?;
        let destination = self.archive_dir.join(file_name);
        ensure!(
            !destination.exists(),
            "Archived session already exists: {}",
            destination.display()
        );
        fs::rename(&path, &destination)?;
        remove_empty_parents(&path, &self.root);
        Ok(())
    }

    /// Delete a session file and its persistent transcript directory.
    pub fn delete(&self, id: &Id) -> Result<()> {
        let path = self.find_session_path(id)?;
        fs::remove_file(&path)?;
        remove_empty_parents(&path, &self.root);
        if let Ok(dir) = self.transcript_dir(id) {
            let _ = fs::remove_dir_all(dir);
        }
        Ok(())
    }

    /// Search conversation content from newest to oldest sessions.
    pub fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>> {
        ensure!(
            !query.pattern.trim().is_empty(),
            "Search pattern must not be empty"
        );
        if query.limit == 0 {
            return Ok(Vec::new());
        }
        let matcher = build_matcher(query)?;
        let mut hits = Vec::new();
        for path in self.session_files()? {
            let Ok(meta) = read_meta(&path) else {
                continue;
            };
            if let Some(cwd) = &query.cwd
                && &meta.cwd != cwd
            {
                continue;
            }
            let Ok(loaded) = self.load_path(&path) else {
                continue;
            };
            let summary = summary_from_parts(
                &loaded.meta,
                loaded.title.clone(),
                loaded.last_turn_at,
                path,
            );
            for (index, message) in loaded.messages.iter().enumerate() {
                let text = extract_conversation_text(message);
                if text.is_empty() {
                    continue;
                }
                if let Some((start, end)) = find_match(&matcher, &text) {
                    hits.push(SearchHit {
                        summary: summary.clone(),
                        message_index: index,
                        role: message.role.clone(),
                        snippet: make_snippet(&text, start, end),
                    });
                    if hits.len() >= query.limit {
                        return Ok(hits);
                    }
                }
            }
        }
        Ok(hits)
    }

    /// Export a session as JSON, raw JSONL, or Markdown.
    pub fn export(&self, id: &Id, format: ExportFormat, writer: &mut impl Write) -> Result<()> {
        let path = self.find_session_path(id)?;
        match format {
            ExportFormat::Json => {
                let loaded = self.load_path(&path)?;
                serde_json::to_writer_pretty(&mut *writer, &loaded.messages)?;
                writer.write_all(b"\n")?;
            }
            ExportFormat::Jsonl => {
                let bytes = fs::read(&path)?;
                writer.write_all(&bytes)?;
            }
            ExportFormat::Markdown => {
                let loaded = self.load_path(&path)?;
                write_markdown(&loaded, writer)?;
            }
        }
        writer.flush()?;
        Ok(())
    }

    fn load_path(&self, path: &Path) -> Result<LoadedSession> {
        let records = read_records(path)?;
        let Some((meta, title)) = summarize_records(&records) else {
            bail!("Session file has no metadata: {}", path.display());
        };
        let mut start = None;
        for (index, record) in records.iter().enumerate() {
            if matches!(record, SessionRecord::Replace { .. }) {
                start = Some(index);
            }
        }
        let mut messages = Vec::new();
        if let Some(index) = start
            && let Some(SessionRecord::Replace {
                messages: replaced, ..
            }) = records.get(index)
        {
            messages.clone_from(replaced);
        }
        let begin = start.map_or(0, |index| index + 1);
        for record in &records[begin..] {
            if let SessionRecord::Append {
                messages: added, ..
            } = record
            {
                messages.extend(added.iter().cloned());
            }
        }
        validate_messages(&messages)?;
        let serialized = serde_json::to_vec(&messages)?;
        ensure!(
            u64::try_from(serialized.len()).unwrap_or(u64::MAX) <= self.transcript_limit_bytes,
            "Transcript size limit reached"
        );
        let last_turn_at = last_turn_timestamp(&records, meta.created_at);
        let error_begin = records
            .iter()
            .rposition(|record| {
                matches!(
                    record,
                    SessionRecord::Append { .. } | SessionRecord::Replace { .. }
                )
            })
            .map_or(0, |index| index + 1);
        let last_error = records[error_begin..]
            .iter()
            .rev()
            .find_map(|record| match record {
                SessionRecord::Error { message, .. } => Some(message.clone()),
                _ => None,
            });
        Ok(LoadedSession {
            meta,
            last_turn_at,
            title,
            messages,
            last_error,
            path: path.to_path_buf(),
        })
    }

    fn find_session_path(&self, id: &Id) -> Result<PathBuf> {
        let id_text = validate_session_id(id)?;
        let suffix = format!("-{id_text}.jsonl");
        for path in self.session_files()? {
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(&suffix))
            {
                return Ok(path);
            }
        }
        bail!("Session {id_text} not found")
    }

    fn session_files(&self) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        collect_jsonl_files(&self.root, &self.archive_dir, &mut files)?;
        files.sort_by(|left, right| right.cmp(left));
        Ok(files)
    }

    fn prune_sessions(&self) -> Result<()> {
        let Some(max) = self.max_sessions else {
            return Ok(());
        };
        for path in self.session_files()?.into_iter().skip(max) {
            if fs::remove_file(&path).is_ok() {
                remove_empty_parents(&path, &self.root);
            }
        }
        Ok(())
    }
}

/// Validate a session id before using it in a file name or path match.
pub(crate) fn validate_session_id(id: &Id) -> Result<String> {
    let text = id.to_string();
    ensure!(
        !text.is_empty()
            && text.len() <= 128
            && text
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'),
        "Invalid session id: {text}"
    );
    Ok(text)
}

// Editable transcripts must not introduce arbitrary provider instructions.
fn is_meter_note(text: &str) -> bool {
    fn number(value: &str) -> bool {
        !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
    }

    let Some(rest) = text.strip_prefix("[harness] turn ") else {
        return false;
    };
    let Some((turn, rest)) = rest.split_once(" | context ") else {
        return false;
    };
    let Some((context, rest)) = rest.split_once(" tokens | total in ") else {
        return false;
    };
    let valid_context = if let Some((used, limit)) = context.split_once(" / ") {
        (used == "unknown" || number(used)) && number(limit)
    } else {
        context == "unknown" || number(context)
    };
    let Some((input, rest)) = rest.split_once(" (cached ") else {
        return false;
    };
    let Some((cached, rest)) = rest.split_once(") out ") else {
        return false;
    };
    let Some((output, rest)) = rest.split_once(" | cost ") else {
        return false;
    };
    let Some((cost, rest)) = rest.split_once(" | ") else {
        return false;
    };
    let valid_cost = cost == "unknown"
        || cost
            .strip_prefix('$')
            .and_then(|value| value.strip_suffix(" estimated"))
            .and_then(|value| value.split_once('.'))
            .is_some_and(|(whole, fraction)| {
                number(whole) && fraction.len() == 4 && number(fraction)
            });
    let (minutes, valid_forecast) =
        if let Some((minutes, forecast)) = rest.split_once(" min elapsed | ") {
            let warning = " | Context near limit: decide whether to shorten $FREEHAND_TRANSCRIPT";
            let forecast = forecast.strip_suffix(warning).unwrap_or(forecast);
            let valid_forecast = forecast == "next ~unknown tokens estimated for next request"
                || forecast
                    .strip_prefix("next ~")
                    .and_then(|value| value.strip_suffix(" tokens estimated for next request"))
                    .is_some_and(number);
            (minutes, valid_forecast)
        } else if let Some(minutes) = rest.strip_suffix(" min elapsed") {
            // Notes written before the next-request estimate still load.
            (minutes, true)
        } else {
            return false;
        };
    let Some((whole_minutes, fraction)) = minutes.split_once('.') else {
        return false;
    };

    number(turn)
        && valid_context
        && valid_cost
        && number(input)
        && number(cached)
        && number(output)
        && number(whole_minutes)
        && fraction.len() == 1
        && fraction.bytes().all(|byte| byte.is_ascii_digit())
        && valid_forecast
}

/// Apply the shared transcript role and tool-call pairing rules.
pub(crate) fn validate_messages(messages: &[Message]) -> Result<()> {
    let mut pending = HashSet::new();
    for message in messages {
        ensure!(
            matches!(message.role, Role::User | Role::Model | Role::System),
            "Invalid transcript role"
        );
        ensure!(
            pending.is_empty() || message.role == Role::User,
            "Missing tool results"
        );
        if message.role == Role::System {
            ensure!(
                matches!(&message.content, Content::Text(text) if is_meter_note(text)),
                "System message is not a meter note"
            );
        }
        for part in message.content.parts() {
            match part {
                ContentPart::ToolUse(call) => ensure!(
                    message.role == Role::Model && pending.insert(&call.id),
                    "Invalid tool call"
                ),
                ContentPart::ToolResult(result) => ensure!(
                    message.role == Role::User && pending.remove(&result.tool_use_id),
                    "Unmatched tool result"
                ),
                _ => (),
            }
        }
        if message.role == Role::User {
            ensure!(pending.is_empty(), "Missing tool results");
        }
    }
    ensure!(pending.is_empty(), "Missing tool results");
    Ok(())
}

fn resolve_root(configured: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = configured {
        return Ok(path.to_path_buf());
    }
    if let Some(data) = env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(data).join("kmet").join("sessions"));
    }
    let home = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .context("Set HOME or XDG_DATA_HOME, or set sessions.dir")?;
    Ok(PathBuf::from(home).join(".local/share/kmet/sessions"))
}

pub(crate) fn create_dir_private(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path)?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)?;
    }
    Ok(())
}

fn open_create_new(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

fn open_append(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

fn encode_records(records: &[SessionRecord]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for record in records {
        serde_json::to_writer(&mut bytes, record)?;
        bytes.push(b'\n');
    }
    ensure!(
        u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= MAX_SESSION_FILE_BYTES,
        "Session file size limit reached"
    );
    Ok(bytes)
}

fn write_records_atomic(path: &Path, records: &[SessionRecord]) -> Result<()> {
    let bytes = encode_records(records)?;
    let parent = path.parent().context("Session path has no parent")?;
    let mut file = NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(&bytes)?;
    file.flush()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn append_record(path: &Path, record: &SessionRecord) -> Result<()> {
    let line = encode_records(std::slice::from_ref(record))?;
    let current = fs::metadata(path).map_or(0, |metadata| metadata.len());
    let next = current.saturating_add(u64::try_from(line.len()).unwrap_or(u64::MAX));
    ensure!(
        next <= MAX_SESSION_FILE_BYTES,
        "Session file size limit reached: {next} bytes"
    );
    let mut file = open_append(path)?;
    file.write_all(&line)?;
    file.flush()?;
    Ok(())
}

fn collect_jsonl_files(dir: &Path, excluded: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if path != excluded {
                collect_jsonl_files(&path, excluded, files)?;
            }
        } else if file_type.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext == "jsonl")
        {
            files.push(path);
        }
    }
    Ok(())
}

fn remove_empty_parents(path: &Path, root: &Path) {
    let mut current = path.parent();
    while let Some(dir) = current {
        if dir == root || !dir.starts_with(root) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

fn bounded_reader(path: &Path) -> Result<impl BufRead> {
    let file = File::open(path)?;
    Ok(BufReader::new(
        file.take(MAX_SESSION_FILE_BYTES.saturating_add(1)),
    ))
}

fn read_records(path: &Path) -> Result<Vec<SessionRecord>> {
    let mut reader = bounded_reader(path)?;
    let mut line = Vec::new();
    let mut total = 0u64;
    let mut records = Vec::new();
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        ensure!(
            total <= MAX_SESSION_FILE_BYTES,
            "Session file is too large: {}",
            path.display()
        );
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<SessionRecord>(&line) {
            Ok(record) => records.push(record),
            Err(_) if !line.ends_with(b"\n") => {
                // A missing trailing newline identifies a truncated final write.
            }
            Err(error) => {
                return Err(anyhow::Error::new(error))
                    .with_context(|| format!("Invalid session record in {}", path.display()));
            }
        }
    }
    Ok(records)
}

#[derive(Deserialize)]
struct RecordHeader {
    #[serde(rename = "type")]
    kind: String,
    id: Option<Id>,
    created_at: Option<DateTime<Utc>>,
    timestamp: Option<DateTime<Utc>>,
    cwd: Option<PathBuf>,
    git_branch: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    effort: Option<Effort>,
    title: Option<String>,
}

struct SessionIndex {
    meta: SessionMeta,
    title: Option<String>,
    has_messages: bool,
    last_turn_at: Option<DateTime<Utc>>,
}

fn read_meta(path: &Path) -> Result<SessionMeta> {
    let mut reader = bounded_reader(path)?;
    let mut line = Vec::new();
    let read = reader.read_until(b'\n', &mut line)?;
    ensure!(read > 0, "Session file is empty: {}", path.display());
    ensure!(
        read <= usize::try_from(MAX_SESSION_FILE_BYTES).unwrap_or(usize::MAX),
        "Session file is too large: {}",
        path.display()
    );
    let header: RecordHeader = serde_json::from_slice(&line)?;
    ensure!(
        header.kind == "meta",
        "Session file has no metadata: {}",
        path.display()
    );
    header_to_meta(header, path)
}

fn read_index(path: &Path) -> Result<Option<SessionIndex>> {
    let mut reader = bounded_reader(path)?;
    let mut line = Vec::new();
    let mut total = 0u64;
    let mut meta = None;
    let mut title = None;
    let mut has_messages = false;
    let mut last_turn_at: Option<DateTime<Utc>> = None;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        ensure!(
            total <= MAX_SESSION_FILE_BYTES,
            "Session file is too large: {}",
            path.display()
        );
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<RecordHeader>(&line) {
            Ok(header) if header.kind == "meta" => {
                let parsed = header_to_meta(header, path)?;
                if title.is_none() {
                    title.clone_from(&parsed.title);
                }
                meta = Some(parsed);
            }
            Ok(header) if header.kind == "title" => {
                if let Some(new_title) = header.title {
                    title = Some(new_title);
                }
            }
            Ok(header) => {
                if header.kind == "append" || header.kind == "replace" {
                    has_messages = true;
                    if let Some(timestamp) = header.timestamp {
                        last_turn_at =
                            Some(last_turn_at.map_or(timestamp, |prev| prev.max(timestamp)));
                    }
                }
            }
            Err(_) if !line.ends_with(b"\n") => {}
            Err(error) => {
                return Err(anyhow::Error::new(error))
                    .with_context(|| format!("Invalid session record in {}", path.display()));
            }
        }
    }
    Ok(meta.map(|meta| SessionIndex {
        meta,
        title,
        has_messages,
        last_turn_at,
    }))
}

fn header_to_meta(header: RecordHeader, path: &Path) -> Result<SessionMeta> {
    let Some(id) = header.id else {
        bail!("Session metadata is missing id: {}", path.display());
    };
    let Some(created_at) = header.created_at else {
        bail!("Session metadata is missing created_at: {}", path.display());
    };
    let Some(cwd) = header.cwd else {
        bail!("Session metadata is missing cwd: {}", path.display());
    };
    let Some(provider) = header.provider else {
        bail!("Session metadata is missing provider: {}", path.display());
    };
    let Some(model) = header.model else {
        bail!("Session metadata is missing model: {}", path.display());
    };
    Ok(SessionMeta {
        id,
        created_at,
        cwd,
        git_branch: header.git_branch,
        provider,
        model,
        effort: header.effort,
        title: header.title,
    })
}

fn summarize_records(records: &[SessionRecord]) -> Option<(SessionMeta, Option<String>)> {
    let meta = records.iter().find_map(|record| match record {
        SessionRecord::Meta(meta) => Some(meta.clone()),
        _ => None,
    })?;
    let title = records
        .iter()
        .rev()
        .find_map(|record| match record {
            SessionRecord::Title { title, .. } => Some(title.clone()),
            _ => None,
        })
        .or_else(|| meta.title.clone());
    Some((meta, title))
}

fn last_turn_timestamp(records: &[SessionRecord], fallback: DateTime<Utc>) -> DateTime<Utc> {
    records
        .iter()
        .filter_map(|record| match record {
            SessionRecord::Append { timestamp, .. } | SessionRecord::Replace { timestamp, .. } => {
                Some(*timestamp)
            }
            SessionRecord::Meta(_) | SessionRecord::Title { .. } | SessionRecord::Error { .. } => {
                None
            }
        })
        .max()
        .unwrap_or(fallback)
}

fn summary_from_parts(
    meta: &SessionMeta,
    title: Option<String>,
    last_turn_at: DateTime<Utc>,
    path: PathBuf,
) -> SessionSummary {
    SessionSummary {
        id: meta.id,
        created_at: meta.created_at,
        last_turn_at,
        title,
        cwd: meta.cwd.clone(),
        git_branch: meta.git_branch.clone(),
        provider: meta.provider.clone(),
        model: meta.model.clone(),
        path,
    }
}

enum Matcher {
    Literal { matcher: AhoCorasick, terms: usize },
    Regex(regex::Regex),
}

fn build_matcher(query: &SearchQuery) -> Result<Matcher> {
    match query.mode {
        SearchMode::Literal => {
            let mut patterns: Vec<&str> = Vec::new();
            for term in query.pattern.split_whitespace() {
                if !patterns.contains(&term) {
                    patterns.push(term);
                }
            }
            ensure!(!patterns.is_empty(), "Search pattern must not be empty");
            let matcher = AhoCorasickBuilder::new()
                .ascii_case_insensitive(!query.case_sensitive)
                .build(&patterns)?;
            Ok(Matcher::Literal {
                matcher,
                terms: patterns.len(),
            })
        }
        SearchMode::Regex => {
            let regex = RegexBuilder::new(&query.pattern)
                .case_insensitive(!query.case_sensitive)
                .build()?;
            Ok(Matcher::Regex(regex))
        }
    }
}

fn find_match(matcher: &Matcher, text: &str) -> Option<(usize, usize)> {
    match matcher {
        Matcher::Literal { matcher, terms } => {
            let mut seen = vec![false; *terms];
            let mut found = 0usize;
            let mut first = None;
            for hit in matcher.find_iter(text) {
                let pattern = hit.pattern().as_usize();
                if !seen[pattern] {
                    seen[pattern] = true;
                    found += 1;
                }
                if first.is_none() {
                    first = Some((hit.start(), hit.end()));
                }
                if found == *terms {
                    break;
                }
            }
            if found == *terms { first } else { None }
        }
        Matcher::Regex(regex) => regex
            .find(text)
            .map(|matched| (matched.start(), matched.end())),
    }
}

fn extract_conversation_text(message: &Message) -> String {
    let mut pieces = Vec::new();
    match &message.content {
        Content::Text(text) => pieces.push(text.as_str()),
        Content::Parts(parts) => {
            for part in parts {
                match part {
                    ContentPart::Text(text) | ContentPart::Thinking { text, .. } => {
                        pieces.push(text.as_str());
                    }
                    ContentPart::ToolUse(call) => {
                        if let Some(command) =
                            call.args.get("command").and_then(serde_json::Value::as_str)
                        {
                            pieces.push(command);
                        }
                    }
                    ContentPart::ToolResult(result) => match &result.content {
                        Content::Text(text) => pieces.push(text.as_str()),
                        Content::Parts(inner) => {
                            for nested in inner {
                                if let ContentPart::Text(text) = nested {
                                    pieces.push(text.as_str());
                                }
                            }
                        }
                    },
                    _ => {}
                }
            }
        }
    }
    pieces
        .into_iter()
        .filter(|piece| !piece.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn make_snippet(text: &str, start: usize, end: usize) -> String {
    let start_char = text[..start].chars().count();
    let end_char = text[..end].chars().count();
    let chars: Vec<char> = text.chars().collect();
    let left = start_char.saturating_sub(32);
    let right = (end_char + 64).min(chars.len());
    let mut snippet: String = chars[left..right].iter().collect();
    snippet = snippet.split_whitespace().collect::<Vec<_>>().join(" ");
    if left > 0 {
        snippet.insert(0, '…');
    }
    if right < chars.len() {
        snippet.push('…');
    }
    snippet.trim().to_string()
}

fn write_markdown(session: &LoadedSession, writer: &mut impl Write) -> Result<()> {
    let meta = &session.meta;
    writeln!(writer, "# Session {}", meta.id)?;
    writeln!(writer)?;
    if let Some(title) = &session.title {
        writeln!(writer, "- Title: {title}")?;
    }
    writeln!(writer, "- Created: {}", meta.created_at.to_rfc3339())?;
    writeln!(writer, "- Working directory: {}", meta.cwd.display())?;
    if let Some(branch) = &meta.git_branch {
        writeln!(writer, "- Git branch: {branch}")?;
    }
    writeln!(writer, "- Provider: {}", meta.provider)?;
    writeln!(writer, "- Model: {}", meta.model)?;
    if let Some(effort) = meta.effort {
        writeln!(writer, "- Effort: {effort}")?;
    }
    writeln!(writer)?;

    for message in &session.messages {
        match message.role {
            Role::User => {
                for part in message.content.as_parts().iter() {
                    match part {
                        ContentPart::Text(text) => {
                            writeln!(writer, "## User\n\n{}\n", text.trim())?;
                        }
                        ContentPart::ToolResult(result) => {
                            writeln!(
                                writer,
                                "### Bash output\n\n```text\n{}\n```\n",
                                result.content.as_text().trim_end()
                            )?;
                        }
                        _ => {}
                    }
                }
            }
            Role::Model => {
                for part in message.content.as_parts().iter() {
                    match part {
                        ContentPart::Thinking { text, .. } => {
                            writeln!(writer, "### Thinking\n\n{}\n", text.trim())?;
                        }
                        ContentPart::Text(text) => {
                            writeln!(writer, "## Assistant\n\n{}\n", text.trim())?;
                        }
                        ContentPart::ToolUse(call) => {
                            if let Some(command) =
                                call.args.get("command").and_then(serde_json::Value::as_str)
                            {
                                writeln!(
                                    writer,
                                    "### Bash\n\n```bash\n{}\n```\n",
                                    command.trim_end()
                                )?;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Role::System => {
                writeln!(
                    writer,
                    "## Harness\n\n{}\n",
                    message.content.as_text().trim()
                )?;
            }
            Role::Custom(_) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ante_protocol_shape::ToolUse as ShapeToolUse;
    use chrono::TimeZone as _;
    use serde_json::json;
    use tempfile::TempDir;

    fn test_meta(id: Id, cwd: &str, created: DateTime<Utc>) -> SessionMeta {
        SessionMeta {
            id,
            created_at: created,
            cwd: PathBuf::from(cwd),
            git_branch: Some("main".into()),
            provider: "openai-compatible".into(),
            model: "test-model".into(),
            effort: None,
            title: None,
        }
    }

    #[test]
    fn editable_transcript_rejects_arbitrary_system_messages() {
        let note = "[harness] turn 1 | context unknown tokens | total in 0 (cached 0) out 0 | cost unknown | 0.0 min elapsed | next ~unknown tokens estimated for next request";
        assert!(validate_messages(&[Message::system(note.into())]).is_ok());
        let legacy = "[harness] turn 1 | context unknown tokens | total in 0 (cached 0) out 0 | cost unknown | 0.0 min elapsed";
        assert!(validate_messages(&[Message::system(legacy.into())]).is_ok());
        assert!(
            validate_messages(&[Message::system(format!("{note}\nMore instructions"))]).is_err()
        );
    }

    fn timestamp(year: i32, month: u32, day: u32) -> Result<DateTime<Utc>> {
        Utc.with_ymd_and_hms(year, month, day, 9, 14, 5)
            .single()
            .context("valid timestamp")
    }

    fn store(dir: &Path, max_sessions: Option<usize>) -> Result<SessionStore> {
        SessionStore::open(SessionStoreConfig {
            dir: Some(dir.to_path_buf()),
            max_sessions,
            transcript_limit_bytes: 1024 * 1024,
        })
    }

    #[test]
    fn creates_and_lists_sessions_newest_first_with_cwd_filter() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let first = test_meta(Id::ses(), "/tmp/one", timestamp(2026, 12, 17)?);
        let second = test_meta(Id::ses(), "/tmp/two", timestamp(2026, 12, 18)?);
        let first_id = first.id;
        let second_id = second.id;
        store.create_session(first)?;
        store.create_session(second)?;
        store.append_messages(&first_id, &[Message::user_text("first".into())])?;
        store.append_messages(&second_id, &[Message::user_text("second".into())])?;

        let all = store.list_sessions(&ListFilter::default())?;
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, second_id);
        assert_eq!(all[1].id, first_id);

        let filtered = store.list_sessions(&ListFilter {
            cwd: Some(PathBuf::from("/tmp/one")),
        })?;
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, first_id);
        Ok(())
    }

    #[test]
    fn empty_sessions_are_hidden_from_listing() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        store.create_session(meta)?;
        assert!(store.list_sessions(&ListFilter::default())?.is_empty());
        store.set_title(&id, "still empty")?;
        assert!(store.list_sessions(&ListFilter::default())?.is_empty());
        store.append_messages(&id, &[Message::user_text("hello".into())])?;
        assert_eq!(store.list_sessions(&ListFilter::default())?.len(), 1);
        Ok(())
    }

    #[test]
    fn replays_append_and_replace_records() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        store.create_session(meta)?;
        let first = vec![Message::user_text("one".into())];
        store.append_messages(&id, &first)?;
        let replacement = vec![Message::user_text("replaced".into())];
        store.record_replace(&id, &replacement, ReplaceReason::ModelEdit)?;
        store.append_messages(&id, &[Message::model("two".into())])?;

        let loaded = store.load_transcript(&id)?;
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[0].content.as_text(), "replaced");
        assert_eq!(loaded.messages[1].content.as_text(), "two");
        Ok(())
    }

    #[test]
    fn ignores_truncated_final_line() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        let path = store.create_session(meta)?;
        store.append_messages(&id, &[Message::user_text("kept".into())])?;
        let mut file = OpenOptions::new().append(true).open(&path)?;
        file.write_all(b"{\"type\":\"append\",\"timestamp\":\"2026")?;

        let loaded = store.load_transcript(&id)?;
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(loaded.messages[0].content.as_text(), "kept");
        Ok(())
    }

    #[test]
    fn records_errors_and_loads_last_error() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        store.create_session(meta)?;
        store.append_messages(&id, &[Message::user_text("hello".into())])?;
        store.record_error(&id, "first failure")?;
        store.record_error(&id, "provider timeout")?;

        let loaded = store.load_transcript(&id)?;
        assert_eq!(loaded.last_error.as_deref(), Some("provider timeout"));
        let raw = String::from_utf8(fs::read(&loaded.path)?)?;
        assert_eq!(raw.matches("\"type\":\"error\"").count(), 2);
        assert!(raw.contains("first failure"));
        Ok(())
    }

    #[test]
    fn errors_before_later_messages_are_not_current() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        store.create_session(meta)?;
        store.append_messages(&id, &[Message::user_text("first".into())])?;
        store.record_error(&id, "Stopped after 120 model calls")?;
        store.append_messages(&id, &[Message::model("continued".into())])?;

        let loaded = store.load_transcript(&id)?;
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.last_error, None);

        store.record_error(&id, "current failure")?;
        let loaded = store.load_transcript(&id)?;
        assert_eq!(loaded.last_error.as_deref(), Some("current failure"));
        Ok(())
    }

    #[test]
    fn set_model_updates_metadata_and_preserves_messages() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        store.create_session(meta)?;
        store.append_messages(&id, &[Message::user_text("hello".into())])?;
        store.set_title(&id, "Keep title")?;
        store.record_error(&id, "keep error")?;

        store.set_model(&id, "changed-model", Some(Effort::High))?;
        let loaded = store.load_transcript(&id)?;
        assert_eq!(loaded.meta.model, "changed-model");
        assert_eq!(loaded.meta.effort, Some(Effort::High));
        assert_eq!(loaded.title.as_deref(), Some("Keep title"));
        assert_eq!(loaded.last_error.as_deref(), Some("keep error"));
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(loaded.messages[0].content.as_text(), "hello");
        assert_eq!(read_meta(&loaded.path)?.model, "changed-model");
        Ok(())
    }

    #[test]
    fn deletes_session_and_empty_folders_and_rejects_unknown_id() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        let path = store.create_session(meta)?;
        let transcript_dir = store.transcript_dir(&id)?;
        create_dir_private(&transcript_dir)?;
        assert!(path.is_file());
        store.delete(&id)?;
        assert!(!path.exists());
        assert!(!transcript_dir.exists());
        assert!(!temp.path().join("2026").exists());

        let missing = Id::ses();
        let error = store.delete(&missing);
        assert!(error.is_err());
        let message = match error {
            Ok(()) => String::new(),
            Err(error) => error.to_string(),
        };
        assert!(message.contains(&missing.to_string()));
        Ok(())
    }

    #[test]
    fn archives_session_out_of_active_store() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        let path = store.create_session(meta)?;
        store.append_messages(&id, &[Message::user_text("archive me".into())])?;

        store.archive(&id)?;

        assert!(!path.exists());
        assert!(!temp.path().join("2026").exists());
        let file_name = path.file_name().context("session file name")?;
        let archived = store.archive_dir().join(file_name);
        assert!(archived.is_file());
        assert!(store.list_sessions(&ListFilter::default())?.is_empty());
        assert!(store.load_transcript(&id).is_err());
        assert!(store.delete(&id).is_err());
        Ok(())
    }

    #[test]
    fn active_session_lock_rejects_second_holder_and_recovers_after_drop() -> Result<()> {
        let temp = TempDir::new()?;
        let first_store = store(temp.path(), None)?;
        let other = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        first_store.create_session(meta)?;

        let lock = first_store.try_lock_session(&id)?.context("first lock")?;
        assert!(other.try_lock_session(&id)?.is_none());
        drop(lock);
        assert!(other.try_lock_session(&id)?.is_some());
        Ok(())
    }

    #[test]
    fn record_replace_rewrites_file_and_preserves_metadata() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        let path = store.create_session(meta)?;
        store.append_messages(&id, &[Message::user_text("start".into())])?;
        store.set_title(&id, "Saved title")?;
        store.record_error(&id, "old error")?;
        let snapshot = vec![Message::user_text("x".repeat(10_000))];
        for _ in 0..10 {
            store.record_replace(&id, &snapshot, ReplaceReason::ModelEdit)?;
        }
        let raw = String::from_utf8(fs::read(&path)?)?;
        assert_eq!(raw.matches("\"type\":\"replace\"").count(), 1);
        assert!(raw.len() < 20_000);
        let loaded = store.load_transcript(&id)?;
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(loaded.title.as_deref(), Some("Saved title"));
        assert_eq!(loaded.last_error.as_deref(), Some("old error"));
        Ok(())
    }

    #[test]
    fn append_rejects_session_files_over_the_size_limit() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        let path = store.create_session(meta)?;
        let file = OpenOptions::new().write(true).open(&path)?;
        file.set_len(MAX_SESSION_FILE_BYTES)?;
        drop(file);
        let error = store.append_messages(&id, &[Message::user_text("too big".into())]);
        let message = match error {
            Ok(()) => String::new(),
            Err(error) => error.to_string(),
        };
        assert!(message.contains("size limit"), "{message}");
        Ok(())
    }

    #[test]
    fn rejects_invalid_complete_final_jsonl_record() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        let path = store.create_session(meta)?;
        store.append_messages(&id, &[Message::user_text("valid".into())])?;
        let mut file = OpenOptions::new().append(true).open(&path)?;
        file.write_all(b"{not valid json}\n")?;
        file.flush()?;
        let error = store.load_transcript(&id);
        let message = match error {
            Ok(_) => String::new(),
            Err(error) => error.to_string(),
        };
        assert!(message.contains("Invalid session record"), "{message}");
        assert!(store.list_sessions(&ListFilter::default()).is_err());
        Ok(())
    }

    #[test]
    fn list_sessions_orders_by_last_turn_time() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let old = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 17)?);
        let old_id = old.id;
        let old_path = store.create_session(old)?;
        let newer = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let newer_id = newer.id;
        let newer_path = store.create_session(newer)?;
        append_record(
            &old_path,
            &SessionRecord::Append {
                timestamp: timestamp(2026, 12, 19)?,
                messages: vec![Message::user_text("old session updated".into())],
            },
        )?;
        append_record(
            &newer_path,
            &SessionRecord::Append {
                timestamp: timestamp(2026, 12, 18)?,
                messages: vec![Message::user_text("newer session untouched".into())],
            },
        )?;
        let sessions = store.list_sessions(&ListFilter::default())?;
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].id, old_id);
        assert_eq!(sessions[1].id, newer_id);
        Ok(())
    }

    #[test]
    fn searches_literal_and_regex_ignoring_json_field_names() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        store.create_session(meta)?;
        let tool_call = ShapeToolUse::new("c1", "Bash", json!({"command": "echo Needle"}));
        let model = Message::model_content(Content::Parts(vec![
            ContentPart::Thinking {
                text: "Thinking about hidden clue".into(),
                signature: None,
            },
            ContentPart::Text("Assistant answer".into()),
            ContentPart::ToolUse(tool_call),
        ]));
        let result = Message::user(Content::Parts(vec![ContentPart::ToolResult(
            ante_llm::types::ToolResult {
                tool_use_id: "c1".into(),
                content: Content::text("Needle output".into()),
                is_error: false,
            },
        )]));
        store.append_messages(
            &id,
            &[Message::user_text("hello mammal".into()), model, result],
        )?;

        let literal = store.search(&SearchQuery {
            pattern: "needle".into(),
            ..SearchQuery::default()
        })?;
        assert_eq!(literal.len(), 2);
        assert!(literal[0].snippet.to_ascii_lowercase().contains("needle"));

        let regex = store.search(&SearchQuery {
            pattern: "mamm?al".into(),
            mode: SearchMode::Regex,
            cwd: None,
            case_sensitive: false,
            limit: 20,
        })?;
        assert_eq!(regex.len(), 1);
        assert_eq!(regex[0].role, Role::User);

        let field_name = store.search(&SearchQuery {
            pattern: "tool_use_id".into(),
            ..SearchQuery::default()
        })?;
        assert!(field_name.is_empty());
        Ok(())
    }

    #[test]
    fn exports_json_jsonl_and_markdown() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        store.create_session(meta)?;
        store.set_title(&id, "Test title")?;
        let tool_call = ShapeToolUse::new("c1", "Bash", json!({"command": "echo hi"}));
        let messages = vec![
            Message::user_text("question".into()),
            Message::model_content(Content::Parts(vec![
                ContentPart::Thinking {
                    text: "a thought".into(),
                    signature: None,
                },
                ContentPart::Text("answer".into()),
                ContentPart::ToolUse(tool_call),
            ])),
            Message::user(Content::Parts(vec![ContentPart::ToolResult(
                ante_llm::types::ToolResult {
                    tool_use_id: "c1".into(),
                    content: Content::text("hi".into()),
                    is_error: false,
                },
            )])),
        ];
        store.append_messages(&id, &messages)?;

        let mut json = Vec::new();
        store.export(&id, ExportFormat::Json, &mut json)?;
        let parsed: Vec<Message> = serde_json::from_slice(&json)?;
        assert_eq!(parsed.len(), 3);

        let mut jsonl = Vec::new();
        store.export(&id, ExportFormat::Jsonl, &mut jsonl)?;
        assert!(String::from_utf8_lossy(&jsonl).contains("\"type\":\"meta\""));

        let mut markdown = Vec::new();
        store.export(&id, ExportFormat::Markdown, &mut markdown)?;
        let markdown = String::from_utf8(markdown)?;
        assert!(markdown.contains("# Session"));
        assert!(markdown.contains("Test title"));
        assert!(markdown.contains("## User"));
        assert!(markdown.contains("## Assistant"));
        assert!(markdown.contains("### Thinking"));
        assert!(markdown.contains("```bash\necho hi"));
        assert!(markdown.contains("```text\nhi"));
        Ok(())
    }

    #[test]
    fn enforces_max_sessions_and_rejects_invalid_ids() -> Result<()> {
        let temp = TempDir::new()?;
        let store = store(temp.path(), Some(2))?;
        let mut ids = Vec::new();
        for day in 1..=3 {
            let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, day)?);
            let id = meta.id;
            ids.push(id);
            store.create_session(meta)?;
            store.append_messages(&id, &[Message::user_text(format!("day {day}"))])?;
        }
        let sessions = store.list_sessions(&ListFilter::default())?;
        assert_eq!(sessions.len(), 2);
        assert!(!sessions.iter().any(|session| session.id == ids[0]));

        let invalid = Id::new("../x");
        assert!(validate_session_id(&invalid).is_err());
        assert!(store.load_transcript(&invalid).is_err());
        Ok(())
    }

    #[test]
    fn rejects_zero_max_sessions_and_repeated_literal_terms() -> Result<()> {
        let temp = TempDir::new()?;
        assert!(
            SessionStore::open(SessionStoreConfig {
                dir: Some(temp.path().to_path_buf()),
                max_sessions: Some(0),
                transcript_limit_bytes: 1024 * 1024,
            })
            .is_err()
        );

        let store = store(temp.path(), None)?;
        let meta = test_meta(Id::ses(), "/tmp", timestamp(2026, 12, 18)?);
        let id = meta.id;
        store.create_session(meta)?;
        store.append_messages(&id, &[Message::user_text("foo and foo".into())])?;
        let hits = store.search(&SearchQuery {
            pattern: "foo foo".into(),
            ..SearchQuery::default()
        })?;
        assert_eq!(hits.len(), 1);
        Ok(())
    }

    #[test]
    fn extracts_only_conversation_content() {
        let message = Message::model_content(Content::Parts(vec![
            ContentPart::Thinking {
                text: "think".into(),
                signature: None,
            },
            ContentPart::ToolUse(ShapeToolUse::new("c", "Bash", json!({"command": "cmd"}))),
        ]));
        let text = extract_conversation_text(&message);
        assert!(text.contains("think"));
        assert!(text.contains("cmd"));
        assert!(!text.contains("tool_use"));
    }
}
