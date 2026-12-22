//! Lazy loader, client-side timing, logging, and fallback path for Bash command summaries.
//!
//! Every failure returns `None` so Kmet falls back to the raw Bash command.
//! A missing model, runtime, tokenizer, or invalid configuration prints one
//! warning per session and disables summaries for the rest of the session.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kmet_command_summary::{
    CacheConfig, CommandSummarizer, Limits, PromptTemplate, SummaryConfig, SummaryError,
    SummaryMode,
};
use tokio::sync::Mutex;

use crate::logging::SessionLogger;
use crate::settings::{CommandSpec, CommandSummarySettings};

const LOG_TARGET: &str = "command_summary";

/// Result of one summary attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SummaryOutput {
    pub summary: String,
    pub duration_ms: u64,
}

/// Status shown by `/info`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct SummaryStatus {
    pub enabled: bool,
    pub mode: String,
    pub model_dir: Option<std::path::PathBuf>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub socket: Option<std::path::PathBuf>,
    pub socket_live: bool,
    pub loaded: bool,
    pub failed: bool,
    pub paused_remaining: Option<Duration>,
    pub min_command_duration: Duration,
    pub slow_inference: Duration,
    pub pause_after_slow: Duration,
}

/// Lazily loaded command summarizer for one Kmet session.
pub(crate) struct CommandSummaryHandle {
    settings: CommandSummarySettings,
    logger: SessionLogger,
    warned: AtomicBool,
    warning: std::sync::Mutex<Option<String>>,
    paused_until: std::sync::Mutex<Option<Instant>>,
    pause_notice_sent: AtomicBool,
    state: Mutex<LoadState>,
}

enum LoadState {
    Unloaded,
    Ready(Arc<CommandSummarizer>),
    Failed,
}

impl CommandSummaryHandle {
    /// Create a handle. No model, socket, or runtime is touched here.
    pub(crate) fn new(settings: CommandSummarySettings) -> Self {
        Self {
            settings,
            logger: SessionLogger::new(),
            warned: AtomicBool::new(false),
            warning: std::sync::Mutex::new(None),
            paused_until: std::sync::Mutex::new(None),
            pause_notice_sent: AtomicBool::new(false),
            state: Mutex::new(LoadState::Unloaded),
        }
    }

    /// Attach the session logger for recording significant command summary events.
    pub(crate) fn with_logger(mut self, logger: SessionLogger) -> Self {
        self.logger = logger;
        self
    }

    /// True when summaries are enabled in the settings.
    pub(crate) fn is_active(&self) -> bool {
        self.settings.is_active()
    }

    /// Settings used by this handle.
    pub(crate) fn settings(&self) -> &CommandSummarySettings {
        &self.settings
    }

    /// Current status for the `/info` popup.
    pub(crate) fn status(&self) -> SummaryStatus {
        let paused_remaining = self
            .paused_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .and_then(|until| {
                let now = Instant::now();
                (until > now).then(|| until.duration_since(now).max(Duration::from_millis(1)))
            });
        let loaded = self
            .state
            .try_lock()
            .is_ok_and(|state| matches!(&*state, LoadState::Ready(_)));
        let failed = self
            .state
            .try_lock()
            .is_ok_and(|state| matches!(&*state, LoadState::Failed));
        let socket = self.socket_path();
        let socket_live = socket.as_deref().is_some_and(command_summary_socket_live);
        SummaryStatus {
            enabled: self.settings.enabled,
            mode: self.settings.mode.clone(),
            model_dir: effective_model_dir(&self.settings),
            base_url: self.settings.base_url.clone(),
            model: self.settings.model.clone(),
            socket,
            socket_live,
            loaded,
            failed,
            paused_remaining,
            min_command_duration: self.settings.min_command_duration,
            slow_inference: self.settings.slow_inference,
            pause_after_slow: self.settings.pause_after_slow,
        }
    }

