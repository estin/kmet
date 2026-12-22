//! `OpenAI` `/v1/chat/completions` protocol over HTTP/1.1 (Unix socket and HTTP).

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::SummaryError;
use crate::prompt::{SYSTEM_PROMPT, extract_command_from_user_message, format_user_message};

/// `OpenAI` chat completions endpoint path.
pub const CHAT_COMPLETIONS_PATH: &str = "/v1/chat/completions";

/// `OpenAI` models list endpoint path.
pub const MODELS_PATH: &str = "/v1/models";

/// Optional HTTP header sent by Kmet clients to verify the daemon configuration identity.
pub const HEADER_DAEMON_IDENTITY: &str = "x-kmet-daemon-identity";

/// Optional HTTP header sent by Kmet clients to pass the working directory for cache keys.
pub const HEADER_CWD: &str = "x-kmet-cwd";

/// Maximum size of HTTP request or response headers in bytes.
pub const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Maximum size of an HTTP body in bytes. Commands are bounded and Bash output is never sent.
pub const MAX_BODY_BYTES: usize = 256 * 1024;

/// One chat message in an `OpenAI` `/v1/chat/completions` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Message role (`system`, `user`, `assistant`).
    pub role: String,
    /// Message text content.
    #[serde(default)]
    pub content: Option<String>,
}

/// Request payload for `POST /v1/chat/completions`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatCompletionRequest {
    /// Model identifier.
    #[serde(default)]
    pub model: String,
    /// Conversation messages.
    pub messages: Vec<ChatMessage>,
    /// Maximum tokens to generate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<usize>,
    /// Sampling temperature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// Whether to stream responses. Always `false` for command summaries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
}

/// Response payload for `POST /v1/chat/completions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCompletionResponse {
    /// Completion id.
    #[serde(default)]
    pub id: String,
    /// Object type (`chat.completion`).
    #[serde(default)]
    pub object: String,
    /// Unix timestamp in seconds.
    #[serde(default)]
    pub created: u64,
    /// Model identifier.
    #[serde(default)]
    pub model: String,
    /// Returned choices.
    pub choices: Vec<ChatChoice>,
}

/// One choice inside `ChatCompletionResponse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatChoice {
    /// Choice index.
    #[serde(default)]
    pub index: usize,
    /// Assistant message.
    pub message: ChatMessage,
    /// Finish reason (e.g. `stop`).
    #[serde(default)]
    pub finish_reason: Option<String>,
}

/// Response payload for `GET /v1/models`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelListResponse {
    /// Object type (`list`).
    pub object: String,
    /// Available models.
    pub data: Vec<ModelObject>,
}

/// One model entry in `ModelListResponse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelObject {
    /// Model identifier.
    pub id: String,
    /// Object type (`model`).
    pub object: String,
}

/// `OpenAI`-compatible error response envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiErrorEnvelope {
    /// Error details.
    pub error: ApiErrorBody,
}

/// Error body inside `ApiErrorEnvelope`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiErrorBody {
    /// Human-readable error message.
    pub message: String,
    /// Error category.
    #[serde(default, rename = "type")]
    pub kind: String,
    /// Optional machine-readable error code.
    #[serde(default)]
    pub code: Option<String>,
}

/// Build an `OpenAI` `/v1/chat/completions` request for summarizing one Bash command.
#[must_use]
pub fn chat_completions_request(
    model: &str,
    command: &str,
    max_new_tokens: usize,
) -> ChatCompletionRequest {
    ChatCompletionRequest {
        model: model.to_owned(),
        messages: vec![
            ChatMessage {
                role: "system".to_owned(),
                content: Some(SYSTEM_PROMPT.to_owned()),
            },
            ChatMessage {
                role: "user".to_owned(),
                content: Some(format_user_message(command)),
            },
        ],
        max_tokens: Some(max_new_tokens),
        temperature: Some(0.0),
        stream: Some(false),
    }
}

/// Build an `OpenAI` `/v1/chat/completions` response for one validated summary.
#[must_use]
pub fn chat_completions_response(
    id: String,
    model: String,
    summary: String,
) -> ChatCompletionResponse {
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    ChatCompletionResponse {
        id,
        object: "chat.completion".to_owned(),
        created,
        model,
        choices: vec![ChatChoice {
            index: 0,
            message: ChatMessage {
                role: "assistant".to_owned(),
                content: Some(summary),
            },
            finish_reason: Some("stop".to_owned()),
        }],
    }
}

