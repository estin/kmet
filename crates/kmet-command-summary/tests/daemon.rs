#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::{MockEngine, wait_for_socket};
use kmet_command_summary::client::CommandSummarizer;
use kmet_command_summary::daemon::{run_daemon, shutdown_channel};
use kmet_command_summary::protocol::{
    CHAT_COMPLETIONS_PATH, ChatCompletionResponse, HEADER_DAEMON_IDENTITY, MODELS_PATH,
    ModelListResponse, chat_completions_request, chat_completions_response, read_http_request,
    read_http_response, write_http_json_response, write_http_request,
};
use kmet_command_summary::socket::candidate_socket_paths;
use kmet_command_summary::{Limits, SummaryConfig, SummaryError, SummaryMode};
use tokio::io::BufReader;
use tokio::net::{TcpListener, UnixStream};
use tokio::sync::watch;

fn daemon_config() -> SummaryConfig {
    SummaryConfig {
        enabled: true,
        mode: SummaryMode::Daemon,
        idle_shutdown: Duration::ZERO,
        autostart: false,
        limits: Limits {
            timeout: Duration::from_secs(2),
            ..Limits::default()
        },
        ..SummaryConfig::default()
    }
}

fn client_config(socket: &Path) -> SummaryConfig {
    client_config_from(&daemon_config(), socket)
}

fn client_config_from(config: &SummaryConfig, socket: &Path) -> SummaryConfig {
    SummaryConfig {
        socket_path: Some(socket.to_path_buf()),
        autostart: false,
        ..config.clone()
    }
}

struct RunningDaemon {
    shutdown: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<Result<(), SummaryError>>,
}

async fn start_daemon(
    config: SummaryConfig,
    socket: &Path,
    engine: Arc<MockEngine>,
) -> RunningDaemon {
    let (shutdown, receiver) = shutdown_channel();
    let handle = tokio::spawn(run_daemon(config, socket.to_path_buf(), engine, receiver));
    wait_for_socket(socket).await;
    RunningDaemon { shutdown, handle }
}

impl RunningDaemon {
    async fn stop(self) {
        let _ = self.shutdown.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.handle).await;
    }
}

#[tokio::test]
async fn two_clients_share_one_load_and_one_cache() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("summary.sock");
    let engine = MockEngine::with_delay(40);
    let daemon = start_daemon(daemon_config(), &socket, engine.clone()).await;

    let client_a = Arc::new(CommandSummarizer::load(client_config(&socket)).unwrap());
    let client_b = Arc::new(CommandSummarizer::load(client_config(&socket)).unwrap());
    let (a, b) = tokio::join!(
        client_a.summarize_in("cargo build", Some(Path::new("/tmp"))),
        client_b.summarize_in("cargo build", Some(Path::new("/tmp"))),
    );
    assert_eq!(a.unwrap(), "Run cargo");
    assert_eq!(b.unwrap(), "Run cargo");
    assert_eq!(engine.count(), 1);

    // A sequential call from another client reuses the shared cache.
    let c = client_b
        .summarize_in("cargo build", Some(Path::new("/tmp")))
        .await
        .unwrap();
    assert_eq!(c, "Run cargo");
    assert_eq!(engine.count(), 1);
    daemon.stop().await;
}

#[tokio::test]
async fn concurrent_requests_return_matching_summaries() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("summary.sock");
    let engine = MockEngine::with_delay(60);
    let daemon = start_daemon(daemon_config(), &socket, engine.clone()).await;
    let client = Arc::new(CommandSummarizer::load(client_config(&socket)).unwrap());
    let (a, b) = tokio::join!(
        client.summarize_in("git status", None),
        client.summarize_in("cargo test", None),
    );
    assert_eq!(a.unwrap(), "Run git");
    assert_eq!(b.unwrap(), "Run cargo");
    assert_eq!(engine.count(), 2);
    daemon.stop().await;
}

