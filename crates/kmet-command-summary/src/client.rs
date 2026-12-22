//! Client API: local, Unix-socket daemon, or external HTTP transport behind one validation path.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::BufReader;
use tokio::net::UnixStream;

use crate::cache::CacheStats;
use crate::config::{SummaryConfig, SummaryMode};
use crate::error::SummaryError;
use crate::prompt::validate_summary;
use crate::protocol::{
    CHAT_COMPLETIONS_PATH, ChatCompletionResponse, HEADER_CWD, HEADER_DAEMON_IDENTITY,
    chat_completions_request, error_from_http, extract_content_from_response, read_http_response,
    write_http_request,
};
use crate::service::SummaryService;
use crate::socket::{
    StartupLock, candidate_socket_paths, daemon_command, default_socket_path, socket_is_live,
};

/// Alias for the runtime settings type.
pub type SummarizerConfig = SummaryConfig;

/// Public entry point used by Kmet.
///
/// All failures return typed errors. Kmet maps every error to the raw command.
pub enum CommandSummarizer {
    Disabled,
    Local(Box<SummaryService>),
    Daemon(Box<DaemonClient>),
    Http(Box<HttpClient>),
}

impl CommandSummarizer {
    /// Load the summarizer for the configured mode.
    ///
    /// Daemon mode connects lazily, so a missing socket or daemon does not fail
    /// loading. Local mode loads the model and tokenizer once. HTTP mode
    /// validates `base_url` and builds the HTTP client.
    pub fn load(config: SummaryConfig) -> Result<Self, SummaryError> {
        match config.effective_mode() {
            SummaryMode::Disabled => Ok(Self::Disabled),
            SummaryMode::Local => load_local(config),
            SummaryMode::Daemon => Ok(Self::Daemon(Box::new(DaemonClient::new(config)))),
            SummaryMode::Http => Ok(Self::Http(Box::new(HttpClient::new(config)?))),
        }
    }

    /// True when summaries are disabled.
    #[must_use]
    pub const fn is_disabled(&self) -> bool {
        matches!(self, Self::Disabled)
    }

    /// Summarize a command in the current directory.
    pub async fn summarize(&self, command: &str) -> Result<String, SummaryError> {
        let cwd = std::env::current_dir().ok();
        self.summarize_in(command, cwd.as_deref()).await
    }

    /// Summarize a command with an explicit working directory.
    pub async fn summarize_in(
        &self,
        command: &str,
        cwd: Option<&Path>,
    ) -> Result<String, SummaryError> {
        if command.trim().is_empty() {
            return Err(SummaryError::EmptyCommand);
        }
        match self {
            Self::Disabled => Err(SummaryError::Disabled),
            Self::Local(service) => {
                let raw = service.summarize(command, cwd).await?;
                validate_summary(command, &raw, service.config().limits.max_chars)
            }
            Self::Daemon(client) => client.request(command, cwd).await,
            Self::Http(client) => client.request(command).await,
        }
    }

    /// Shared cache statistics when the process has a local service.
    #[must_use]
    pub fn cache_stats(&self) -> Option<CacheStats> {
        match self {
            Self::Local(service) => Some(service.cache_stats()),
            Self::Disabled | Self::Daemon(_) | Self::Http(_) => None,
        }
    }
}

#[cfg(feature = "inference")]
fn load_local(config: SummaryConfig) -> Result<CommandSummarizer, SummaryError> {
    let engine = std::sync::Arc::new(crate::engine::OnnxEngine::load(&config)?);
    Ok(CommandSummarizer::Local(Box::new(SummaryService::new(
        config, engine,
    ))))
}

#[cfg(not(feature = "inference"))]
fn load_local(_config: SummaryConfig) -> Result<CommandSummarizer, SummaryError> {
    Err(SummaryError::Unavailable(
        "local inference is not compiled in; enable the inference feature".to_owned(),
    ))
}

/// Client for an external `OpenAI`-compatible HTTP endpoint.
pub struct HttpClient {
    config: SummaryConfig,
    url: String,
    http: reqwest::Client,
}