/// Extract the command text from an incoming `/v1/chat/completions` request.
pub fn extract_command_from_request(
    request: &ChatCompletionRequest,
) -> Result<String, SummaryError> {
    if request.stream == Some(true) {
        return Err(SummaryError::Protocol(
            "streaming responses are not supported".to_owned(),
        ));
    }
    let content = request
        .messages
        .iter()
        .rev()
        .find(|message| message.role == "user")
        .and_then(|message| message.content.as_deref())
        .ok_or_else(|| SummaryError::Protocol("missing user message".to_owned()))?;
    let command = extract_command_from_user_message(content);
    if command.is_empty() {
        return Err(SummaryError::EmptyCommand);
    }
    Ok(command.to_owned())
}

/// Extract the assistant text from a `/v1/chat/completions` response.
pub fn extract_content_from_response(
    response: &ChatCompletionResponse,
) -> Result<&str, SummaryError> {
    response
        .choices
        .first()
        .and_then(|choice| choice.message.content.as_deref())
        .filter(|content| !content.trim().is_empty())
        .ok_or(SummaryError::EmptyOutput)
}

/// Map a `SummaryError` to an HTTP status code, reason phrase, and `OpenAI` error envelope.
#[must_use]
pub fn error_to_http(error: &SummaryError) -> (u16, &'static str, ApiErrorEnvelope) {
    let (status, reason, kind) = match error {
        SummaryError::EmptyCommand | SummaryError::Protocol(_) => {
            (400, "Bad Request", "invalid_request_error")
        }
        SummaryError::Handshake(_) => (409, "Conflict", "invalid_request_error"),
        SummaryError::EmptyOutput
        | SummaryError::TooLong { .. }
        | SummaryError::PromptEcho
        | SummaryError::ShellLike => (422, "Unprocessable Entity", "invalid_output_error"),
        SummaryError::Busy => (429, "Too Many Requests", "rate_limit_error"),
        SummaryError::Timeout => (504, "Gateway Timeout", "timeout_error"),
        SummaryError::Disabled | SummaryError::Unavailable(_) => {
            (503, "Service Unavailable", "service_unavailable_error")
        }
        SummaryError::Cancelled | SummaryError::Io(_) | SummaryError::Inference(_) => {
            (500, "Internal Server Error", "server_error")
        }
    };
    let envelope = ApiErrorEnvelope {
        error: ApiErrorBody {
            message: error.to_string(),
            kind: kind.to_owned(),
            code: Some(error.code().to_owned()),
        },
    };
    (status, reason, envelope)
}

/// Map an HTTP error status and optional `OpenAI` error body back to `SummaryError`.
#[must_use]
pub fn error_from_http(status: u16, body: &[u8]) -> SummaryError {
    let parsed = serde_json::from_slice::<ApiErrorEnvelope>(body).ok();
    let code = parsed
        .as_ref()
        .and_then(|envelope| envelope.error.code.as_deref());
    let message = parsed
        .as_ref()
        .map(|envelope| envelope.error.message.trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| {
            let fallback = String::from_utf8_lossy(body).trim().to_owned();
            if fallback.is_empty() {
                format!("HTTP {status}")
            } else {
                fallback
            }
        });

    if let Some(code) = code {
        match code {
            "disabled" => return SummaryError::Disabled,
            "unavailable" => return SummaryError::Unavailable(message),
            "empty_command" => return SummaryError::EmptyCommand,
            "empty_output" => return SummaryError::EmptyOutput,
            "prompt_echo" => return SummaryError::PromptEcho,
            "shell_like" => return SummaryError::ShellLike,
            "timeout" => return SummaryError::Timeout,
            "busy" => return SummaryError::Busy,
            "cancelled" => return SummaryError::Cancelled,
            "handshake" => {
                let reason = message
                    .strip_prefix("handshake failed: ")
                    .unwrap_or(&message)
                    .to_owned();
                return SummaryError::Handshake(reason);
            }
            "protocol" => return SummaryError::Protocol(message),
            "io" => return SummaryError::Io(message),
            "inference" | "too_long" => return SummaryError::Inference(message),
            _ => {}
        }
    }

    match status {
        408 | 504 => SummaryError::Timeout,
        409 => SummaryError::Handshake(message),
        429 => SummaryError::Busy,
        503 => SummaryError::Unavailable(message),
        _ => SummaryError::Inference(format!("HTTP {status}: {message}")),
    }
}