#[tokio::test]
async fn raw_openai_client_works_over_unix_socket() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("summary.sock");
    let engine = MockEngine::new();
    let daemon = start_daemon(daemon_config(), &socket, engine.clone()).await;

    // GET /v1/models
    let stream = UnixStream::connect(&socket).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    write_http_request(&mut write_half, "GET", MODELS_PATH, &[], &[])
        .await
        .unwrap();
    let resp = read_http_response(&mut reader).await.unwrap();
    assert_eq!(resp.status, 200);
    let models: ModelListResponse = serde_json::from_slice(&resp.body).unwrap();
    assert_eq!(models.object, "list");
    assert_eq!(models.data.len(), 1);

    // POST /v1/chat/completions without Kmet-specific headers
    let stream = UnixStream::connect(&socket).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let req = chat_completions_request("any-model", "git diff", 24);
    let body = serde_json::to_vec(&req).unwrap();
    write_http_request(
        &mut write_half,
        "POST",
        CHAT_COMPLETIONS_PATH,
        &[("Content-Type", "application/json")],
        &body,
    )
    .await
    .unwrap();
    let resp = read_http_response(&mut reader).await.unwrap();
    assert_eq!(resp.status, 200);
    assert!(!resp.headers.contains_key("x-kmet-inference-ms"));
    let parsed: ChatCompletionResponse = serde_json::from_slice(&resp.body).unwrap();
    assert_eq!(
        parsed.choices[0].message.content.as_deref(),
        Some("Run git")
    );
    daemon.stop().await;
}

#[tokio::test]
async fn mismatched_identity_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("summary.sock");
    let engine = MockEngine::new();
    let daemon = start_daemon(daemon_config(), &socket, engine.clone()).await;

    let mut other = client_config(&socket);
    other.limits.max_chars = 12;
    let client = CommandSummarizer::load(other).unwrap();
    let result = client.summarize_in("ls -la", None).await;
    assert!(matches!(
        result,
        Err(SummaryError::Unavailable(_) | SummaryError::Io(_))
    ));
    assert_eq!(engine.count(), 0);
    daemon.stop().await;
}

#[tokio::test]
async fn different_identity_uses_suffixed_socket() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("summary.sock");
    let engine_a = MockEngine::with_fixed("Run cargo");
    let daemon_a = start_daemon(daemon_config(), &base, engine_a.clone()).await;

    let mut config_b = daemon_config();
    config_b.limits.max_chars = 12;
    let candidates = candidate_socket_paths(&base, &config_b.daemon_identity_hash());
    assert_eq!(candidates.len(), 2);
    let socket_b = candidates[1].clone();
    let engine_b = MockEngine::with_fixed("Run git");
    let daemon_b = start_daemon(config_b.clone(), &socket_b, engine_b.clone()).await;

    let client_b = CommandSummarizer::load(SummaryConfig {
        socket_path: Some(base.clone()),
        autostart: false,
        ..config_b
    })
    .unwrap();
    assert_eq!(
        client_b.summarize_in("git log", None).await.unwrap(),
        "Run git"
    );
    assert_eq!(engine_a.count(), 0);
    assert_eq!(engine_b.count(), 1);

    let client_a = CommandSummarizer::load(client_config(&base)).unwrap();
    assert_eq!(
        client_a.summarize_in("cargo build", None).await.unwrap(),
        "Run cargo"
    );
    assert_eq!(engine_a.count(), 1);
    daemon_a.stop().await;
    daemon_b.stop().await;
}

#[tokio::test]
async fn full_queue_returns_busy_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("summary.sock");
    let engine = MockEngine::with_gate();
    let gate = engine.gate.clone().unwrap();
    let mut config = daemon_config();
    config.queue_capacity = 1;
    config.limits.timeout = Duration::from_secs(5);
    let client_cfg = client_config_from(&config, &socket);
    let daemon = start_daemon(config, &socket, engine.clone()).await;

    let first = {
        let cfg = client_cfg.clone();
        tokio::spawn(async move {
            let client = CommandSummarizer::load(cfg).unwrap();
            client.summarize_in("cargo build", None).await
        })
    };
    for _ in 0..200 {
        if engine.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let second = CommandSummarizer::load(client_cfg).unwrap();
    let result = second.summarize_in("git status", None).await;
    assert_eq!(result, Err(SummaryError::Busy));
    gate.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(first.await.unwrap().unwrap(), "Run cargo");
    daemon.stop().await;
}

