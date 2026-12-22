//! Configuration for command summaries and the shared daemon.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default ONNX model filename inside `model_dir`.
pub const DEFAULT_MODEL_FILE: &str = ENCODER_MODEL_FILE;
/// Default Hugging Face repository for local and daemon command summaries.
pub const DEFAULT_MODEL_REPO: &str = "Mitchins/codet5-small-terminal-describer-ONNX";
/// Default Hugging Face revision for the default command summary model.
pub const DEFAULT_MODEL_REVISION: &str = "main";
/// Default remote ONNX file path inside [`DEFAULT_MODEL_REPO`].
pub const DEFAULT_MODEL_REMOTE_FILE: &str = "int8/encoder_model.onnx";
/// Encoder ONNX filename for encoder-decoder models such as Flan-T5.
pub const ENCODER_MODEL_FILE: &str = "encoder_model.onnx";
/// Decoder ONNX filename for encoder-decoder models such as Flan-T5.
pub const DECODER_MODEL_FILE: &str = "decoder_model.onnx";
/// Default remote decoder path for the default encoder-decoder model.
pub const DEFAULT_DECODER_REMOTE_FILE: &str = "int8/decoder_model.onnx";

/// Hugging Face source and local filenames for a downloadable command summary model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPreset {
    /// Hugging Face repository id (for example `Mitchins/codet5-small-terminal-describer-ONNX`).
    pub repo_id: String,
    /// Hugging Face branch, tag, or commit revision.
    pub revision: String,
    /// Remote ONNX file path inside the repository (for example `int8/encoder_model.onnx`).
    pub remote_model_file: String,
    /// Local ONNX filename saved inside `model_dir`.
    pub model_file: String,
    /// Additional remote and local filename pairs fetched with the model.
    pub extra_files: Vec<(String, String)>,
    /// Also fetch root `tokenizer.json` for decoder-only tokenizers.
    pub fetch_tokenizer_json: bool,
}

impl Default for ModelPreset {
    fn default() -> Self {
        Self {
            repo_id: DEFAULT_MODEL_REPO.to_owned(),
            revision: DEFAULT_MODEL_REVISION.to_owned(),
            remote_model_file: DEFAULT_MODEL_REMOTE_FILE.to_owned(),
            model_file: DEFAULT_MODEL_FILE.to_owned(),
            extra_files: vec![
                (
                    DEFAULT_DECODER_REMOTE_FILE.to_owned(),
                    DECODER_MODEL_FILE.to_owned(),
                ),
                ("vocab.json".to_owned(), "vocab.json".to_owned()),
                ("merges.txt".to_owned(), "merges.txt".to_owned()),
                (
                    "tokenizer_config.json".to_owned(),
                    "tokenizer_config.json".to_owned(),
                ),
            ],
            fetch_tokenizer_json: false,
        }
    }
}

impl ModelPreset {
    /// Legacy preset for one decoder-only ONNX file and a root `tokenizer.json`.
    #[must_use]
    pub fn single_file(
        repo_id: String,
        revision: String,
        remote_model_file: String,
        model_file: String,
    ) -> Self {
        Self {
            repo_id,
            revision,
            remote_model_file,
            model_file,
            extra_files: Vec::new(),
            fetch_tokenizer_json: true,
        }
    }

    /// Remote repository paths and their local target filenames inside `model_dir`.
    #[must_use]
    pub fn files(&self) -> Vec<(&str, &str)> {
        let mut files = Vec::with_capacity(self.extra_files.len() + 3);
        files.push((self.remote_model_file.as_str(), self.model_file.as_str()));
        for (remote, local) in &self.extra_files {
            files.push((remote.as_str(), local.as_str()));
        }
        if self.fetch_tokenizer_json {
            files.push(("tokenizer.json", "tokenizer.json"));
        }
        files.push(("config.json", "config.json"));
        files
    }
}

/// Default model directory under the user cache directory.
#[must_use]
pub fn default_model_dir() -> Option<PathBuf> {
    default_model_dir_from(
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn default_model_dir_from(xdg_cache: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    xdg_cache
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            home.filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        })
        .map(|base| base.join("kmet").join("command-summary-model"))
}

use serde::{Deserialize, Serialize};
use sha2_stub::fingerprint;

use crate::error::SummaryError;
use crate::prompt::PromptTemplate;

/// Inference modes for command summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryMode {
    /// Command summaries are off.
    #[default]
    Disabled,
    /// The Kmet process loads the model and runs inference itself.
    Local,
    /// A shared `kmet summaryd` process owns the model over a Unix socket.
    Daemon,
    /// An external `OpenAI`-compatible HTTP endpoint answers `/v1/chat/completions`.
    Http,
}

