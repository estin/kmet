//! SCLS LSP client for prompt completion.

use std::{
    fmt::Write as _,
    io::{BufRead, BufReader, Write},
    ops::Range,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::settings::CompletionSettings;

const COMPLETION_TRIGGER: u64 = 1;

/// One prompt completion request, identified by a monotonically increasing id.
#[derive(Clone, Debug)]
pub(crate) struct CompletionRequest {
    pub(crate) id: u64,
    pub(crate) text: String,
    pub(crate) cursor: usize,
    pub(crate) token: Range<usize>,
    pub(crate) context: String,
}

/// One completion candidate, with a byte range in the request text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CompletionItem {
    pub(crate) label: String,
    pub(crate) detail: Option<String>,
    pub(crate) insert_text: String,
    pub(crate) replace: Range<usize>,
}

/// Result of one completion request.
#[derive(Debug)]
pub(crate) struct CompletionResponse {
    pub(crate) id: u64,
    pub(crate) result: std::result::Result<Vec<CompletionItem>, String>,
}

/// Async handle to the SCLS worker thread.
pub(crate) struct CompletionService {
    slot: Arc<RequestSlot>,
    responses: UnboundedReceiver<CompletionResponse>,
    responses_tx: tokio::sync::mpsc::UnboundedSender<CompletionResponse>,
    spawn_error: Option<String>,
}

impl Drop for CompletionService {
    fn drop(&mut self) {
        self.slot.close();
    }
}

struct RequestSlot {
    pending: Mutex<Option<CompletionRequest>>,
    ready: Condvar,
    closed: AtomicBool,
}

impl RequestSlot {
    fn new() -> Self {
        Self {
            pending: Mutex::new(None),
            ready: Condvar::new(),
            closed: AtomicBool::new(false),
        }
    }