#[tokio::test]
async fn client_disconnect_cancels_request() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("summary.sock");
    let engine = MockEngine::with_gate();
    let gate = engine.gate.clone().unwrap();
    let mut config = daemon_config();
    config.limits.timeout = Duration::from_secs(5);
    let client_cfg = client_config_from(&config, &socket);
    let daemon = start_daemon(config.clone(), &socket, engine.clone()).await;

    let stream = UnixStream::connect(&socket).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let req = chat_completions_request("model", "cargo build", config.limits.max_new_tokens);
    let body = serde_json::to_vec(&req).unwrap();
    write_http_request(
        &mut write_half,
        "POST",
        CHAT_COMPLETIONS_PATH,
        &[
            ("Content-Type", "application/json"),
            (HEADER_DAEMON_IDENTITY, &config.daemon_identity()),
        ],
        &body,
    )
    .await
    .unwrap();
    for _ in 0..200 {
        if engine.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(read_half);
    drop(write_half);
    tokio::time::sleep(Duration::from_millis(50)).await;
    gate.store(true, std::sync::atomic::Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = CommandSummarizer::load(client_cfg).unwrap();
    assert_eq!(
        client.summarize_in("git status", None).await.unwrap(),
        "Run git"
    );
    daemon.stop().await;
}

#[tokio::test]
async fn disconnected_client_keeps_queue_slot_until_inference_ends() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("summary.sock");
    let engine = MockEngine::with_gate();
    let gate = engine.gate.clone().unwrap();
    let mut config = daemon_config();
    config.queue_capacity = 1;
    config.limits.timeout = Duration::from_secs(5);
    let client_cfg = client_config_from(&config, &socket);
    let daemon = start_daemon(config, &socket, engine.clone()).await;

    let stream = UnixStream::connect(&socket).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let reader = BufReader::new(read_half);
    let req = chat_completions_request("model", "cargo build", 24);
    let body = serde_json::to_vec(&req).unwrap();
    write_http_request(
        &mut write_half,
        "POST",
        CHAT_COMPLETIONS_PATH,
        &[("Content-Type", "application/json")],
        &body,
    )
    .await
    .unwrap();
    for _ in 0..200 {
        if engine.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(reader);
    drop(write_half);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = CommandSummarizer::load(client_cfg.clone()).unwrap();
    assert_eq!(
        client.summarize_in("git status", None).await,
        Err(SummaryError::Busy)
    );
    gate.store(true, std::sync::atomic::Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        client.summarize_in("git status", None).await.unwrap(),
        "Run git"
    );
    daemon.stop().await;
}

#[tokio::test]
async fn leader_disconnect_keeps_coalesced_waiter_alive() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("summary.sock");
    let engine = MockEngine::with_gate();
    let gate = engine.gate.clone().unwrap();
    let mut config = daemon_config();
    config.limits.timeout = Duration::from_secs(5);
    let client_cfg = client_config_from(&config, &socket);
    let daemon = start_daemon(config.clone(), &socket, engine.clone()).await;

    let stream = UnixStream::connect(&socket).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let req = chat_completions_request("model", "cargo build", config.limits.max_new_tokens);
    let body = serde_json::to_vec(&req).unwrap();
    write_http_request(
        &mut write_half,
        "POST",
        CHAT_COMPLETIONS_PATH,
        &[
            ("Content-Type", "application/json"),
            (HEADER_DAEMON_IDENTITY, &config.daemon_identity()),
        ],
        &body,
    )
    .await
    .unwrap();
    for _ in 0..200 {
        if engine.count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let waiter = CommandSummarizer::load(client_cfg).unwrap();
    let waiter_task = tokio::spawn(async move { waiter.summarize_in("cargo build", None).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(read_half);
    drop(write_half);
    tokio::time::sleep(Duration::from_millis(50)).await;
    gate.store(true, std::sync::atomic::Ordering::SeqCst);
    let result = tokio::time::timeout(Duration::from_secs(3), waiter_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.unwrap(), "Run cargo");
    assert_eq!(engine.count(), 1);
    daemon.stop().await;
}

#[tokio::test]
async fn stale_socket_and_lock_are_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("summary.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    drop(listener);
    assert!(socket.exists());
    std::fs::write(socket.with_extension("lock"), "999999").unwrap();

    let engine = MockEngine::new();
    let daemon = start_daemon(daemon_config(), &socket, engine.clone()).await;
    let client = CommandSummarizer::load(client_config(&socket)).unwrap();
    assert_eq!(client.summarize_in("ls", None).await.unwrap(), "Run ls");
    daemon.stop().await;
    assert!(!socket.exists());
}

#[tokio::test]
async fn second_daemon_on_same_socket_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("summary.sock");
    let daemon = start_daemon(daemon_config(), &socket, MockEngine::new()).await;
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let (shutdown, receiver) = shutdown_channel();
    let result = run_daemon(daemon_config(), socket.clone(), MockEngine::new(), receiver).await;
    assert!(matches!(result, Err(SummaryError::Handshake(_))));
    let _ = shutdown.send(true);
    daemon.stop().await;
}

#[tokio::test]
async fn idle_daemon_shuts_down_and_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("summary.sock");
    let mut config = daemon_config();
    config.idle_shutdown = Duration::from_secs(1);
    let (shutdown, receiver) = shutdown_channel();
    let handle = tokio::spawn(run_daemon(
        config,
        socket.clone(),
        MockEngine::new(),
        receiver,
    ));
    wait_for_socket(&socket).await;
    let result = tokio::time::timeout(Duration::from_secs(4), handle)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_ok());
    assert!(!socket.exists());
    let _ = shutdown.send(true);
}