impl HttpClient {
    fn new(config: SummaryConfig) -> Result<Self, SummaryError> {
        let url = config.chat_completions_url()?;
        let timeout = config.limits.timeout.max(Duration::from_millis(1));
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(concat!("kmet/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| SummaryError::Unavailable(error.to_string()))?;
        Ok(Self { config, url, http })
    }

    async fn request(&self, command: &str) -> Result<String, SummaryError> {
        let payload = chat_completions_request(
            self.config.request_model(),
            command,
            self.config.limits.max_new_tokens,
        );
        let mut builder = self.http.post(&self.url).json(&payload);
        if let Some(api_key) = self
            .config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            builder = builder.bearer_auth(api_key);
        }
        let response = builder.send().await.map_err(|error| {
            if error.is_timeout() {
                SummaryError::Timeout
            } else {
                SummaryError::Io(error.to_string())
            }
        })?;
        let status = response.status().as_u16();
        let body = response.bytes().await.map_err(|error| {
            if error.is_timeout() {
                SummaryError::Timeout
            } else {
                SummaryError::Io(error.to_string())
            }
        })?;
        if !(200..300).contains(&status) {
            return Err(error_from_http(status, &body));
        }
        let parsed: ChatCompletionResponse = serde_json::from_slice(&body)
            .map_err(|error| SummaryError::Protocol(error.to_string()))?;
        let raw = extract_content_from_response(&parsed)?;
        validate_summary(command, raw, self.config.limits.max_chars)
    }
}

/// Client for the shared daemon over a Unix socket using `OpenAI` `/v1/chat/completions`.
pub struct DaemonClient {
    config: SummaryConfig,
    base_socket: PathBuf,
}

impl DaemonClient {
    fn new(config: SummaryConfig) -> Self {
        let base_socket = config
            .socket_path
            .clone()
            .unwrap_or_else(default_socket_path);
        Self {
            config,
            base_socket,
        }
    }