/// Decoding and validation limits for one summary request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Limits {
    /// Maximum tokenizer input length.
    pub max_input_tokens: usize,
    /// Maximum generated tokens.
    pub max_new_tokens: usize,
    /// Legacy summary length limit accepted for compatibility; summaries are not rejected by length.
    pub max_chars: usize,
    /// Total deadline for one request.
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_input_tokens: 512,
            max_new_tokens: 24,
            max_chars: 60,
            timeout: Duration::from_secs(2),
        }
    }
}

/// Bounded result cache settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheConfig {
    /// Maximum entries kept in the cache.
    pub max_entries: usize,
    /// Maximum total bytes of keys and summaries kept in the cache.
    pub max_bytes: usize,
    /// Time to live for successful summaries.
    #[serde(with = "humantime_serde")]
    pub ttl: Duration,
    /// Optional short time to live for failed summaries.
    ///
    /// Off by default. Negative entries never outlive a model or daemon change.
    #[serde(with = "humantime_serde::option")]
    pub negative_ttl: Option<Duration>,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_entries: 512,
            max_bytes: 1024 * 1024,
            ttl: Duration::from_hours(1),
            negative_ttl: None,
        }
    }
}

/// Runtime settings shared by local mode, daemon mode, HTTP mode, and the daemon binary.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SummaryConfig {
    /// Enable command summaries.
    pub enabled: bool,
    /// Transport and inference mode.
    pub mode: SummaryMode,
    /// Directory with the ONNX model and `tokenizer.json`.
    pub model_dir: Option<PathBuf>,
    /// Model file name inside `model_dir`.
    pub model_file: String,
    /// Prompt template required by the model (`chatml`, `plain`, or `codet5`).
    pub prompt_template: PromptTemplate,
    /// Decoding and validation limits.
    pub limits: Limits,
    /// Optional ONNX Runtime worker threads. `None` or zero uses one third of available CPUs.
    pub worker_threads: Option<usize>,
    /// Explicit Unix socket path for daemon mode.
    pub socket_path: Option<PathBuf>,
    /// Base URL for an external `OpenAI`-compatible HTTP endpoint (`mode = "http"`).
    pub base_url: Option<String>,
    /// Optional API key sent as `Authorization: Bearer <key>` for HTTP mode.
    pub api_key: Option<String>,
    /// Optional model name sent in `/v1/chat/completions` requests.
    pub model: Option<String>,
    /// Bounded queue and active request limit in the daemon.
    pub queue_capacity: usize,
    /// Daemon idle shutdown. Zero keeps the daemon alive.
    #[serde(with = "humantime_serde")]
    pub idle_shutdown: Duration,
    /// Start the daemon when its socket is absent.
    pub autostart: bool,
    /// Optional daemon command override: program followed by arguments.
    pub daemon_command: Option<Vec<String>>,
    /// Optional path to the ONNX Runtime dynamic library (`libonnxruntime.so`).
    pub onnxruntime_lib: Option<PathBuf>,
    /// Maximum time to wait for a cold daemon start.
    #[serde(with = "humantime_serde")]
    pub startup_timeout: Duration,
    /// Shared result cache settings.
    pub cache: CacheConfig,
}

impl fmt::Debug for SummaryConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SummaryConfig")
            .field("enabled", &self.enabled)
            .field("mode", &self.mode)
            .field("model_dir", &self.model_dir)
            .field("model_file", &self.model_file)
            .field("prompt_template", &self.prompt_template)
            .field("limits", &self.limits)
            .field("worker_threads", &self.worker_threads)
            .field("socket_path", &self.socket_path)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("model", &self.model)
            .field("queue_capacity", &self.queue_capacity)
            .field("idle_shutdown", &self.idle_shutdown)
            .field("autostart", &self.autostart)
            .field("daemon_command", &self.daemon_command)
            .field("onnxruntime_lib", &self.onnxruntime_lib)
            .field("startup_timeout", &self.startup_timeout)
            .field("cache", &self.cache)
            .finish()
    }
}

impl Default for SummaryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: SummaryMode::Disabled,
            model_dir: None,
            model_file: DEFAULT_MODEL_FILE.to_owned(),
            prompt_template: PromptTemplate::default(),
            limits: Limits::default(),
            worker_threads: None,
            socket_path: None,
            base_url: None,
            api_key: None,
            model: None,
            queue_capacity: 8,
            idle_shutdown: Duration::from_secs(300),
            autostart: true,
            daemon_command: None,
            onnxruntime_lib: None,
            startup_timeout: Duration::from_secs(15),
            cache: CacheConfig::default(),
        }
    }
}