    fn socket_path(&self) -> Option<std::path::PathBuf> {
        if !self.settings.is_active() {
            return None;
        }
        match self.settings.mode.trim() {
            "daemon" => Some(
                self.settings
                    .socket_path
                    .clone()
                    .unwrap_or_else(kmet_command_summary::socket::default_socket_path),
            ),
            _ => None,
        }
    }

    /// Return a short summary for a Bash command, or `None` on any failure.
    pub(crate) async fn summarize(
        &self,
        command: &str,
        cwd: Option<&Path>,
    ) -> Option<SummaryOutput> {
        if !self.is_active() || command.trim().is_empty() {
            return None;
        }
        if self.is_paused() {
            return None;
        }
        let client = self.client().await?;
        let started = Instant::now();
        let outcome = client.summarize_in(command, cwd).await;
        let elapsed = started.elapsed();
        let duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let summary = match outcome {
            Ok(summary) if !summary.is_empty() => summary,
            Ok(_) => {
                self.logger.warn(
                    LOG_TARGET,
                    format!("Command summary request returned empty output after {duration_ms} ms"),
                );
                return None;
            }
            Err(error) => {
                if matches!(error, SummaryError::Timeout) {
                    self.logger.warn(
                        LOG_TARGET,
                        format!(
                            "Command summary request timed out after {duration_ms} ms: {error}"
                        ),
                    );
                    self.maybe_pause_after_slow_request(elapsed);
                } else {
                    self.logger.error(
                        LOG_TARGET,
                        format!(
                            "Command summary request failed after {duration_ms} ms ({}): {error}",
                            error.code()
                        ),
                    );
                }
                return None;
            }
        };
        self.maybe_pause_after_slow_request(elapsed);
        Some(SummaryOutput {
            summary,
            duration_ms,
        })
    }

    fn is_paused(&self) -> bool {
        let mut guard = self
            .paused_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(until) = *guard else {
            return false;
        };
        if Instant::now() < until {
            return true;
        }
        *guard = None;
        self.pause_notice_sent.store(false, Ordering::SeqCst);
        false
    }

    fn maybe_pause_after_slow_request(&self, elapsed: Duration) {
        let threshold = self.settings.slow_inference;
        if threshold.is_zero() || elapsed <= threshold {
            return;
        }
        let duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let threshold = humantime::format_duration(threshold);
        let pause = self.settings.pause_after_slow;
        if pause.is_zero() {
            self.logger.warn(
                LOG_TARGET,
                format!("Slow command summary request ({duration_ms} ms > {threshold})"),
            );
            return;
        }
        let pause_text = humantime::format_duration(pause);
        self.logger.warn(
            LOG_TARGET,
            format!(
                "Slow command summary request ({duration_ms} ms > {threshold}); pausing summaries for {pause_text}"
            ),
        );
        let until = Instant::now() + pause;
        *self
            .paused_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(until);
        if !self.pause_notice_sent.swap(true, Ordering::SeqCst) {
            let text = format!(
                "Command summaries paused for {pause_text} after slow request ({duration_ms} ms > {threshold})."
            );
            *self
                .warning
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text);
        }
    }

    async fn client(&self) -> Option<Arc<CommandSummarizer>> {
        let mut state = self.state.lock().await;
        match &*state {
            LoadState::Ready(client) => return Some(Arc::clone(client)),
            LoadState::Failed => return None,
            LoadState::Unloaded => {}
        }
        let settings = self.settings.clone();
        let mode = settings.mode.trim().to_owned();
        let loaded = tokio::task::spawn_blocking(move || load_client(&settings)).await;
        match loaded {
            Ok(Ok(Some(client))) => {
                self.logger.info(
                    LOG_TARGET,
                    format!("Loaded command summarizer (mode={mode})"),
                );
                let client = Arc::new(client);
                *state = LoadState::Ready(Arc::clone(&client));
                return Some(client);
            }
            Ok(Ok(None)) => {
                *state = LoadState::Failed;
                return None;
            }
            Ok(Err(error)) => {
                self.logger.error(
                    LOG_TARGET,
                    format!("Failed to load command summarizer (mode={mode}): {error}"),
                );
            }
            Err(error) => {
                self.logger.error(
                    LOG_TARGET,
                    format!("Command summarizer loader panicked (mode={mode}): {error}"),
                );
            }
        }
        *state = LoadState::Failed;
        self.warn_once();
        None
    }

    /// Return and clear the one session warning, if any.
    ///
    /// Callers show the text as `Evt::Info` after the first lazy load, instead
    /// of writing to stderr while the TUI owns the terminal.
    pub(crate) fn take_warning(&self) -> Option<String> {
        self.warning
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    fn warn_once(&self) {
        if !self.warned.swap(true, Ordering::SeqCst) {
            let text = "Command summaries disabled for this session. Check [command_summary] settings (mode, model_dir, base_url, or local-command-summaries feature).".to_owned();
            *self
                .warning
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text);
        }
    }
}

