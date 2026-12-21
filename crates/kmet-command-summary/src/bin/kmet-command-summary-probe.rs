//! Small client to check a running command summary daemon.

use std::path::PathBuf;
use std::time::Instant;

use kmet_command_summary::client::CommandSummarizer;
use kmet_command_summary::{SummaryConfig, SummaryError};

#[tokio::main]
async fn main() -> Result<(), SummaryError> {
    let mut config_path: Option<PathBuf> = None;
    let mut command = "git status".to_owned();
    let mut cwd: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                let path = args
                    .next()
                    .ok_or_else(|| SummaryError::Protocol("--config needs a path".to_owned()))?;
                config_path = Some(PathBuf::from(path));
            }
            "--command" => {
                command = args
                    .next()
                    .ok_or_else(|| SummaryError::Protocol("--command needs text".to_owned()))?;
            }
            "--cwd" => {
                let path = args
                    .next()
                    .ok_or_else(|| SummaryError::Protocol("--cwd needs a path".to_owned()))?;
                cwd = Some(PathBuf::from(path));
            }
            other => {
                return Err(SummaryError::Protocol(format!("unknown argument: {other}")));
            }
        }
    }
    let text = match config_path {
        Some(path) => std::fs::read_to_string(path)?,
        None => std::env::var("KMET_COMMAND_SUMMARY_DAEMON_CONFIG").map_err(|_| {
            SummaryError::Protocol("pass --config or set the config env".to_owned())
        })?,
    };
    let config: SummaryConfig =
        serde_json::from_str(&text).map_err(|error| SummaryError::Protocol(error.to_string()))?;
    let summarizer = CommandSummarizer::load(config)?;
    let cwd = match cwd {
        Some(path) => Some(path),
        None => std::env::current_dir().ok(),
    };
    let started = Instant::now();
    let summary = summarizer.summarize_in(&command, cwd.as_deref()).await?;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    println!("{summary}\tduration_ms={duration_ms}");
    Ok(())
}