#[tokio::test]
async fn unknown_path_and_invalid_json_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("summary.sock");
    let daemon = start_daemon(daemon_config(), &socket, MockEngine::new()).await;

    let stream = UnixStream::connect(&socket).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    write_http_request(&mut write_half, "POST", "/v1/unknown", &[], b"{}")
        .await
        .unwrap();
    let resp = read_http_response(&mut reader).await.unwrap();
    assert_eq!(resp.status, 404);

    let stream = UnixStream::connect(&socket).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    write_http_request(
        &mut write_half,
        "POST",
        CHAT_COMPLETIONS_PATH,
        &[("Content-Type", "application/json")],
        b"not json",
    )
    .await
    .unwrap();
    let resp = read_http_response(&mut reader).await.unwrap();
    assert_eq!(resp.status, 400);
    daemon.stop().await;
}

#[tokio::test]
async fn external_http_endpoint_sends_openai_request_with_bearer_key() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let req = read_http_request(&mut reader).await.unwrap().unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, CHAT_COMPLETIONS_PATH);
        assert_eq!(
            req.headers.get("authorization").map(String::as_str),
            Some("Bearer test-secret-key")
        );
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body["model"], "gpt-4o-mini");
        assert_eq!(body["stream"], false);
        let resp = chat_completions_response(
            "chatcmpl-ext".to_owned(),
            "gpt-4o-mini".to_owned(),
            "Inspect repository status".to_owned(),
        );
        write_http_json_response(&mut write_half, 200, "OK", &resp)
            .await
            .unwrap();
    });

    let config = SummaryConfig {
        enabled: true,
        mode: SummaryMode::Http,
        base_url: Some(format!("http://{addr}")),
        api_key: Some("test-secret-key".to_owned()),
        model: Some("gpt-4o-mini".to_owned()),
        limits: Limits {
            timeout: Duration::from_secs(2),
            ..Limits::default()
        },
        ..SummaryConfig::default()
    };
    let summarizer = CommandSummarizer::load(config).unwrap();
    let summary = summarizer.summarize_in("git status", None).await.unwrap();
    assert_eq!(summary, "Inspect repository status");
    server.await.unwrap();
}

#[tokio::test]
async fn external_http_endpoint_maps_errors_and_timeouts() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // First request: 429 rate limit
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let _ = read_http_request(&mut reader).await.unwrap().unwrap();
        let err = serde_json::json!({
            "error": { "message": "rate limited", "type": "rate_limit_error" }
        });
        write_http_json_response(&mut write_half, 429, "Too Many Requests", &err)
            .await
            .unwrap();

        // Second request: slow response triggers client timeout
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, _write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let _ = read_http_request(&mut reader).await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
    });

    let config = SummaryConfig {
        enabled: true,
        mode: SummaryMode::Http,
        base_url: Some(format!("http://{addr}/v1")),
        limits: Limits {
            timeout: Duration::from_millis(150),
            ..Limits::default()
        },
        ..SummaryConfig::default()
    };
    let summarizer = CommandSummarizer::load(config).unwrap();
    assert_eq!(
        summarizer.summarize_in("git status", None).await,
        Err(SummaryError::Busy)
    );
    assert_eq!(
        summarizer.summarize_in("cargo test", None).await,
        Err(SummaryError::Timeout)
    );
    server.await.unwrap();
}

#[tokio::test]
async fn disabled_mode_never_touches_engine() {
    let engine = MockEngine::new();
    let config = SummaryConfig::default();
    let summarizer = CommandSummarizer::load(config).unwrap();
    assert!(summarizer.is_disabled());
    assert_eq!(
        summarizer.summarize_in("ls", None).await,
        Err(SummaryError::Disabled)
    );
    assert_eq!(engine.count(), 0);
}

#[tokio::test]
async fn socket_paths_include_identity_variant() {
    let base = PathBuf::from("/run/user/1000/kmet/command-summary.sock");
    let paths = candidate_socket_paths(&base, "abcdef1234567890");
    assert_eq!(paths[0], base);
    assert_eq!(paths.len(), 2);
    assert!(paths[1].to_string_lossy().ends_with("-abcdef123456.sock"));
}