fn load_client(
    settings: &CommandSummarySettings,
) -> Result<Option<CommandSummarizer>, SummaryError> {
    let mode = match settings.mode.trim() {
        "local" => SummaryMode::Local,
        "daemon" => SummaryMode::Daemon,
        "http" => SummaryMode::Http,
        "disabled" | "" => return Ok(None),
        other => {
            return Err(SummaryError::Protocol(format!(
                "unknown command summary mode: {other}"
            )));
        }
    };
    let prompt_template = PromptTemplate::parse(&settings.prompt_template).ok_or_else(|| {
        SummaryError::Protocol(format!(
            "unknown prompt_template: {} (expected chatml, plain, or codet5)",
            settings.prompt_template
        ))
    })?;
    let config = SummaryConfig {
        enabled: settings.enabled,
        mode,
        model_dir: effective_model_dir(settings),
        prompt_template,
        base_url: settings.base_url.clone(),
        api_key: settings
            .api_key
            .as_ref()
            .map(|secret| secret.expose().clone()),
        model: settings.model.clone(),
        limits: Limits {
            max_input_tokens: settings.max_input_tokens,
            max_new_tokens: settings.max_new_tokens,
            max_chars: settings.max_chars,
            timeout: settings.timeout,
        },
        worker_threads: settings.worker_threads,
        socket_path: settings.socket_path.clone(),
        daemon_command: settings
            .daemon_command
            .as_ref()
            .map(parse_daemon_command)
            .transpose()?,
        onnxruntime_lib: settings.onnxruntime_lib.clone(),
        cache: CacheConfig::default(),
        ..SummaryConfig::default()
    };
    let client = CommandSummarizer::load(config)?;
    Ok(Some(client))
}

fn parse_daemon_command(spec: &CommandSpec) -> Result<Vec<String>, SummaryError> {
    match spec {
        CommandSpec::Line(line) => {
            let (program, args) = crate::editor::split_command(line).map_err(|error| {
                SummaryError::Protocol(format!("invalid daemon_command: {error}"))
            })?;
            let mut command = Vec::with_capacity(args.len().saturating_add(1));
            command.push(program);
            command.extend(args);
            Ok(command)
        }
        CommandSpec::Args(args) => {
            if args.first().is_none_or(|program| program.trim().is_empty()) {
                return Err(SummaryError::Protocol(
                    "daemon_command must not be empty".to_owned(),
                ));
            }
            Ok(args.clone())
        }
    }
}

pub(crate) fn effective_model_dir(settings: &CommandSummarySettings) -> Option<std::path::PathBuf> {
    if let Some(dir) = settings.model_dir.clone() {
        return Some(dir);
    }
    match settings.mode.trim() {
        "local" | "daemon" => kmet_command_summary::default_model_dir(),
        _ => None,
    }
}

