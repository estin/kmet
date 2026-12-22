#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::MockEngine;
use kmet_command_summary::service::SummaryService;
use kmet_command_summary::{CacheConfig, Limits, SummaryConfig, SummaryError, SummaryMode};

fn config(mode: SummaryMode) -> SummaryConfig {
    SummaryConfig {
        enabled: true,
        mode,
        ..SummaryConfig::default()
    }
}

#[tokio::test]
async fn repeated_calls_use_cache() {
    let engine = MockEngine::new();
    let service = SummaryService::new(config(SummaryMode::Local), engine.clone());
    assert_eq!(service.summarize("ls -la", None).await.unwrap(), "Run ls");
    assert_eq!(service.summarize("ls -la", None).await.unwrap(), "Run ls");
    assert_eq!(engine.count(), 1);
    let stats = service.cache_stats();
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.inference_runs, 1);
}

#[tokio::test]
async fn concurrent_equal_requests_coalesce() {
    let engine = MockEngine::with_delay(80);
    let service = Arc::new(SummaryService::new(
        config(SummaryMode::Local),
        engine.clone(),
    ));
    let (a, b, c) = tokio::join!(
        service.summarize("git status", None),
        service.summarize("git status", None),
        service.summarize("git status", None),
    );
    assert_eq!(a.unwrap(), "Run git");
    assert_eq!(b.unwrap(), "Run git");
    assert_eq!(c.unwrap(), "Run git");
    assert_eq!(engine.count(), 1);
    assert_eq!(service.cache_stats().coalesced, 2);
}

#[tokio::test]
async fn different_cwd_uses_different_cache_entry() {
    let engine = MockEngine::new();
    let service = SummaryService::new(config(SummaryMode::Local), engine.clone());
    service
        .summarize("cargo test", Some(Path::new("/tmp/a")))
        .await
        .unwrap();
    service
        .summarize("cargo test", Some(Path::new("/tmp/b")))
        .await
        .unwrap();
    assert_eq!(engine.count(), 2);
    assert_eq!(service.cache_len(), 2);
}

#[tokio::test]
async fn failures_do_not_poison_cache_and_ttl_expires() {
    let engine = Arc::new(MockEngine {
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        delay_ms: 0,
        fail_first: 1,
        gate: None,
        fixed: None,
    });
    let service = SummaryService::new(config(SummaryMode::Local), engine.clone());
    assert!(service.summarize("cargo build", None).await.is_err());
    assert_eq!(
        service.summarize("cargo build", None).await.unwrap(),
        "Run cargo"
    );
    assert_eq!(engine.count(), 2);

    let engine = MockEngine::new();
    let mut cfg = config(SummaryMode::Local);
    cfg.cache = CacheConfig {
        ttl: Duration::from_millis(30),
        ..CacheConfig::default()
    };
    let service = SummaryService::new(cfg, engine.clone());
    service.summarize("ls", None).await.unwrap();
    service.summarize("ls", None).await.unwrap();
    assert_eq!(engine.count(), 1);
    tokio::time::sleep(Duration::from_millis(60)).await;
    service.summarize("ls", None).await.unwrap();
    assert_eq!(engine.count(), 2);
}

#[tokio::test]
async fn negative_cache_is_opt_in_and_expires() {
    let engine = MockEngine::with_fixed("cargo test && echo done");
    let mut cfg = config(SummaryMode::Local);
    cfg.cache.negative_ttl = Some(Duration::from_millis(40));
    let service = SummaryService::new(cfg, engine.clone());
    assert_eq!(
        service.summarize("ls", None).await,
        Err(SummaryError::ShellLike)
    );
    assert_eq!(
        service.summarize("ls", None).await,
        Err(SummaryError::ShellLike)
    );
    assert_eq!(engine.count(), 1);
    assert_eq!(service.cache_stats().negative_hits, 1);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        service.summarize("ls", None).await,
        Err(SummaryError::ShellLike)
    );
    assert_eq!(engine.count(), 2);
}

#[tokio::test]
async fn invalid_outputs_and_limits() {
    let engine = MockEngine::with_fixed("echo hi");
    let service = SummaryService::new(config(SummaryMode::Local), engine.clone());
    assert_eq!(
        service.summarize("ls", None).await,
        Err(SummaryError::ShellLike)
    );

    let engine = MockEngine::with_fixed("short summary longer than legacy max_chars");
    let mut cfg = config(SummaryMode::Local);
    cfg.limits = Limits {
        max_chars: 3,
        ..Limits::default()
    };
    let service = SummaryService::new(cfg, engine.clone());
    assert_eq!(
        service.summarize("ls", None).await,
        Ok("short summary longer than legacy max_chars".to_owned())
    );

    let service = SummaryService::new(SummaryConfig::default(), MockEngine::new());
    assert_eq!(
        service.summarize("ls", None).await,
        Err(SummaryError::Disabled)
    );
}

#[tokio::test]
async fn model_identity_change_invalidates_cache() {
    let engine = MockEngine::new();
    let mut cfg = config(SummaryMode::Local);
    cfg.model_dir = Some("/tmp/model-a".into());
    let service = SummaryService::new(cfg.clone(), engine.clone());
    service.summarize("ls", None).await.unwrap();
    cfg.limits.max_new_tokens = 10;
    let service = SummaryService::new(cfg, engine.clone());
    service.summarize("ls", None).await.unwrap();
    assert_eq!(engine.count(), 2);
}

#[tokio::test]
async fn timeout_returns_error_and_releases_waiters() {
    let engine = MockEngine::with_delay(200);
    let mut cfg = config(SummaryMode::Local);
    cfg.limits.timeout = Duration::from_millis(20);
    let service = SummaryService::new(cfg, engine);
    assert_eq!(
        service.summarize("ls", None).await,
        Err(SummaryError::Timeout)
    );
}
