//! Summarizer service: cache, coalescing, inference, and validation.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::watch;

use crate::cache::{Cache, CacheKey, CacheStats, CacheValue};
use crate::config::{Limits, SummaryConfig, SummaryMode};
use crate::error::SummaryError;
use crate::prompt::validate_summary;

/// One inference request for an engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferenceRequest {
    /// Raw Bash command.
    pub command: String,
    /// Working directory used in the prompt.
    pub cwd: Option<PathBuf>,
    /// Decoding limits.
    pub limits: Limits,
}

/// Blocking inference backend. Implementations own the model or the daemon client.
pub trait Engine: Send + Sync {
    /// Run one inference and return raw model text, not yet validated.
    fn infer(&self, request: &InferenceRequest) -> Result<String, SummaryError>;
}

type Outcome = Result<String, SummaryError>;

/// Shared summarizer service with a bounded cache and request coalescing.
pub struct SummaryService {
    config: SummaryConfig,
    engine: Arc<dyn Engine>,
    cache: Arc<Mutex<Cache>>,
    inflight: Arc<Mutex<HashMap<CacheKey, watch::Sender<Option<Outcome>>>>>,
    model_identity: String,
    started_at: Instant,
}

impl SummaryService {
    /// Build a service around one engine.
    #[must_use]
    pub fn new(config: SummaryConfig, engine: Arc<dyn Engine>) -> Self {
        let cache = Cache::new(config.cache);
        let model_identity = config.model_identity();
        Self {
            config,
            engine,
            cache: Arc::new(Mutex::new(cache)),
            inflight: Arc::new(Mutex::new(HashMap::new())),
            model_identity,
            started_at: Instant::now(),
        }
    }

    /// Configuration for this service.
    #[must_use]
    pub const fn config(&self) -> &SummaryConfig {
        &self.config
    }

    /// Cache statistics.
    #[must_use]
    pub fn cache_stats(&self) -> CacheStats {
        self.lock_cache().stats()
    }

    /// Number of cache entries. Useful for tests and debugging.
    #[must_use]
    pub fn cache_len(&self) -> usize {
        self.lock_cache().len()
    }

    /// Resolve a command to a validated one-line summary.
    pub async fn summarize(
        &self,
        command: &str,
        cwd: Option<&Path>,
    ) -> Result<String, SummaryError> {
        self.summarize_with_guard(command, cwd, ()).await
    }