/// Minimal HTTP/1.1 request over a Unix socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// HTTP method (`GET`, `POST`, ...).
    pub method: String,
    /// Request target path (e.g. `/v1/chat/completions`).
    pub path: String,
    /// Lowercase header names mapped to their trimmed values.
    pub headers: HashMap<String, String>,
    /// Raw request body bytes.
    pub body: Vec<u8>,
}

/// Minimal HTTP/1.1 response over a Unix socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP status code (e.g. `200`).
    pub status: u16,
    /// Lowercase header names mapped to their trimmed values.
    pub headers: HashMap<String, String>,
    /// Raw response body bytes.
    pub body: Vec<u8>,
}

/// Write an HTTP/1.1 request with `Content-Length` framing.
pub async fn write_http_request<W>(
    writer: &mut W,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<(), SummaryError>
where
    W: AsyncWrite + Unpin,
{
    if body.len() > MAX_BODY_BYTES {
        return Err(SummaryError::Protocol("request body too large".to_owned()));
    }
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        let clean_value = value.replace(['\r', '\n'], " ");
        head.push_str(name);
        head.push_str(": ");
        head.push_str(&clean_value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        writer.write_all(body).await?;
    }
    writer.flush().await?;
    Ok(())
}

/// Write an HTTP/1.1 JSON response with `Content-Length` framing.
pub async fn write_http_json_response<W, T>(
    writer: &mut W,
    status: u16,
    reason: &str,
    payload: &T,
) -> Result<(), SummaryError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let body =
        serde_json::to_vec(payload).map_err(|error| SummaryError::Protocol(error.to_string()))?;
    if body.len() > MAX_BODY_BYTES {
        return Err(SummaryError::Protocol("response body too large".to_owned()));
    }
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}

/// Read one bounded HTTP/1.1 request. Returns `Ok(None)` on clean EOF before any bytes.
pub async fn read_http_request<R>(reader: &mut R) -> Result<Option<HttpRequest>, SummaryError>
where
    R: AsyncBufRead + Unpin,
{
    let Some(head_bytes) = read_http_head(reader).await? else {
        return Ok(None);
    };
    let head = std::str::from_utf8(&head_bytes)
        .map_err(|_| SummaryError::Protocol("HTTP headers are not valid UTF-8".to_owned()))?;
    let mut lines = head.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| SummaryError::Protocol("missing HTTP request line".to_owned()))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| SummaryError::Protocol("missing HTTP method".to_owned()))?
        .to_owned();
    let raw_target = parts
        .next()
        .ok_or_else(|| SummaryError::Protocol("missing HTTP path".to_owned()))?;
    let version = parts
        .next()
        .ok_or_else(|| SummaryError::Protocol("missing HTTP version".to_owned()))?;
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return Err(SummaryError::Protocol(format!(
            "unsupported HTTP request line: {request_line}"
        )));
    }
    let path = raw_target
        .split_once('?')
        .map_or(raw_target, |(path, _)| path)
        .to_owned();
    let headers = parse_headers(lines)?;
    let body = read_http_body(reader, &headers, false).await?;
    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

/// Read one bounded HTTP/1.1 response.
pub async fn read_http_response<R>(reader: &mut R) -> Result<HttpResponse, SummaryError>
where
    R: AsyncBufRead + Unpin,
{
    let head_bytes = read_http_head(reader)
        .await?
        .ok_or_else(|| SummaryError::Io("daemon closed the connection".to_owned()))?;
    let head = std::str::from_utf8(&head_bytes).map_err(|_| {
        SummaryError::Protocol("HTTP response headers are not valid UTF-8".to_owned())
    })?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| SummaryError::Protocol("missing HTTP status line".to_owned()))?;
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| SummaryError::Protocol("missing HTTP version".to_owned()))?;
    if !version.starts_with("HTTP/1.") {
        return Err(SummaryError::Protocol(format!(
            "unsupported HTTP status line: {status_line}"
        )));
    }
    let status_text = parts
        .next()
        .ok_or_else(|| SummaryError::Protocol("missing HTTP status code".to_owned()))?;
    let status = status_text
        .parse::<u16>()
        .map_err(|_| SummaryError::Protocol(format!("invalid HTTP status code: {status_text}")))?;
    let headers = parse_headers(lines)?;
    let body = read_http_body(reader, &headers, true).await?;
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