    fn set(&self, request: CompletionRequest) -> std::result::Result<(), CompletionRequest> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(request);
        }
        let mut pending = match self.pending.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *pending = Some(request);
        self.ready.notify_one();
        Ok(())
    }

    fn take(&self) -> Option<CompletionRequest> {
        let mut pending = match self.pending.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        loop {
            if let Some(request) = pending.take() {
                return Some(request);
            }
            if self.closed.load(Ordering::SeqCst) {
                return None;
            }
            pending = match self.ready.wait(pending) {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.ready.notify_all();
    }
}

impl CompletionService {
    /// Start the SCLS worker. The process is started when the first request arrives.
    pub(crate) fn spawn(settings: &CompletionSettings, cwd: PathBuf) -> Self {
        let slot = Arc::new(RequestSlot::new());
        let (response_tx, response_rx) = tokio::sync::mpsc::unbounded_channel();
        let responses_tx = response_tx.clone();
        let command = settings.command.clone();
        let args = settings.args.clone();
        let timeout = settings.timeout;
        let env = settings.env.clone();
        let worker_slot = Arc::clone(&slot);
        let spawn_error =
            match thread::Builder::new()
                .name("kmet-completion".into())
                .spawn(move || {
                    worker(
                        &command,
                        &args,
                        &cwd,
                        timeout,
                        &env,
                        &worker_slot,
                        &response_tx,
                    );
                }) {
                Ok(_) => None,
                Err(error) => Some(format!("start completion worker: {error}")),
            };
        Self {
            slot,
            responses: response_rx,
            responses_tx,
            spawn_error,
        }
    }

    pub(crate) fn request(
        &self,
        request: CompletionRequest,
    ) -> std::result::Result<(), CompletionRequest> {
        if let Some(error) = &self.spawn_error {
            let id = request.id;
            let _ = self.responses_tx.send(CompletionResponse {
                id,
                result: Err(error.clone()),
            });
            return Ok(());
        }
        self.slot.set(request)
    }

    pub(crate) async fn recv(&mut self) -> Option<CompletionResponse> {
        self.responses.recv().await
    }
}

fn worker(
    command: &str,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
    env: &std::collections::BTreeMap<String, String>,
    slot: &RequestSlot,
    responses: &tokio::sync::mpsc::UnboundedSender<CompletionResponse>,
) {
    let mut client: Option<LspClient> = None;
    while let Some(request) = slot.take() {
        if client.is_none() {
            match LspClient::start(command, args, cwd, timeout, env) {
                Ok(started) => client = Some(started),
                Err(error) => {
                    let _ = responses.send(CompletionResponse {
                        id: request.id,
                        result: Err(error.to_string()),
                    });
                    continue;
                }
            }
        }
        let Some(active) = client.as_mut() else {
            continue;
        };
        let result = active.complete(&request).map_err(|error| error.to_string());
        if result.is_err() {
            client = None;
        }
        let _ = responses.send(CompletionResponse {
            id: request.id,
            result,
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PositionEncoding {
    Utf8,
    Utf16,
    Utf32,
}

impl PositionEncoding {
    fn parse(value: Option<&str>) -> Self {
        match value {
            Some("utf-8") => Self::Utf8,
            Some("utf-32") => Self::Utf32,
            _ => Self::Utf16,
        }
    }

    fn units(self, ch: char) -> usize {
        match self {
            Self::Utf8 => ch.len_utf8(),
            Self::Utf16 => ch.len_utf16(),
            Self::Utf32 => 1,
        }
    }
}

struct LspClient {
    child: Child,
    input: ChildStdin,
    messages: mpsc::Receiver<std::result::Result<Value, String>>,
    reader: Option<thread::JoinHandle<()>>,
    timeout: Duration,
    next_id: u64,
    encoding: PositionEncoding,
    main_uri: String,
    context_uri: String,
    main_version: u64,
    context_version: u64,
    main_open: bool,
    context_open: bool,
    last_main_text: String,
    last_context_text: String,
}

impl Drop for LspClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl LspClient {
    fn start(
        command: &str,
        args: &[String],
        cwd: &Path,
        timeout: Duration,
        env: &std::collections::BTreeMap<String, String>,
    ) -> Result<Self> {
        let mut child = Command::new(command)
            .args(args)
            .envs(env.iter())
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("start completion server '{command}'"))?;
        let input = child.stdin.take().context("completion server stdin")?;
        let output = child.stdout.take().context("completion server stdout")?;
        let (message_tx, messages) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut reader = BufReader::new(output);
            loop {
                match read_message(&mut reader) {
                    Ok(message) => {
                        if message_tx.send(Ok(message)).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        let _ = message_tx.send(Err(error.to_string()));
                        return;
                    }
                }
            }
        });
        let mut client = Self {
            child,
            input,
            messages,
            reader: Some(reader),
            timeout,
            next_id: 1,
            encoding: PositionEncoding::Utf16,
            main_uri: file_uri(&cwd.join(".kmet-prompt")),
            context_uri: file_uri(&cwd.join(".kmet-context")),
            main_version: 0,
            context_version: 0,
            main_open: false,
            context_open: false,
            last_main_text: String::new(),
            last_context_text: String::new(),
        };
        let params = json!({
            "processId": Value::Null,
            "rootUri": file_uri(cwd),
            "capabilities": {
                "textDocument": {
                    "completion": {
                        "completionItem": { "snippetSupport": false }
                    }
                }
            },
            "initializationOptions": completion_settings_json()
        });
        let result = client.request("initialize", &params)?;
        let encoding = result
            .get("capabilities")
            .and_then(|value| value.get("positionEncoding"))
            .and_then(Value::as_str);
        client.encoding = PositionEncoding::parse(encoding);
        client.notify("initialized", &json!({}))?;
        client.notify(
            "workspace/didChangeConfiguration",
            &json!({ "settings": completion_settings_json() }),
        )?;
        // SCLS applies configuration through its backend event loop. Let it
        // start before the first completion request.
        thread::sleep(Duration::from_millis(30));
        Ok(client)
    }

    fn complete(&mut self, request: &CompletionRequest) -> Result<Vec<CompletionItem>> {
        self.update_main_document(&request.text)?;
        self.update_context_document(&request.context)?;
        thread::sleep(Duration::from_millis(5));
        let position = position_at(&request.text, request.cursor, self.encoding);
        let result = self.request(
            "textDocument/completion",
            &json!({
                "textDocument": { "uri": self.main_uri },
                "position": { "line": position.0, "character": position.1 },
                "context": { "triggerKind": COMPLETION_TRIGGER }
            }),
        )?;
        Ok(completion_items_from_json(
            &result,
            &request.text,
            &request.token,
            self.encoding,
        ))
    }

    fn update_main_document(&mut self, text: &str) -> Result<()> {
        if self.main_open && self.last_main_text == text {
            return Ok(());
        }
        text.clone_into(&mut self.last_main_text);
        self.main_version = self.main_version.saturating_add(1);
        if self.main_open {
            self.notify(
                "textDocument/didChange",
                &json!({
                    "textDocument": { "uri": self.main_uri, "version": self.main_version },
                    "contentChanges": [{ "text": text }]
                }),
            )?;
        } else {
            self.main_open = true;
            self.notify(
                "textDocument/didOpen",
                &json!({
                    "textDocument": {
                        "uri": self.main_uri,
                        "languageId": "agent-prompt",
                        "version": self.main_version,
                        "text": text
                    }
                }),
            )?;
        }
        Ok(())
    }

    fn update_context_document(&mut self, text: &str) -> Result<()> {
        if self.context_open && self.last_context_text == text {
            return Ok(());
        }
        text.clone_into(&mut self.last_context_text);
        self.context_version = self.context_version.saturating_add(1);
        if self.context_open {
            self.notify(
                "textDocument/didChange",
                &json!({
                    "textDocument": { "uri": self.context_uri, "version": self.context_version },
                    "contentChanges": [{ "text": text }]
                }),
            )?;
        } else {
            self.context_open = true;
            self.notify(
                "textDocument/didOpen",
                &json!({
                    "textDocument": {
                        "uri": self.context_uri,
                        "languageId": "plaintext",
                        "version": self.context_version,
                        "text": text
                    }
                }),
            )?;
        }
        Ok(())
    }

    fn notify(&mut self, method: &str, params: &Value) -> Result<()> {
        write_message(
            &mut self.input,
            &json!({ "jsonrpc": "2.0", "method": method, "params": params }),
        )
    }

    fn request(&mut self, method: &str, params: &Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        write_message(
            &mut self.input,
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        )?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = match self.messages.recv_timeout(remaining) {
                Ok(Ok(message)) => message,
                Ok(Err(error)) => bail!("completion server error during {method}: {error}"),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    bail!("completion server timed out during {method}")
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("completion server closed the connection during {method}")
                }
            };
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                bail!("LSP error for {method}: {error}");
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

fn completion_settings_json() -> Value {
    json!({
        "feature_words": true,
        "feature_paths": true,
        "feature_snippets": false,
        "feature_unicode_input": false,
        "feature_citations": false
    })
}

fn write_message(writer: &mut impl Write, message: &Value) -> Result<()> {
    let body = serde_json::to_vec(message)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

fn read_message(reader: &mut impl BufRead) -> Result<Value> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            bail!("completion server closed its stdout");
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length:") {
            length = Some(value.trim().parse::<usize>()?);
        }
    }
    let length = length.context("LSP message has no Content-Length header")?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body).context("decode LSP message")
}