impl SummaryConfig {
    /// Effective mode. A disabled feature always uses `SummaryMode::Disabled`.
    #[must_use]
    pub const fn effective_mode(&self) -> SummaryMode {
        if self.enabled {
            self.mode
        } else {
            SummaryMode::Disabled
        }
    }

    /// Resolve the `OpenAI` `/v1/chat/completions` URL from `base_url`.
    pub fn chat_completions_url(&self) -> Result<String, SummaryError> {
        let raw = self
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                SummaryError::Unavailable("base_url is not set for http mode".to_owned())
            })?;
        if !(raw.starts_with("http://") || raw.starts_with("https://")) {
            return Err(SummaryError::Unavailable(format!(
                "base_url must start with http:// or https://: {raw}"
            )));
        }
        let trimmed = raw.trim_end_matches('/');
        if trimmed.ends_with("/chat/completions") {
            Ok(trimmed.to_owned())
        } else if trimmed.ends_with("/v1") {
            Ok(format!("{trimmed}/chat/completions"))
        } else {
            Ok(format!("{trimmed}/v1/chat/completions"))
        }
    }

    /// Model name to send in `OpenAI` `/v1/chat/completions` requests.
    #[must_use]
    pub fn request_model(&self) -> &str {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(self.model_file.as_str())
    }

    /// Check that a local model directory is present when required.
    pub fn require_model_dir(&self) -> Result<&Path, SummaryError> {
        let dir = self
            .model_dir
            .as_deref()
            .ok_or_else(|| SummaryError::Unavailable("model_dir is not set".to_owned()))?;
        if !dir.is_dir() {
            return Err(SummaryError::Unavailable(format!(
                "model directory not found: {}",
                dir.display()
            )));
        }
        let model = dir.join(&self.model_file);
        if !model.is_file() && !is_encoder_decoder_dir(dir) {
            return Err(SummaryError::Unavailable(format!(
                "model file not found: {} (or encoder-decoder files {ENCODER_MODEL_FILE} and {DECODER_MODEL_FILE})",
                model.display()
            )));
        }
        let tokenizer = dir.join("tokenizer.json");
        let fallback_tokenizer =
            dir.join("vocab.json").is_file() && dir.join("merges.txt").is_file();
        if !tokenizer.is_file() && !fallback_tokenizer {
            return Err(SummaryError::Unavailable(format!(
                "tokenizer file not found: {} (or vocab.json and merges.txt)",
                tokenizer.display()
            )));
        }
        Ok(dir)
    }

    /// Stable model identity: model directory content and decoding limits.
    #[must_use]
    pub fn model_identity(&self) -> String {
        let dir = self.model_dir.as_deref();
        let encoder_decoder = dir.is_some_and(is_encoder_decoder_dir);
        let (model_name, model_bytes) = if encoder_decoder {
            let encoder = file_fingerprint(dir.map(|d| d.join(ENCODER_MODEL_FILE)));
            let decoder = file_fingerprint(dir.map(|d| d.join(DECODER_MODEL_FILE)));
            (
                format!("{ENCODER_MODEL_FILE}+{DECODER_MODEL_FILE}"),
                format!("{encoder}+{decoder}"),
            )
        } else {
            (
                self.model_file.clone(),
                file_fingerprint(dir.map(|d| d.join(&self.model_file))),
            )
        };
        let tokenizer_bytes = tokenizer_fingerprint(dir, encoder_decoder);
        format!(
            "model={model_name} size={model_bytes} tokenizer={tokenizer_bytes} prompt={} limits={}/{}/{}",
            self.prompt_template.name(),
            self.limits.max_input_tokens,
            self.limits.max_new_tokens,
            self.limits.max_chars
        )
    }

    /// Effective ONNX Runtime worker thread count for this configuration.
    #[must_use]
    pub fn effective_worker_threads(&self) -> usize {
        self.worker_threads
            .filter(|threads| *threads > 0)
            .unwrap_or_else(default_worker_threads)
    }

    /// Process-wide identity: model, protocol, limits, and cache settings.
    #[must_use]
    pub fn daemon_identity(&self) -> String {
        format!(
            "model={} cache={}/{}/{}/{:?} queue={} timeout={}",
            self.model_identity(),
            self.cache.max_entries,
            self.cache.max_bytes,
            humantime::format_duration(self.cache.ttl),
            self.cache.negative_ttl.map_or_else(
                || "none".to_owned(),
                |ttl| humantime::format_duration(ttl).to_string(),
            ),
            self.queue_capacity,
            humantime::format_duration(self.limits.timeout)
        )
    }

    /// Short hash of the daemon identity for socket names.
    #[must_use]
    pub fn daemon_identity_hash(&self) -> String {
        fingerprint(&self.daemon_identity())
    }
}

