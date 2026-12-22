//! Bounded result cache with TTL and LRU eviction.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{CacheConfig, Limits};
use crate::error::SummaryError;
use crate::prompt::PROMPT_TEMPLATE_VERSION;

/// Cache key format version. Bump it on any key layout change.
pub const CACHE_KEY_VERSION: u32 = 1;

/// Key for one cached summary. It contains every input that can change the label.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CacheKey {
    /// Key format version.
    pub version: u32,
    /// Exact command text.
    pub command: String,
    /// Working directory that was part of the prompt.
    pub cwd: Option<String>,
    /// Model and tokenizer identity.
    pub model_identity: String,
    /// Prompt template version.
    pub prompt_version: String,
    /// Decoding and validation limits.
    pub limits: Limits,
}

impl CacheKey {
    /// Build a key for one command and working directory.
    #[must_use]
    pub fn new(command: &str, cwd: Option<&Path>, model_identity: &str, limits: Limits) -> Self {
        Self {
            version: CACHE_KEY_VERSION,
            command: command.to_owned(),
            cwd: cwd.map(|path| path.display().to_string()),
            model_identity: model_identity.to_owned(),
            prompt_version: PROMPT_TEMPLATE_VERSION.to_owned(),
            limits,
        }
    }

    fn size_bytes(&self) -> usize {
        self.command.len()
            + self.cwd.as_ref().map_or(0, String::len)
            + self.model_identity.len()
            + self.prompt_version.len()
            + 64
    }
}

/// Cached outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheValue {
    /// A validated summary.
    Summary(String),
    /// A short-lived failed result.
    Negative(SummaryError),
}

#[derive(Debug, Clone)]
struct Entry {
    value: CacheValue,
    expires_at_ms: u64,
    last_access: u64,
    size: usize,
}

/// Cache counters for debugging and benchmarks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheStats {
    /// Successful lookups.
    pub hits: u64,
    /// Failed lookups.
    pub misses: u64,
    /// Requests that joined an in-flight inference.
    pub coalesced: u64,
    /// Entries removed to stay within limits.
    pub evictions: u64,
    /// Entries removed after their TTL.
    pub expirations: u64,
    /// Summary inferences started after a miss.
    pub inference_runs: u64,
    /// Lookups that returned a negative entry.
    pub negative_hits: u64,
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Bounded cache with entry and byte limits.
#[derive(Debug)]
pub struct Cache {
    config: CacheConfig,
    entries: HashMap<CacheKey, Entry>,
    bytes: usize,
    clock: u64,
    stats: CacheStats,
}

impl Cache {
    /// Create a cache with the given limits. Zero limits are raised to one.
    #[must_use]
    pub fn new(config: CacheConfig) -> Self {
        let config = CacheConfig {
            max_entries: config.max_entries.max(1),
            max_bytes: config.max_bytes.max(1),
            ..config
        };
        Self {
            config,
            entries: HashMap::new(),
            bytes: 0,
            clock: 0,
            stats: CacheStats::default(),
        }
    }

    /// Look up one key. Expired entries are removed during lookup.
    pub fn get(&mut self, key: &CacheKey, now_ms: u64) -> Option<CacheValue> {
        let Some(entry) = self.entries.get(key) else {
            self.stats.misses += 1;
            return None;
        };
        if now_ms >= entry.expires_at_ms {
            let removed = self.entries.remove(key).map(|entry| entry.size);
            if let Some(size) = removed {
                self.bytes = self.bytes.saturating_sub(size);
            }
            self.stats.expirations += 1;
            self.stats.misses += 1;
            return None;
        }
        self.clock += 1;
        let value = entry.value.clone();
        if let Some(entry) = self.entries.get_mut(key) {
            entry.last_access = self.clock;
        }
        match &value {
            CacheValue::Summary(_) => self.stats.hits += 1,
            CacheValue::Negative(_) => {
                self.stats.hits += 1;
                self.stats.negative_hits += 1;
            }
        }
        Some(value)
    }

    /// Store a validated summary.
    pub fn insert_summary(&mut self, key: CacheKey, summary: String, now_ms: u64) {
        let ttl = duration_ms(self.config.ttl);
        self.insert(key, CacheValue::Summary(summary), ttl, now_ms);
    }

    /// Store a short-lived failure when a negative TTL is configured.
    pub fn insert_negative(&mut self, key: CacheKey, error: SummaryError, now_ms: u64) {
        if let Some(ttl) = self.config.negative_ttl
            && !ttl.is_zero()
        {
            self.insert(key, CacheValue::Negative(error), duration_ms(ttl), now_ms);
        }
    }

