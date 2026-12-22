//! Configuration for command summaries and the shared daemon.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

/// Default ONNX model filename inside `model_dir`.
pub const DEFAULT_MODEL_FILE: &str = "model_q4f16.onnx";
/// Default Hugging Face repository for local and daemon command summaries.
pub const DEFAULT_MODEL_REPO: &str = "onnx-community/SmolLM2-135M-Instruct-ONNX";
/// Default Hugging Face revision for the default command summary model.
pub const DEFAULT_MODEL_REVISION: &str = "main";
/// Default remote ONNX file path inside [`DEFAULT_MODEL_REPO`].
pub const DEFAULT_MODEL_REMOTE_FILE: &str = "onnx/model_q4f16.onnx";

/// Hugging Face source and local filename for a downloadable command summary model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPreset {
    /// Hugging Face repository id (for example `onnx-community/SmolLM2-135M-Instruct-ONNX`).
    pub repo_id: String,
    /// Hugging Face branch, tag, or commit revision.
    pub revision: String,
    /// Remote ONNX file path inside the repository (for example `onnx/model_q4f16.onnx`).
    pub remote_model_file: String,
    /// Local ONNX filename saved inside `model_dir`.
    pub model_file: String,
}

impl Default for ModelPreset {
    fn default() -> Self {
        Self {
            repo_id: DEFAULT_MODEL_REPO.to_owned(),
            revision: DEFAULT_MODEL_REVISION.to_owned(),
            remote_model_file: DEFAULT_MODEL_REMOTE_FILE.to_owned(),
            model_file: DEFAULT_MODEL_FILE.to_owned(),
        }
    }
}

impl ModelPreset {
    /// Remote repository paths and their local target filenames inside `model_dir`.
    #[must_use]
    pub fn files(&self) -> [(&str, &str); 3] {
        [
            (self.remote_model_file.as_str(), self.model_file.as_str()),
            ("tokenizer.json", "tokenizer.json"),
            ("config.json", "config.json"),
        ]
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

/// Inference modes for command summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryMode {
    /// Command summaries are off.
    #[default]
    Disabled,
    /// The Kmet process loads the model and runs inference itself.
    Local,
    /// A shared `kmet-command-summaryd` process owns the model over a Unix socket.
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
    /// Maximum summary length in characters.
    pub max_chars: usize,
    /// Total deadline for one request in milliseconds.
    pub timeout_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_input_tokens: 256,
            max_new_tokens: 24,
            max_chars: 60,
            timeout_ms: 750,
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
    /// Time to live for successful summaries in milliseconds.
    pub ttl_ms: u64,
    /// Optional short time to live for failed summaries in milliseconds.
    ///
    /// Off by default. Negative entries never outlive a model or daemon change.
    pub negative_ttl_ms: Option<u64>,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_entries: 512,
            max_bytes: 1024 * 1024,
            ttl_ms: 60 * 60 * 1000,
            negative_ttl_ms: None,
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
    /// Decoding and validation limits.
    pub limits: Limits,
    /// ONNX Runtime intra-op threads.
    pub worker_threads: usize,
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
    /// Daemon idle shutdown in seconds. Zero keeps the daemon alive.
    pub idle_shutdown_secs: u64,
    /// Start the daemon when its socket is absent.
    pub autostart: bool,
    /// Maximum time to wait for a cold daemon start in milliseconds.
    pub startup_timeout_ms: u64,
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
            .field("limits", &self.limits)
            .field("worker_threads", &self.worker_threads)
            .field("socket_path", &self.socket_path)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("model", &self.model)
            .field("queue_capacity", &self.queue_capacity)
            .field("idle_shutdown_secs", &self.idle_shutdown_secs)
            .field("autostart", &self.autostart)
            .field("startup_timeout_ms", &self.startup_timeout_ms)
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
            limits: Limits::default(),
            worker_threads: 1,
            socket_path: None,
            base_url: None,
            api_key: None,
            model: None,
            queue_capacity: 8,
            idle_shutdown_secs: 300,
            autostart: true,
            startup_timeout_ms: 15_000,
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
        if !model.is_file() {
            return Err(SummaryError::Unavailable(format!(
                "model file not found: {}",
                model.display()
            )));
        }
        let tokenizer = dir.join("tokenizer.json");
        if !tokenizer.is_file() {
            return Err(SummaryError::Unavailable(format!(
                "tokenizer file not found: {}",
                tokenizer.display()
            )));
        }
        Ok(dir)
    }

    /// Stable model identity: model directory content and decoding limits.
    #[must_use]
    pub fn model_identity(&self) -> String {
        let dir = self.model_dir.as_deref();
        let model_bytes = file_fingerprint(dir.map(|d| d.join(&self.model_file)));
        let tokenizer_bytes = file_fingerprint(dir.map(|d| d.join("tokenizer.json")));
        format!(
            "model={} size={model_bytes} tokenizer={tokenizer_bytes} limits={}/{}/{}",
            self.model_file,
            self.limits.max_input_tokens,
            self.limits.max_new_tokens,
            self.limits.max_chars
        )
    }

    /// Process-wide identity: model, protocol, limits, and cache settings.
    #[must_use]
    pub fn daemon_identity(&self) -> String {
        format!(
            "model={} cache={}/{}/{}/{:?} queue={} timeout={}",
            self.model_identity(),
            self.cache.max_entries,
            self.cache.max_bytes,
            self.cache.ttl_ms,
            self.cache.negative_ttl_ms,
            self.queue_capacity,
            self.limits.timeout_ms
        )
    }

    /// Short hash of the daemon identity for socket names.
    #[must_use]
    pub fn daemon_identity_hash(&self) -> String {
        fingerprint(&self.daemon_identity())
    }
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
    fn default_model_preset_targets_smollm2_onnx() {
        let preset = ModelPreset::default();
        assert_eq!(preset.repo_id, DEFAULT_MODEL_REPO);
        assert_eq!(preset.revision, DEFAULT_MODEL_REVISION);
        assert_eq!(preset.remote_model_file, DEFAULT_MODEL_REMOTE_FILE);
        assert_eq!(preset.model_file, DEFAULT_MODEL_FILE);
        assert_eq!(
            preset.files(),
            [
                ("onnx/model_q4f16.onnx", "model_q4f16.onnx"),
                ("tokenizer.json", "tokenizer.json"),
                ("config.json", "config.json"),
            ]
        );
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