/// True when `dir` contains an encoder-decoder ONNX model pair (Flan-T5 style).
#[must_use]
pub fn is_encoder_decoder_dir(dir: &Path) -> bool {
    if !dir.join(ENCODER_MODEL_FILE).is_file() || !dir.join(DECODER_MODEL_FILE).is_file() {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(dir.join("config.json")) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    value
        .get("is_encoder_decoder")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        || value
            .get("model_type")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|kind| kind == "t5")
}

/// Default worker count: one third of available CPU threads, minimum one.
#[must_use]
pub fn default_worker_threads() -> usize {
    worker_threads_from_available(
        std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
    )
}

fn worker_threads_from_available(available: usize) -> usize {
    (available / 3).max(1)
}

fn tokenizer_fingerprint(dir: Option<&Path>, encoder_decoder: bool) -> String {
    let Some(dir) = dir else {
        return "none".to_owned();
    };
    let vocab = dir.join("vocab.json");
    let merges = dir.join("merges.txt");
    let has_roberta_files = vocab.is_file() && merges.is_file();
    if !encoder_decoder || !has_roberta_files {
        let tokenizer = dir.join("tokenizer.json");
        if tokenizer.is_file() {
            return file_fingerprint(Some(tokenizer));
        }
    }
    if has_roberta_files {
        return format!(
            "{}+{}",
            file_fingerprint(Some(vocab)),
            file_fingerprint(Some(merges))
        );
    }
    "missing".to_owned()
}

fn file_fingerprint(path: Option<PathBuf>) -> String {
    let Some(path) = path else {
        return "none".to_owned();
    };
    match std::fs::metadata(&path) {
        Ok(meta) => format!("{}:{}", meta.len(), modified_nanos(&meta)),
        Err(_) => "missing".to_owned(),
    }
}