fn file_uri(path: &Path) -> String {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut uri = String::from("file://");
    for byte in path.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

fn position_at(text: &str, offset: usize, encoding: PositionEncoding) -> (u32, u32) {
    let before = &text[..offset.min(text.len())];
    let line =
        u32::try_from(before.bytes().filter(|byte| *byte == b'\n').count()).unwrap_or(u32::MAX);
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let character = before[line_start..]
        .chars()
        .map(|ch| encoding.units(ch))
        .sum::<usize>();
    (line, u32::try_from(character).unwrap_or(u32::MAX))
}

fn offset_at(text: &str, line: u32, character: u32, encoding: PositionEncoding) -> Option<usize> {
    let line = usize::try_from(line).ok()?;
    let mut start = 0;
    for _ in 0..line {
        start += text[start..].find('\n')? + 1;
    }
    let line_end = text[start..]
        .find('\n')
        .map_or(text.len(), |offset| start + offset);
    let mut units = 0usize;
    let character = usize::try_from(character).ok()?;
    for (index, ch) in text[start..line_end].char_indices() {
        if units >= character {
            return Some(start + index);
        }
        units += encoding.units(ch);
    }
    Some(line_end)
}

fn completion_items_from_json(
    value: &Value,
    text: &str,
    token: &Range<usize>,
    encoding: PositionEncoding,
) -> Vec<CompletionItem> {
    let items = value
        .as_array()
        .cloned()
        .or_else(|| value.get("items").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    items
        .iter()
        .filter_map(|item| {
            let label = item.get("label")?.as_str()?.to_owned();
            let edit = item.get("textEdit");
            let insert_text = edit
                .and_then(|edit| edit.get("newText"))
                .and_then(Value::as_str)
                .or_else(|| item.get("insertText").and_then(Value::as_str))
                .unwrap_or(&label)
                .to_owned();
            let replace = edit
                .and_then(|edit| edit.get("replace").or_else(|| edit.get("range")))
                .and_then(|range| {
                    let start = range.get("start")?;
                    let end = range.get("end")?;
                    let start_offset = offset_at(
                        text,
                        u32::try_from(start.get("line")?.as_u64()?).ok()?,
                        u32::try_from(start.get("character")?.as_u64()?).ok()?,
                        encoding,
                    )?;
                    let end_offset = offset_at(
                        text,
                        u32::try_from(end.get("line")?.as_u64()?).ok()?,
                        u32::try_from(end.get("character")?.as_u64()?).ok()?,
                        encoding,
                    )?;
                    (start_offset <= end_offset).then_some(start_offset..end_offset)
                })
                .unwrap_or_else(|| token.clone());
            Some(CompletionItem {
                label,
                detail: item
                    .get("detail")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                insert_text,
                replace,
            })
        })
        .collect()
}

/// Public helpers used by the editor when constructing and checking positions.
pub(crate) fn prompt_completion_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | '~')
}

