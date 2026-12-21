//! Shared inference daemon serving `OpenAI` `/v1/chat/completions` over a Unix socket.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

use crate::config::SummaryConfig;
use crate::error::SummaryError;
use crate::protocol::{
    ApiErrorBody, ApiErrorEnvelope, CHAT_COMPLETIONS_PATH, ChatCompletionRequest, HEADER_CWD,
    HEADER_DAEMON_IDENTITY, MODELS_PATH, ModelListResponse, ModelObject, chat_completions_response,
    error_to_http, extract_command_from_request, read_http_request, write_http_json_response,
};
use crate::service::{Engine, SummaryService};
use crate::socket::{DaemonLock, remove_stale_socket};

/// Deadline for reading the incoming HTTP request on a new connection.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Run the daemon until `shutdown` signals true or the idle timeout fires.
///
/// The caller passes the engine and socket path. The daemon owns the model and
/// the shared cache for all connected Kmet processes.
pub async fn run_daemon(
    config: SummaryConfig,
    socket_path: PathBuf,
    engine: Arc<dyn Engine>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), SummaryError> {
    if let Some(parent) = socket_path.parent() {
        crate::socket::ensure_private_dir(parent)?;
    }
    let lock = DaemonLock::acquire(&socket_path)?;
    if crate::socket::socket_is_live(&socket_path) {
        return Err(SummaryError::Handshake(format!(
            "socket {} is already live",
            socket_path.display()
        )));
    }
    remove_stale_socket(&socket_path)?;
    let listener = UnixListener::bind(&socket_path)?;
    crate::socket::restrict_socket(&socket_path)?;
    eprintln!(
        "kmet-command-summaryd: listening on {}",
        socket_path.display()
    );
    let state = Arc::new(DaemonState {
        identity: config.daemon_identity(),
        model_name: config.request_model().to_owned(),
        model_identity: config.model_identity(),
        service: Arc::new(SummaryService::new(config.clone(), engine)),
        permits: Arc::new(Semaphore::new(config.queue_capacity.max(1))),
        started_at: Instant::now(),
        last_activity: AtomicU64::new(0),
        request_counter: AtomicU64::new(0),
    });
    let result = serve(&listener, &state, config.idle_shutdown_secs, &mut shutdown).await;
    drop(listener);
    let _ = std::fs::remove_file(&socket_path);
    drop(lock);
    result
}

struct DaemonState {
    identity: String,
    model_name: String,
    model_identity: String,
    service: Arc<SummaryService>,
    permits: Arc<Semaphore>,
    started_at: Instant,
    last_activity: AtomicU64,
    request_counter: AtomicU64,
}

impl DaemonState {
    fn touch(&self) {
        self.last_activity
            .store(self.elapsed_ms(), Ordering::Relaxed);
    }