pub(crate) fn command_summary_socket_live(path: &Path) -> bool {
    kmet_command_summary::socket::socket_is_live(path)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SummarydOptions {
    pub(crate) socket: Option<PathBuf>,
    pub(crate) config: Option<PathBuf>,
    pub(crate) help: bool,
}

#[cfg(feature = "local-command-summaries")]
pub(crate) async fn run_summaryd(options: SummarydOptions) -> anyhow::Result<()> {
    use kmet_command_summary::daemon::{run_daemon, shutdown_channel};
    use kmet_command_summary::engine::OnnxEngine;

    let config_text = match options.config {
        Some(path) => tokio::fs::read_to_string(&path)
            .await
            .map_err(|error| anyhow::anyhow!("read {}: {error}", path.display()))?,
        None => std::env::var("KMET_COMMAND_SUMMARY_DAEMON_CONFIG").map_err(|_| {
            anyhow::anyhow!(
                "missing daemon config; pass --config <path> or set KMET_COMMAND_SUMMARY_DAEMON_CONFIG"
            )
        })?,
    };
    let config: SummaryConfig = serde_json::from_str(&config_text)
        .map_err(|error| anyhow::anyhow!("parse daemon config: {error}"))?;
    let socket_path = options
        .socket
        .or_else(|| config.socket_path.clone())
        .unwrap_or_else(kmet_command_summary::socket::default_socket_path);
    let engine = Arc::new(
        OnnxEngine::load(&config)
            .map_err(|error| anyhow::anyhow!("load summary model: {error}"))?,
    );
    let (sender, receiver) = shutdown_channel();
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|error| anyhow::anyhow!("install terminate handler: {error}"))?;
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = signal.recv() => {}
        }
        let _ = sender.send(true);
    });
    run_daemon(config, socket_path, engine, receiver)
        .await
        .map_err(|error| anyhow::anyhow!("summary daemon failed: {error}"))
}