    /// Resolve a command while moving `admission` into the detached inference
    /// task. The daemon uses this to hold its queue permit until blocking
    /// inference ends, even if the client disconnects or times out.
    pub async fn summarize_with_guard<G: Send + 'static>(
        &self,
        command: &str,
        cwd: Option<&Path>,
        admission: G,
    ) -> Result<String, SummaryError> {
        if self.config.effective_mode() == SummaryMode::Disabled {
            return Err(SummaryError::Disabled);
        }
        if command.trim().is_empty() {
            return Err(SummaryError::EmptyCommand);
        }
        let key = CacheKey::new(command, cwd, &self.model_identity, self.config.limits);
        let now = self.now();
        match self.lookup_or_join(&key, now) {
            Lookup::Hit(value) => match value {
                CacheValue::Summary(summary) => Ok(summary),
                CacheValue::Negative(error) => Err(error),
            },
            Lookup::Wait(mut receiver) => loop {
                if let Some(outcome) = receiver.borrow().clone() {
                    return outcome;
                }
                if receiver.changed().await.is_err() {
                    return Err(SummaryError::Cancelled);
                }
            },
            Lookup::Lead(sender) => self.run_leader(key, command, cwd, sender, admission).await,
        }
    }

    fn lookup_or_join(&self, key: &CacheKey, now: u64) -> Lookup {
        // Lock inflight before cache so cache lookup and inflight registration
        // are atomic with respect to a finishing leader.
        let mut inflight = self.lock_inflight();
        let mut cache = self.lock_cache();
        if let Some(value) = cache.get(key, now) {
            return Lookup::Hit(value);
        }
        if let Some(sender) = inflight.get(key) {
            cache.record_coalesced();
            return Lookup::Wait(sender.subscribe());
        }
        cache.record_inference();
        let (sender, _receiver) = watch::channel(None);
        inflight.insert(key.clone(), sender.clone());
        Lookup::Lead(sender)
    }

    async fn run_leader<G: Send + 'static>(
        &self,
        key: CacheKey,
        command: &str,
        cwd: Option<&Path>,
        sender: watch::Sender<Option<Outcome>>,
        admission: G,
    ) -> Outcome {
        let request = InferenceRequest {
            command: command.to_owned(),
            cwd: cwd.map(Path::to_path_buf),
            limits: self.config.limits,
        };
        let engine = Arc::clone(&self.engine);
        let cache = Arc::clone(&self.cache);
        let inflight = Arc::clone(&self.inflight);
        let timeout = self.config.limits.timeout;
        let max_chars = self.config.limits.max_chars;
        let started_at = self.started_at;
        let task_key = key.clone();
        let task_sender = sender.clone();
        // Run inference in a detached task. If the client that started it
        // disconnects, coalesced waiters still receive the result, and the
        // blocking inference is not abandoned half way.
        tokio::spawn(async move {
            let mut guard = InflightGuard {
                inflight,
                key: task_key,
                sender: task_sender.clone(),
                finished: false,
            };
            let outcome = run_inference(engine, request, timeout, max_chars, admission).await;
            let now = elapsed_ms(started_at);
            {
                let mut cache = cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match &outcome {
                    Ok(summary) => {
                        cache.insert_summary(guard.key.clone(), summary.clone(), now);
                    }
                    Err(error) if is_negative_cacheable(error) => {
                        cache.insert_negative(guard.key.clone(), error.clone(), now);
                    }
                    Err(_) => {}
                }
            }
            let _ = task_sender.send(Some(outcome));
            guard.finished = true;
        });
        let mut receiver = sender.subscribe();
        loop {
            if let Some(outcome) = receiver.borrow().clone() {
                return outcome;
            }
            if receiver.changed().await.is_err() {
                return Err(SummaryError::Cancelled);
            }
        }
    }

    fn now(&self) -> u64 {
        elapsed_ms(self.started_at)
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_inflight(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<CacheKey, watch::Sender<Option<Outcome>>>> {
        self.inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

enum Lookup {
    Hit(CacheValue),
    Wait(watch::Receiver<Option<Outcome>>),
    Lead(watch::Sender<Option<Outcome>>),
}

struct InflightGuard {
    inflight: Arc<Mutex<HashMap<CacheKey, watch::Sender<Option<Outcome>>>>>,
    key: CacheKey,
    sender: watch::Sender<Option<Outcome>>,
    finished: bool,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.sender.send(Some(Err(SummaryError::Cancelled)));
        }
        self.inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key);
    }
}

async fn run_inference<G: Send + 'static>(
    engine: Arc<dyn Engine>,
    request: InferenceRequest,
    timeout: std::time::Duration,
    max_chars: usize,
    admission: G,
) -> Result<String, SummaryError> {
    let task = tokio::task::spawn_blocking(move || {
        let _admission = admission;
        let raw = engine.infer(&request)?;
        validate_summary(&request.command, &raw, max_chars)
    });
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => Err(SummaryError::Inference(error.to_string())),
        Err(_) => Err(SummaryError::Timeout),
    }
}

fn is_negative_cacheable(error: &SummaryError) -> bool {
    matches!(
        error,
        SummaryError::EmptyOutput
            | SummaryError::TooLong { .. }
            | SummaryError::PromptEcho
            | SummaryError::ShellLike
            | SummaryError::Inference(_)
    )
}

fn elapsed_ms(started_at: Instant) -> u64 {
    u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
}