    fn idle_for(&self) -> Duration {
        let last = self.last_activity.load(Ordering::Relaxed);
        Duration::from_millis(self.elapsed_ms().saturating_sub(last))
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn next_completion_id(&self) -> String {
        let n = self.request_counter.fetch_add(1, Ordering::Relaxed) + 1;
        format!("chatcmpl-{n}")
    }
}

async fn serve(
    listener: &UnixListener,
    state: &Arc<DaemonState>,
    idle_shutdown_secs: u64,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), SummaryError> {
    let idle = Duration::from_secs(idle_shutdown_secs);
    let mut idle_tick = tokio::time::interval(Duration::from_millis(500));
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        state.touch();
                        let state = Arc::clone(state);
                        connections.spawn(async move {
                            let _ = handle_connection(stream, state.clone()).await;
                            state.touch();
                        });
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {
                state.touch();
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = idle_tick.tick(), if idle_shutdown_secs > 0 => {
                if connections.is_empty() && state.idle_for() >= idle {
                    break;
                }
            }
        }
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn handle_connection(
    stream: UnixStream,
    state: Arc<DaemonState>,
) -> Result<(), SummaryError> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let request =
        match tokio::time::timeout(REQUEST_READ_TIMEOUT, read_http_request(&mut reader)).await {
            Ok(Ok(Some(request))) => request,
            Ok(Ok(None)) | Err(_) => return Ok(()),
            Ok(Err(error)) => {
                let (status, reason, envelope) = error_to_http(&error);
                let _ = write_http_json_response(&mut write_half, status, reason, &envelope).await;
                return Ok(());
            }
        };

    state.touch();

    if request.method == "GET" && request.path == MODELS_PATH {
        let payload = ModelListResponse {
            object: "list".to_owned(),
            data: vec![ModelObject {
                id: state.model_identity.clone(),
                object: "model".to_owned(),
            }],
        };
        let _ = write_http_json_response(&mut write_half, 200, "OK", &payload).await;
        return Ok(());
    }

    if request.path != CHAT_COMPLETIONS_PATH {
        let envelope = ApiErrorEnvelope {
            error: ApiErrorBody {
                message: format!("unknown path: {}", request.path),
                kind: "invalid_request_error".to_owned(),
                code: Some("not_found".to_owned()),
            },
        };
        let _ = write_http_json_response(&mut write_half, 404, "Not Found", &envelope).await;
        return Ok(());
    }

    if request.method != "POST" {
        let envelope = ApiErrorEnvelope {
            error: ApiErrorBody {
                message: format!("method not allowed: {}", request.method),
                kind: "invalid_request_error".to_owned(),
                code: Some("method_not_allowed".to_owned()),
            },
        };
        let _ =
            write_http_json_response(&mut write_half, 405, "Method Not Allowed", &envelope).await;
        return Ok(());
    }

    if let Some(identity) = request.headers.get(HEADER_DAEMON_IDENTITY)
        && identity != &state.identity
    {
        let (status, reason, envelope) =
            error_to_http(&SummaryError::Handshake("identity mismatch".to_owned()));
        let _ = write_http_json_response(&mut write_half, status, reason, &envelope).await;
        return Ok(());
    }

    let completion_request: ChatCompletionRequest = match serde_json::from_slice(&request.body) {
        Ok(parsed) => parsed,
        Err(error) => {
            let (status, reason, envelope) = error_to_http(&SummaryError::Protocol(format!(
                "invalid chat completion request: {error}"
            )));
            let _ = write_http_json_response(&mut write_half, status, reason, &envelope).await;
            return Ok(());
        }
    };

    let command = match extract_command_from_request(&completion_request) {
        Ok(command) => command,
        Err(error) => {
            let (status, reason, envelope) = error_to_http(&error);
            let _ = write_http_json_response(&mut write_half, status, reason, &envelope).await;
            return Ok(());
        }
    };

    let cwd = request
        .headers
        .get(HEADER_CWD)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);

    let Ok(_permit) = Arc::clone(&state.permits).try_acquire_owned() else {
        let (status, reason, envelope) = error_to_http(&SummaryError::Busy);
        let _ = write_http_json_response(&mut write_half, status, reason, &envelope).await;
        return Ok(());
    };

    let request_id = state.next_completion_id();
    let outcome = tokio::select! {
        outcome = state.service.summarize(&command, cwd.as_deref()) => outcome,
        () = wait_for_disconnect(&mut reader) => {
            return Ok(());
        }
    };
    state.touch();
    match &outcome {
        Ok(_) => eprintln!("summary request {request_id}: ok"),
        Err(error) => eprintln!("summary request {request_id}: error {}", error.code()),
    }
    match outcome {
        Ok(summary) => {
            let response = chat_completions_response(request_id, state.model_name.clone(), summary);
            let _ = write_http_json_response(&mut write_half, 200, "OK", &response).await;
        }
        Err(error) => {
            let (status, reason, envelope) = error_to_http(&error);
            let _ = write_http_json_response(&mut write_half, status, reason, &envelope).await;
        }
    }
    Ok(())
}

async fn wait_for_disconnect<R>(reader: &mut R)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

/// Cleanly stop the daemon by sending on the shutdown channel.
#[must_use]
pub fn shutdown_channel() -> (watch::Sender<bool>, watch::Receiver<bool>) {
    watch::channel(false)
}
