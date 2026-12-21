//! Shared daemon process for local command summaries.

use std::path::PathBuf;
use std::sync::Arc;

use kmet_command_summary::daemon::{run_daemon, shutdown_channel};
use kmet_command_summary::engine::OnnxEngine;
use kmet_command_summary::{SummaryConfig, SummaryError};

fn main() -> Result<(), SummaryError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| SummaryError::Io(error.to_string()))?;
    runtime.block_on(async_main())
}

async fn async_main() -> Result<(), SummaryError> {
    let mut socket: Option<PathBuf> = None;
    let mut config_text: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                let path = args
                    .next()
                    .ok_or_else(|| SummaryError::Protocol("--socket needs a path".to_owned()))?;
                socket = Some(PathBuf::from(path));
            }
            "--config" => {
                let path = args
                    .next()
                    .ok_or_else(|| SummaryError::Protocol("--config needs a path".to_owned()))?;
                config_text = Some(tokio::fs::read_to_string(path).await?);
            }
            other => {
                return Err(SummaryError::Protocol(format!("unknown argument: {other}")));
            }
        }
    }
    let config_text = match config_text {
        Some(text) => text,
        None => std::env::var("KMET_COMMAND_SUMMARY_DAEMON_CONFIG")
            .map_err(|_| SummaryError::Protocol("missing daemon config".to_owned()))?,
    };
    let config: SummaryConfig = serde_json::from_str(&config_text)
        .map_err(|error| SummaryError::Protocol(error.to_string()))?;
    let socket_path = socket
        .or_else(|| config.socket_path.clone())
        .unwrap_or_else(kmet_command_summary::socket::default_socket_path);
    let engine = Arc::new(OnnxEngine::load(&config)?);
    let (sender, receiver) = shutdown_channel();
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|error| SummaryError::Io(error.to_string()))?;
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = signal.recv() => {}
        }
        let _ = sender.send(true);
    });
    run_daemon(config, socket_path, engine, receiver).await
}