    async fn request(&self, command: &str, cwd: Option<&Path>) -> Result<String, SummaryError> {
        let identity = self.config.daemon_identity();
        let hash = self.config.daemon_identity_hash();
        let candidates = candidate_socket_paths(&self.base_socket, &hash);
        let mut last_error = SummaryError::Unavailable("no daemon socket path".to_owned());
        for (index, path) in candidates.iter().enumerate() {
            match self.request_on_path(path, command, cwd, &identity).await {
                Ok(summary) => return Ok(summary),
                Err(SummaryError::Handshake(reason)) if reason == "identity mismatch" => {
                    last_error = SummaryError::Handshake(reason);
                }
                Err(SummaryError::Io(_) | SummaryError::Unavailable(_)) => {
                    if index == candidates.len() - 1 && !self.config.autostart {
                        last_error = SummaryError::Unavailable("daemon is not running".to_owned());
                        break;
                    }
                    if let Err(error) = self.ensure_daemon(path).await {
                        last_error = error;
                        continue;
                    }
                    match self.request_on_path(path, command, cwd, &identity).await {
                        Ok(summary) => return Ok(summary),
                        Err(SummaryError::Handshake(reason)) if reason == "identity mismatch" => {
                            last_error = SummaryError::Handshake(reason);
                        }
                        Err(error @ (SummaryError::Io(_) | SummaryError::Unavailable(_))) => {
                            last_error = error;
                        }
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_error)
    }

    async fn request_on_path(
        &self,
        path: &Path,
        command: &str,
        cwd: Option<&Path>,
        identity: &str,
    ) -> Result<String, SummaryError> {
        let stream = tokio::time::timeout(Duration::from_millis(500), UnixStream::connect(path))
            .await
            .map_err(|_| SummaryError::Io("connect timed out".to_owned()))?
            .map_err(|error| SummaryError::Io(error.to_string()))?;
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let payload = chat_completions_request(
            self.config.request_model(),
            command,
            self.config.limits.max_new_tokens,
        );
        let body = serde_json::to_vec(&payload)
            .map_err(|error| SummaryError::Protocol(error.to_string()))?;
        let cwd_text = cwd.map(|path| path.display().to_string());
        let mut headers = vec![
            ("Content-Type", "application/json"),
            (HEADER_DAEMON_IDENTITY, identity),
        ];
        if let Some(cwd_value) = cwd_text.as_deref() {
            headers.push((HEADER_CWD, cwd_value));
        }

        write_http_request(
            &mut write_half,
            "POST",
            CHAT_COMPLETIONS_PATH,
            &headers,
            &body,
        )
        .await?;

        let deadline = self
            .config
            .limits
            .timeout
            .saturating_add(Duration::from_millis(250));
        let response = tokio::time::timeout(deadline, read_http_response(&mut reader))
            .await
            .map_err(|_| SummaryError::Timeout)??;

        if !(200..300).contains(&response.status) {
            return Err(error_from_http(response.status, &response.body));
        }
        let parsed: ChatCompletionResponse = serde_json::from_slice(&response.body)
            .map_err(|error| SummaryError::Protocol(error.to_string()))?;
        let raw = extract_content_from_response(&parsed)?;
        validate_summary(command, raw, self.config.limits.max_chars)
    }

    async fn ensure_daemon(&self, path: &Path) -> Result<(), SummaryError> {
        if !self.config.autostart {
            return Err(SummaryError::Unavailable(
                "daemon autostart is off".to_owned(),
            ));
        }
        if let Some(parent) = path.parent() {
            crate::socket::ensure_private_dir(parent)?;
        }
        let startup_timeout = self.config.startup_timeout;
        let Ok(lock) = StartupLock::acquire(path) else {
            // Another client is starting the daemon. Wait for it.
            return wait_until_live(path, startup_timeout).await;
        };
        if socket_is_live(path) {
            return Ok(());
        }
        let daemon = daemon_command(self.config.daemon_command.as_deref())?;
        let mut daemon_config = self.config.clone();
        daemon_config.api_key = None;
        let config_json = serde_json::to_string(&daemon_config)
            .map_err(|error| SummaryError::Unavailable(error.to_string()))?;
        let startup_log = path.with_extension("startup.log");
        let stderr = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&startup_log)
            .map_err(|error| SummaryError::Unavailable(error.to_string()))?;
        let mut child = tokio::process::Command::new(&daemon.program)
            .args(&daemon.args)
            .arg("--socket")
            .arg(path)
            .env("KMET_COMMAND_SUMMARY_DAEMON_CONFIG", config_json)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(stderr))
            .spawn()
            .map_err(|error| SummaryError::Unavailable(error.to_string()))?;
        match wait_until_live_with_child(path, startup_timeout, Some(&mut child)).await {
            Ok(()) => {
                let _ = std::fs::remove_file(&startup_log);
                // Reap the child in the background so it does not become a zombie while this process runs.
                tokio::spawn(async move {
                    let _ = child.wait().await;
                });
                drop(lock);
                Ok(())
            }
            Err(error) => {
                if !matches!(child.try_wait(), Ok(Some(_))) {
                    let _ = child.kill().await;
                }
                let detail = std::fs::read_to_string(&startup_log)
                    .ok()
                    .map(|text| {
                        text.lines()
                            .map(str::trim)
                            .filter(|line| !line.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .filter(|text| !text.is_empty());
                let _ = std::fs::remove_file(&startup_log);
                match detail {
                    Some(detail) => Err(SummaryError::Unavailable(format!("{error}: {detail}"))),
                    None => Err(error),
                }
            }
        }
    }
}

async fn wait_until_live(path: &Path, timeout: Duration) -> Result<(), SummaryError> {
    wait_until_live_with_child(path, timeout, None).await
}

async fn wait_until_live_with_child(
    path: &Path,
    timeout: Duration,
    mut child: Option<&mut tokio::process::Child>,
) -> Result<(), SummaryError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if socket_is_live(path) {
            return Ok(());
        }
        if let Some(child_ref) = child.as_deref_mut()
            && let Ok(Some(status)) = child_ref.try_wait()
        {
            return Err(SummaryError::Unavailable(format!(
                "daemon exited before listening ({status})"
            )));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(SummaryError::Unavailable(format!(
                "daemon did not start at {}",
                path.display()
            )));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