#[cfg(not(feature = "local-command-summaries"))]
#[allow(clippy::unused_async)]
pub(crate) async fn run_summaryd(_options: SummarydOptions) -> anyhow::Result<()> {
    anyhow::bail!(
        "`kmet summaryd` requires the `local-command-summaries` feature; rebuild kmet with `--features local-command-summaries`"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FetchModelOptions {
    pub(crate) dir: Option<std::path::PathBuf>,
    pub(crate) repo: String,
    pub(crate) revision: String,
    pub(crate) remote_file: String,
    pub(crate) model_file: String,
    pub(crate) quiet: bool,
    pub(crate) help: bool,
}

impl Default for FetchModelOptions {
    fn default() -> Self {
        let preset = kmet_command_summary::ModelPreset::default();
        Self {
            dir: None,
            repo: preset.repo_id,
            revision: preset.revision,
            remote_file: preset.remote_model_file,
            model_file: preset.model_file,
            quiet: false,
            help: false,
        }
    }
}

#[cfg(any(test, feature = "command-summary-fetch"))]
pub(crate) fn resolve_fetch_dir(
    explicit_dir: Option<&Path>,
    configured_dir: Option<&Path>,
) -> anyhow::Result<std::path::PathBuf> {
    if let Some(dir) = explicit_dir {
        return Ok(dir.to_path_buf());
    }
    if let Some(dir) = configured_dir {
        return Ok(dir.to_path_buf());
    }
    kmet_command_summary::default_model_dir().ok_or_else(|| {
        anyhow::anyhow!(
            "Could not determine a default model directory; pass --dir <path> or set XDG_CACHE_HOME/HOME"
        )
    })
}

#[cfg(feature = "command-summary-fetch")]
pub(crate) async fn run_fetch_model(
    options: FetchModelOptions,
    configured_dir: Option<std::path::PathBuf>,
) -> anyhow::Result<()> {
    use std::io::Write as _;

    let target_dir = resolve_fetch_dir(options.dir.as_deref(), configured_dir.as_deref())?;
    let default_preset = kmet_command_summary::ModelPreset::default();
    let custom_single = options.repo != default_preset.repo_id
        || options.remote_file != default_preset.remote_model_file
        || options.model_file != default_preset.model_file;
    let preset = if custom_single {
        kmet_command_summary::ModelPreset::single_file(
            options.repo,
            options.revision,
            options.remote_file,
            options.model_file,
        )
    } else {
        kmet_command_summary::ModelPreset {
            repo_id: options.repo,
            revision: options.revision,
            remote_model_file: options.remote_file,
            model_file: options.model_file,
            ..default_preset
        }
    };
    let show_progress = !options.quiet;
    let preset_for_task = preset.clone();
    let target_for_task = target_dir.clone();
    let result = tokio::task::spawn_blocking(move || {
        kmet_command_summary::fetch::fetch_model(&preset_for_task, &target_for_task, show_progress)
    })
    .await
    .map_err(|error| anyhow::anyhow!("model fetch task failed: {error}"))?
    .map_err(|error| anyhow::anyhow!("failed to fetch command summary model: {error}"))?;

    let mut stdout = std::io::stdout();
    writeln!(
        stdout,
        "Fetched {} ({}) into {}",
        preset.repo_id,
        preset.revision,
        result.target_dir.display()
    )?;
    for file in &result.files {
        writeln!(stdout, "  {}", file.display())?;
    }
    stdout.flush()?;
    Ok(())
}

#[cfg(not(feature = "command-summary-fetch"))]
#[allow(clippy::unused_async)]
pub(crate) async fn run_fetch_model(
    _options: FetchModelOptions,
    _configured_dir: Option<std::path::PathBuf>,
) -> anyhow::Result<()> {
    anyhow::bail!(
        "Command summary model download requires the `command-summary-fetch` feature. Rebuild kmet with `--features command-summary-fetch` (or `--features local-command-summaries`)."
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::logging::read_tail_lines;
    use kmet_command_summary::protocol::{
        chat_completions_response, read_http_request, write_http_json_response,
    };
    use tempfile::TempDir;
    use tokio::io::BufReader;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn disabled_handle_returns_none() {
        let handle = CommandSummaryHandle::new(CommandSummarySettings::default());
        assert!(!handle.is_active());
        assert!(handle.summarize("ls -la", None).await.is_none());
    }

    #[tokio::test]
    async fn enabled_handle_fails_once_logs_and_falls_back() {
        let temp = TempDir::new().unwrap();
        let logger = SessionLogger::new();
        let log_path = logger.bind_path(&temp.path().join("session.log")).unwrap();
        let settings = CommandSummarySettings {
            enabled: true,
            mode: "local".to_owned(),
            model_dir: Some(temp.path().join("missing-model")),
            ..CommandSummarySettings::default()
        };
        let handle = CommandSummaryHandle::new(settings).with_logger(logger);
        assert!(handle.is_active());
        assert!(handle.summarize("ls -la", None).await.is_none());
        assert!(handle.summarize("git status", None).await.is_none());
        assert!(handle.warned.load(Ordering::SeqCst));
        assert!(handle.take_warning().is_some());
        assert!(handle.take_warning().is_none());

        let lines = read_tail_lines(&log_path, 10).unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("ERROR [command_summary] Failed to load"))
        );
    }

    #[tokio::test]
    async fn unknown_mode_falls_back_without_panic() {
        let settings = CommandSummarySettings {
            enabled: true,
            mode: "remote".to_owned(),
            ..CommandSummarySettings::default()
        };
        let handle = CommandSummaryHandle::new(settings);
        assert!(handle.summarize("ls", None).await.is_none());
    }

    #[tokio::test]
    async fn logs_slow_requests_and_errors_from_http_source() {
        let temp = TempDir::new().unwrap();
        let logger = SessionLogger::new();
        let log_path = logger.bind_path(&temp.path().join("session.log")).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Request 1: slow 200 OK (60ms > 20ms threshold)
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let _ = read_http_request(&mut reader).await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(60)).await;
            let resp = chat_completions_response(
                "chatcmpl-1".to_owned(),
                "test-model".to_owned(),
                "Inspect repository status".to_owned(),
            );
            write_http_json_response(&mut write_half, 200, "OK", &resp)
                .await
                .unwrap();

            // Request 2: 500 error
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let _ = read_http_request(&mut reader).await.unwrap().unwrap();
            let err = serde_json::json!({
                "error": { "message": "upstream failure", "type": "server_error" }
            });
            write_http_json_response(&mut write_half, 500, "Internal Server Error", &err)
                .await
                .unwrap();
        });

        let settings = CommandSummarySettings {
            enabled: true,
            mode: "http".to_owned(),
            base_url: Some(format!("http://{addr}")),
            model: Some("test-model".to_owned()),
            timeout: Duration::from_secs(2),
            slow_inference: Duration::from_millis(20),
            pause_after_slow: Duration::ZERO,
            ..CommandSummarySettings::default()
        };
        let handle = CommandSummaryHandle::new(settings).with_logger(logger);

        let first = handle.summarize("git status", None).await.unwrap();
        assert_eq!(first.summary, "Inspect repository status");
        assert!(first.duration_ms >= 50);

        let second = handle.summarize("cargo test", None).await;
        assert!(second.is_none());

        server.await.unwrap();

        let lines = read_tail_lines(&log_path, 20).unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("INFO [command_summary] Loaded command summarizer"))
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("WARN [command_summary] Slow command summary request"))
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("ERROR [command_summary] Command summary request failed"))
        );
    }

    #[test]
    fn effective_model_dir_uses_default_for_local_and_daemon() {
        let daemon = CommandSummarySettings {
            enabled: true,
            mode: "daemon".to_owned(),
            ..CommandSummarySettings::default()
        };
        assert_eq!(
            effective_model_dir(&daemon),
            kmet_command_summary::default_model_dir()
        );

        let http = CommandSummarySettings {
            enabled: true,
            mode: "http".to_owned(),
            ..CommandSummarySettings::default()
        };
        assert_eq!(effective_model_dir(&http), None);

        let explicit = CommandSummarySettings {
            enabled: true,
            mode: "daemon".to_owned(),
            model_dir: Some(std::path::PathBuf::from("/custom/model")),
            ..CommandSummarySettings::default()
        };
        assert_eq!(
            effective_model_dir(&explicit),
            Some(std::path::PathBuf::from("/custom/model"))
        );
    }

    #[test]
    fn parses_daemon_command_from_line_and_args() {
        assert_eq!(
            parse_daemon_command(&CommandSpec::Line(
                "\"/opt/my kmet\" summaryd --config /tmp/c.json".into()
            ))
            .unwrap(),
            vec!["/opt/my kmet", "summaryd", "--config", "/tmp/c.json"]
        );
        assert_eq!(
            parse_daemon_command(&CommandSpec::Args(vec![
                "/usr/bin/kmet".into(),
                "summaryd".into()
            ]))
            .unwrap(),
            vec!["/usr/bin/kmet", "summaryd"]
        );
        assert!(parse_daemon_command(&CommandSpec::Line(String::new())).is_err());
        assert!(parse_daemon_command(&CommandSpec::Args(Vec::new())).is_err());
    }

    #[test]
    fn resolve_fetch_dir_prefers_explicit_then_configured() {
        let explicit = Path::new("/explicit/dir");
        let configured = Path::new("/configured/dir");
        assert_eq!(
            resolve_fetch_dir(Some(explicit), Some(configured)).unwrap(),
            explicit
        );
        assert_eq!(
            resolve_fetch_dir(None, Some(configured)).unwrap(),
            configured
        );
    }
}