    fn insert(&mut self, key: CacheKey, value: CacheValue, ttl_ms: u64, now_ms: u64) {
        if ttl_ms == 0 {
            return;
        }
        self.clock += 1;
        let size = key.size_bytes() + value_size(&value);
        if size > self.config.max_bytes {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.size);
        }
        self.entries.insert(
            key,
            Entry {
                value,
                expires_at_ms: now_ms.saturating_add(ttl_ms),
                last_access: self.clock,
                size,
            },
        );
        self.bytes += size;
        self.purge_expired_bounded(now_ms, 32);
        self.evict_over_limits();
    }

    fn evict_over_limits(&mut self) {
        while self.entries.len() > self.config.max_entries || self.bytes > self.config.max_bytes {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_access)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(entry) = self.entries.remove(&victim) {
                self.bytes = self.bytes.saturating_sub(entry.size);
                self.stats.evictions += 1;
            }
        }
    }

    fn purge_expired_bounded(&mut self, now_ms: u64, limit: usize) {
        let expired: Vec<CacheKey> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.expires_at_ms <= now_ms)
            .take(limit)
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            if let Some(entry) = self.entries.remove(&key) {
                self.bytes = self.bytes.saturating_sub(entry.size);
                self.stats.expirations += 1;
            }
        }
    }

    /// Remove all entries.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    /// Current entry count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when the cache holds no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Current approximate byte use.
    #[must_use]
    pub const fn bytes(&self) -> usize {
        self.bytes
    }

    /// Snapshot of cache statistics.
    #[must_use]
    pub fn stats(&self) -> CacheStats {
        self.stats.clone()
    }

    /// Record a coalesced request.
    pub fn record_coalesced(&mut self) {
        self.stats.coalesced += 1;
    }

    /// Record one inference run.
    pub fn record_inference(&mut self) {
        self.stats.inference_runs += 1;
    }
}

fn value_size(value: &CacheValue) -> usize {
    match value {
        CacheValue::Summary(summary) => summary.len(),
        CacheValue::Negative(error) => error.to_string().len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(command: &str, cwd: &str) -> CacheKey {
        CacheKey::new(command, Some(Path::new(cwd)), "model-a", Limits::default())
    }

    #[test]
    fn hit_and_ttl_expiration() {
        let mut cache = Cache::new(CacheConfig {
            ttl: Duration::from_millis(100),
            ..CacheConfig::default()
        });
        let k = key("ls", "/tmp");
        cache.insert_summary(k.clone(), "List files".to_owned(), 0);
        assert_eq!(
            cache.get(&k, 50),
            Some(CacheValue::Summary("List files".to_owned()))
        );
        assert_eq!(cache.get(&k, 100), None);
        assert_eq!(cache.stats().expirations, 1);
    }

    #[test]
    fn lru_eviction_and_bytes_limit() {
        let mut cache = Cache::new(CacheConfig {
            max_entries: 2,
            max_bytes: 1024,
            ..CacheConfig::default()
        });
        let a = key("a", "/tmp");
        let b = key("b", "/tmp");
        let c = key("c", "/tmp");
        cache.insert_summary(a.clone(), "One".to_owned(), 0);
        cache.insert_summary(b.clone(), "Two".to_owned(), 0);
        assert!(cache.get(&a, 1).is_some());
        cache.insert_summary(c.clone(), "Three".to_owned(), 2);
        assert!(cache.get(&b, 3).is_none());
        assert!(cache.get(&a, 3).is_some());
        assert!(cache.get(&c, 3).is_some());
        assert_eq!(cache.stats().evictions, 1);

        let mut small = Cache::new(CacheConfig {
            max_entries: 100,
            max_bytes: 200,
            ..CacheConfig::default()
        });
        for i in 0..10 {
            small.insert_summary(key(&format!("cmd {i}"), "/tmp"), "Summary".to_owned(), 0);
        }
        assert!(small.bytes() <= 200);
        assert!(small.len() < 10);
    }

    #[test]
    fn cwd_and_model_change_the_key() {
        let mut cache = Cache::new(CacheConfig::default());
        let a = key("ls", "/a");
        let b = key("ls", "/b");
        let c = CacheKey::new("ls", Some(Path::new("/a")), "model-b", Limits::default());
        cache.insert_summary(a.clone(), "List a".to_owned(), 0);
        assert!(cache.get(&b, 0).is_none());
        assert!(cache.get(&c, 0).is_none());
        assert!(cache.get(&a, 0).is_some());
    }

    #[test]
    fn negative_entries_are_optional() {
        let mut cache = Cache::new(CacheConfig::default());
        let k = key("ls", "/tmp");
        cache.insert_negative(k.clone(), SummaryError::Inference("bad".to_owned()), 0);
        assert!(cache.get(&k, 0).is_none());

        let mut cache = Cache::new(CacheConfig {
            negative_ttl: Some(Duration::from_millis(10)),
            ..CacheConfig::default()
        });
        cache.insert_negative(k.clone(), SummaryError::Inference("bad".to_owned()), 0);
        assert_eq!(
            cache.get(&k, 5),
            Some(CacheValue::Negative(SummaryError::Inference(
                "bad".to_owned()
            )))
        );
        assert_eq!(cache.get(&k, 11), None);
    }
}