async fn read_http_head<R>(reader: &mut R) -> Result<Option<Vec<u8>>, SummaryError>
where
    R: AsyncBufRead + Unpin,
{
    let mut buffer = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buffer.is_empty() {
                return Ok(None);
            }
            return Err(SummaryError::Protocol(
                "unterminated HTTP headers".to_owned(),
            ));
        }
        let search_start = buffer.len().saturating_sub(3);
        let to_take = available.len().min(MAX_HEADER_BYTES + 4 - buffer.len());
        buffer.extend_from_slice(&available[..to_take]);
        if let Some(rel) = find_header_end(&buffer[search_start..]) {
            let end = search_start + rel;
            let consumed_in_chunk = end + 4 - (buffer.len() - to_take);
            reader.consume(consumed_in_chunk);
            buffer.truncate(end);
            return Ok(Some(buffer));
        }
        reader.consume(to_take);
        if buffer.len() > MAX_HEADER_BYTES {
            return Err(SummaryError::Protocol("HTTP headers too large".to_owned()));
        }
    }
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_headers<'a>(
    lines: impl Iterator<Item = &'a str>,
) -> Result<HashMap<String, String>, SummaryError> {
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| SummaryError::Protocol(format!("malformed HTTP header: {line}")))?;
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
    }
    Ok(headers)
}

async fn read_http_body<R>(
    reader: &mut R,
    headers: &HashMap<String, String>,
    allow_eof_body: bool,
) -> Result<Vec<u8>, SummaryError>
where
    R: AsyncBufRead + Unpin,
{
    if let Some(te) = headers.get("transfer-encoding")
        && te.to_ascii_lowercase().contains("chunked")
    {
        return read_chunked_body(reader).await;
    }
    if let Some(raw_len) = headers.get("content-length") {
        let len = raw_len.parse::<usize>().map_err(|_| {
            SummaryError::Protocol(format!("invalid Content-Length header: {raw_len}"))
        })?;
        if len > MAX_BODY_BYTES {
            return Err(SummaryError::Protocol("HTTP body too large".to_owned()));
        }
        let mut body = vec![0u8; len];
        reader
            .read_exact(&mut body)
            .await
            .map_err(|error| SummaryError::Io(error.to_string()))?;
        return Ok(body);
    }
    if !allow_eof_body {
        return Ok(Vec::new());
    }
    let mut body = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        if body.len().saturating_add(read) > MAX_BODY_BYTES {
            return Err(SummaryError::Protocol("HTTP body too large".to_owned()));
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Ok(body)
}

async fn read_line_limited<R>(reader: &mut R, limit: usize) -> Result<String, SummaryError>
where
    R: AsyncBufRead + Unpin,
{
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            break;
        }
        let (take, found_newline) = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or((available.len(), false), |position| (position + 1, true));
        if line.len().saturating_add(take) > limit {
            return Err(SummaryError::Protocol(
                "HTTP chunked line too large".to_owned(),
            ));
        }
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if found_newline {
            break;
        }
    }
    String::from_utf8(line)
        .map_err(|_| SummaryError::Protocol("HTTP chunked line is not valid UTF-8".to_owned()))
}