fn modified_nanos(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

pub mod sha2_stub {
    //! Small deterministic non-cryptographic fingerprint for cache keys and socket names.

    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;

    #[must_use]
    pub fn hash_u64(value: &str) -> u64 {
        let mut hash = FNV_OFFSET_BASIS;
        for byte in value.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        hash
    }

    #[must_use]
    pub fn fingerprint(value: &str) -> String {
        format!("{:016x}", hash_u64(value))
    }
}

pub use sha2_stub::hash_u64;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn worker_threads_default_to_one_third_of_available_cpus() {
        assert_eq!(worker_threads_from_available(12), 4);
        assert_eq!(worker_threads_from_available(6), 2);
        assert_eq!(worker_threads_from_available(3), 1);
        assert_eq!(worker_threads_from_available(2), 1);
        assert_eq!(worker_threads_from_available(0), 1);

        let mut config = SummaryConfig::default();
        assert_eq!(config.worker_threads, None);
        assert_eq!(config.effective_worker_threads(), default_worker_threads());
        config.worker_threads = Some(7);
        assert_eq!(config.effective_worker_threads(), 7);
        config.worker_threads = Some(0);
        assert_eq!(config.effective_worker_threads(), default_worker_threads());
    }

    #[test]
    fn chat_completions_url_normalizes_base_url() {
        let mut config = SummaryConfig::default();
        assert!(config.chat_completions_url().is_err());

        config.base_url = Some("https://api.example.com".to_owned());
        assert_eq!(
            config.chat_completions_url().unwrap(),
            "https://api.example.com/v1/chat/completions"
        );

        config.base_url = Some("https://api.example.com/v1/".to_owned());
        assert_eq!(
            config.chat_completions_url().unwrap(),
            "https://api.example.com/v1/chat/completions"
        );

        config.base_url = Some("http://127.0.0.1:8080/v1/chat/completions".to_owned());
        assert_eq!(
            config.chat_completions_url().unwrap(),
            "http://127.0.0.1:8080/v1/chat/completions"
        );

        config.base_url = Some("ftp://example.com".to_owned());
        assert!(config.chat_completions_url().is_err());
    }

    #[test]
    fn json_config_parses_humantime_durations() {
        let config: SummaryConfig = serde_json::from_str(
            r#"{
                "enabled": true,
                "mode": "local",
                "limits": {"max_input_tokens": 512, "max_new_tokens": 24, "max_chars": 60, "timeout": "250ms"},
                "cache": {"max_entries": 512, "max_bytes": 1048576, "ttl": "1m", "negative_ttl": "30s"},
                "idle_shutdown": "5m",
                "startup_timeout": "2s"
            }"#,
        )
        .unwrap();
        assert_eq!(config.limits.timeout, Duration::from_millis(250));
        assert_eq!(config.cache.ttl, Duration::from_secs(60));
        assert_eq!(config.cache.negative_ttl, Some(Duration::from_secs(30)));
        assert_eq!(config.idle_shutdown, Duration::from_secs(300));
        assert_eq!(config.startup_timeout, Duration::from_secs(2));
        let encoded = serde_json::to_string(&config).unwrap();
        assert!(encoded.contains("\"250ms\""));
        assert!(encoded.contains("\"1m\""));
    }

    #[test]
    fn debug_redacts_api_key() {
        let config = SummaryConfig {
            api_key: Some("sk-secret-value".to_owned()),
            ..SummaryConfig::default()
        };
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("sk-secret-value"));
        assert!(rendered.contains("[REDACTED]"));
    }
    #[test]
    fn default_model_preset_targets_codet5_onnx() {
        let preset = ModelPreset::default();
        assert_eq!(preset.repo_id, DEFAULT_MODEL_REPO);
        assert_eq!(preset.revision, DEFAULT_MODEL_REVISION);
        assert_eq!(preset.remote_model_file, DEFAULT_MODEL_REMOTE_FILE);
        assert_eq!(preset.model_file, DEFAULT_MODEL_FILE);
        assert_eq!(
            preset.files(),
            [
                ("int8/encoder_model.onnx", "encoder_model.onnx"),
                ("int8/decoder_model.onnx", "decoder_model.onnx"),
                ("vocab.json", "vocab.json"),
                ("merges.txt", "merges.txt"),
                ("tokenizer_config.json", "tokenizer_config.json"),
                ("config.json", "config.json"),
            ]
        );
        let single = ModelPreset::single_file(
            "onnx-community/SmolLM2-135M-Instruct-ONNX".to_owned(),
            "main".to_owned(),
            "onnx/model_q4f16.onnx".to_owned(),
            "model_q4f16.onnx".to_owned(),
        );
        assert_eq!(
            single.files(),
            [
                ("onnx/model_q4f16.onnx", "model_q4f16.onnx"),
                ("tokenizer.json", "tokenizer.json"),
                ("config.json", "config.json"),
            ]
        );

        let config = SummaryConfig::default();
        assert_eq!(config.model_file, "encoder_model.onnx");
        assert_eq!(config.prompt_template, PromptTemplate::Codet5);
        assert_eq!(config.limits.max_input_tokens, 512);
    }

    #[test]
    fn encoder_decoder_model_dir_is_detected_and_does_not_need_model_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"model_type":"t5","is_encoder_decoder":true}"#,
        )
        .unwrap();
        assert!(!is_encoder_decoder_dir(dir.path()));
        std::fs::write(dir.path().join(ENCODER_MODEL_FILE), b"encoder").unwrap();
        std::fs::write(dir.path().join(DECODER_MODEL_FILE), b"decoder").unwrap();
        std::fs::write(dir.path().join("tokenizer.json"), b"{}").unwrap();
        assert!(is_encoder_decoder_dir(dir.path()));

        let config = SummaryConfig {
            model_dir: Some(dir.path().to_path_buf()),
            ..SummaryConfig::default()
        };
        assert!(config.require_model_dir().is_ok());
        assert_eq!(
            config.prompt_template,
            crate::prompt::PromptTemplate::Codet5
        );
        let mut plain = config.clone();
        plain.prompt_template = crate::prompt::PromptTemplate::Plain;
        assert_ne!(config.model_identity(), plain.model_identity());
    }

    #[test]
    fn default_model_dir_prefers_xdg_cache_then_home() {
        assert_eq!(
            default_model_dir_from(
                Some(OsStr::new("/tmp/xdg-cache")),
                Some(OsStr::new("/home/u"))
            ),
            Some(PathBuf::from("/tmp/xdg-cache/kmet/command-summary-model"))
        );
        assert_eq!(
            default_model_dir_from(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.cache/kmet/command-summary-model"))
        );
        assert_eq!(default_model_dir_from(None, None), None);
    }
}