pub(crate) fn prompt_completion_token(input: &str, cursor: usize) -> Option<Range<usize>> {
    let before = input.get(..cursor)?;
    let start = before
        .char_indices()
        .rfind(|&(_, ch)| !prompt_completion_char(ch))
        .map_or(0, |(index, ch)| index + ch.len_utf8());
    if start == cursor {
        return None;
    }
    let after = &input[cursor..];
    let end = cursor
        + after
            .find(|ch| !prompt_completion_char(ch))
            .unwrap_or(after.len());
    Some(start..end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_use_the_requested_encoding() {
        let text = "é😀x\nnext";
        let offset = "é😀".len();
        assert_eq!(position_at(text, offset, PositionEncoding::Utf16), (0, 3));
        assert_eq!(position_at(text, offset, PositionEncoding::Utf32), (0, 2));
        assert_eq!(offset_at(text, 0, 3, PositionEncoding::Utf16), Some(offset));
        assert_eq!(offset_at(text, 0, 2, PositionEncoding::Utf32), Some(offset));
        assert_eq!(
            offset_at(text, 1, 2, PositionEncoding::Utf16),
            Some(text.len() - 2)
        );
    }

    #[test]
    fn completion_items_use_text_edit_ranges_and_token_fallback() {
        let text = "open src/";
        let token = 5..9;
        let value = json!([
            {
                "label": "src/main.rs",
                "detail": "file",
                "textEdit": {
                    "replace": {
                        "start": { "line": 0, "character": 5 },
                        "end": { "line": 0, "character": 9 }
                    },
                    "newText": "src/main.rs"
                }
            },
            { "label": "src/other.rs" }
        ]);
        let items = completion_items_from_json(&value, text, &token, PositionEncoding::Utf16);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].replace, 5..9);
        assert_eq!(items[1].replace, 5..9);
        assert_eq!(items[0].insert_text, "src/main.rs");
        assert_eq!(items[0].detail.as_deref(), Some("file"));
    }

    #[tokio::test]
    async fn scls_returns_path_completions() -> Result<()> {
        if std::process::Command::new("simple-completion-language-server")
            .arg("--help")
            .output()
            .is_err()
        {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        std::fs::create_dir_all(temp.path().join("src"))?;
        std::fs::write(temp.path().join("src/main.rs"), "")?;
        let settings = CompletionSettings {
            enabled: true,
            command: "simple-completion-language-server".into(),
            args: Vec::new(),
            include_bash: true,
            bash_preview_bytes: 256,
            completion_trigger_len: 2,
            completion_timeout: Duration::from_millis(250),
            timeout: Duration::from_secs(2),
            env: std::collections::BTreeMap::new(),
            recent_context_bytes: 32_768,
        };
        let mut service = CompletionService::spawn(&settings, temp.path().to_path_buf());
        let text = "open src/ma";
        let token = 5..text.len();
        service
            .request(CompletionRequest {
                id: 1,
                text: text.into(),
                cursor: text.len(),
                token,
                context: "src/main.rs".into(),
            })
            .map_err(|_| anyhow::anyhow!("completion worker stopped"))?;
        let response = tokio::time::timeout(std::time::Duration::from_secs(5), service.recv())
            .await
            .context("completion timeout")?
            .context("completion response")?;
        let items = response.result.map_err(anyhow::Error::msg)?;
        assert!(
            items
                .iter()
                .any(|item| item.insert_text.contains("src/main.rs")),
            "expected src/main.rs in {items:?}"
        );
        service
            .request(CompletionRequest {
                id: 2,
                text: "ban".into(),
                cursor: 3,
                token: 0..3,
                context: "banana".into(),
            })
            .map_err(|_| anyhow::anyhow!("completion worker stopped"))?;
        let response = tokio::time::timeout(std::time::Duration::from_secs(5), service.recv())
            .await
            .context("word completion timeout")?
            .context("word completion response")?;
        let items = response.result.map_err(anyhow::Error::msg)?;
        assert!(
            items.iter().any(|item| item.insert_text == "banana"),
            "expected banana in {items:?}"
        );
        Ok(())
    }

    #[test]
    fn completion_token_excludes_punctuation() {
        assert_eq!(
            prompt_completion_token("open src/old,", "open src/".len()),
            Some(5..12)
        );
        assert_eq!(prompt_completion_token("word", 4), Some(0..4));
        assert_eq!(prompt_completion_token(" ", 1), None);
    }
}