async fn read_chunked_body<R>(reader: &mut R) -> Result<Vec<u8>, SummaryError>
where
    R: AsyncBufRead + Unpin,
{
    let mut body = Vec::new();
    loop {
        let size_line = read_line_limited(reader, MAX_HEADER_BYTES).await?;
        if size_line.is_empty() {
            return Err(SummaryError::Protocol("truncated chunked body".to_owned()));
        }
        let size_hex = size_line
            .trim()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| SummaryError::Protocol(format!("invalid chunk size: {size_hex}")))?;
        if size == 0 {
            // Drain trailing CRLF (and any trailer lines) up to empty line.
            let mut trailer_bytes = 0usize;
            loop {
                let trailer = read_line_limited(reader, MAX_HEADER_BYTES).await?;
                if trailer.is_empty() || trailer == "\r\n" || trailer == "\n" {
                    break;
                }
                trailer_bytes = trailer_bytes.saturating_add(trailer.len());
                if trailer_bytes > MAX_HEADER_BYTES {
                    return Err(SummaryError::Protocol("HTTP trailers too large".to_owned()));
                }
            }
            return Ok(body);
        }
        if body.len().saturating_add(size) > MAX_BODY_BYTES {
            return Err(SummaryError::Protocol("HTTP body too large".to_owned()));
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader
            .read_exact(&mut body[start..])
            .await
            .map_err(|error| SummaryError::Io(error.to_string()))?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .await
            .map_err(|error| SummaryError::Io(error.to_string()))?;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn roundtrip_http_request_and_response() {
        let req = chat_completions_request("test-model", "git status", 24);
        let body = serde_json::to_vec(&req).unwrap();
        let mut wire = Vec::new();
        write_http_request(
            &mut wire,
            "POST",
            CHAT_COMPLETIONS_PATH,
            &[
                ("Content-Type", "application/json"),
                (HEADER_DAEMON_IDENTITY, "id-1"),
            ],
            &body,
        )
        .await
        .unwrap();

        let mut reader = tokio::io::BufReader::new(&wire[..]);
        let parsed = read_http_request(&mut reader).await.unwrap().unwrap();
        assert_eq!(parsed.method, "POST");
        assert_eq!(parsed.path, CHAT_COMPLETIONS_PATH);
        assert_eq!(
            parsed
                .headers
                .get(HEADER_DAEMON_IDENTITY)
                .map(String::as_str),
            Some("id-1")
        );
        let decoded: ChatCompletionRequest = serde_json::from_slice(&parsed.body).unwrap();
        assert_eq!(
            extract_command_from_request(&decoded).unwrap(),
            "git status"
        );

        let resp = chat_completions_response(
            "chatcmpl-1".to_owned(),
            "test-model".to_owned(),
            "Check git status".to_owned(),
        );
        let mut resp_wire = Vec::new();
        write_http_json_response(&mut resp_wire, 200, "OK", &resp)
            .await
            .unwrap();
        let mut resp_reader = tokio::io::BufReader::new(&resp_wire[..]);
        let parsed_resp = read_http_response(&mut resp_reader).await.unwrap();
        assert_eq!(parsed_resp.status, 200);
        let decoded_resp: ChatCompletionResponse =
            serde_json::from_slice(&parsed_resp.body).unwrap();
        assert_eq!(
            extract_content_from_response(&decoded_resp).unwrap(),
            "Check git status"
        );
    }

    #[tokio::test]
    async fn rejects_oversized_body() {
        let raw = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let mut reader = tokio::io::BufReader::new(raw.as_bytes());
        let result = read_http_request(&mut reader).await;
        assert!(matches!(
            result,
            Err(SummaryError::Protocol(message)) if message.contains("too large")
        ));
    }

    #[tokio::test]
    async fn rejects_oversized_chunked_line() {
        let raw = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n{}",
            "a".repeat(MAX_HEADER_BYTES + 1)
        );
        let mut reader = tokio::io::BufReader::new(raw.as_bytes());
        let result = read_http_request(&mut reader).await;
        assert!(matches!(
            result,
            Err(SummaryError::Protocol(message)) if message.contains("too large")
        ));

        let raw = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n{}",
            "t".repeat(MAX_HEADER_BYTES + 1)
        );
        let mut reader = tokio::io::BufReader::new(raw.as_bytes());
        let result = read_http_request(&mut reader).await;
        assert!(matches!(
            result,
            Err(SummaryError::Protocol(message)) if message.contains("too large")
        ));
    }

    #[tokio::test]
    async fn accepts_valid_chunked_body() {
        let raw = "POST /v1/chat/completions HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n4\r\ntest\r\n0\r\n\r\n";
        let mut reader = tokio::io::BufReader::new(raw.as_bytes());
        let parsed = read_http_request(&mut reader).await.unwrap().unwrap();
        assert_eq!(parsed.body, b"test");
    }

    #[test]
    fn error_roundtrip_preserves_handshake_and_busy() {
        let (status, _, env) = error_to_http(&SummaryError::Busy);
        assert_eq!(status, 429);
        let body = serde_json::to_vec(&env).unwrap();
        assert_eq!(error_from_http(status, &body), SummaryError::Busy);

        let (status, _, env) = error_to_http(&SummaryError::Handshake("identity mismatch".into()));
        assert_eq!(status, 409);
        let body = serde_json::to_vec(&env).unwrap();
        assert_eq!(
            error_from_http(status, &body),
            SummaryError::Handshake("identity mismatch".to_owned())
        );
    }
}
