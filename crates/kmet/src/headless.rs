//! Non-interactive one-shot runner for Kmet.

use std::{collections::HashMap, io::Write};

use ante_protocol_shape::{Evt, Op, TurnEndStatus, Usage};
use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;

use crate::{client::Client, result_text, tool_command};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum OutputFormat {
    #[default]
    Text,
    Json,
}

impl OutputFormat {
    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => bail!("Invalid output format `{other}`; expected text or json"),
        }
    }
}

#[derive(Serialize)]
struct JsonOutput {
    session_id: String,
    text: String,
    usage: Option<Usage>,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

/// Run one prompt headlessly against the local agent loop.
pub(crate) async fn run(client: &mut Client, prompt: &str, format: OutputFormat) -> Result<()> {
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    run_with_io(client, prompt, format, &mut stdout, &mut stderr).await
}

/// Core loop with caller-provided output sinks for tests.
#[allow(clippy::too_many_lines)]
pub(crate) async fn run_with_io<W: Write, E: Write>(
    client: &mut Client,
    prompt: &str,
    format: OutputFormat,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<()> {
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);

    let mut session_id = loop {
        tokio::select! {
            event = client.next_event() => match event {
                Some(msg) => match msg.event {
                    Evt::SessionStart(info) => break Some(info.session_id),
                    Evt::Error(notice) => {
                        writeln!(stderr, "error: {notice}")?;
                        stderr.flush()?;
                        return Err(anyhow!("{notice}"));
                    }
                    Evt::Info(notice) => {
                        writeln!(stderr, "{notice}")?;
                    }
                    _ => {}
                },
                None => bail!("connection closed before session started"),
            },
            result = &mut interrupt => {
                result.context("listen for Ctrl-C")?;
                let _ = client.send(Op::Interrupt).await;
                client.close().await;
                bail!("interrupted by Ctrl-C");
            }
        }
    };

    client.send(Op::UserInput(prompt.to_string())).await?;

    let mut usage = None;
    let mut final_text = String::new();
    let mut delta_text = String::new();
    let mut saw_delta = false;
    let mut tool_names: HashMap<String, String> = HashMap::new();

    let status = loop {
        tokio::select! {
            event = client.next_event() => {
                let Some(msg) = event else {
                    stdout.flush()?;
                    stderr.flush()?;
                    bail!("connection closed before the turn ended");
                };
                match msg.event {
                    Evt::SessionStart(info) | Evt::SessionUpdated(info) => {
                        session_id = Some(info.session_id);
                    }
                    Evt::MessageDelta(delta) => {
                        if format == OutputFormat::Text {
                            stdout.write_all(delta.as_bytes())?;
                            stdout.flush()?;
                        }
                        if !delta.is_empty() {
                            saw_delta = true;
                            delta_text.push_str(&delta);
                        }
                    }
                    Evt::AgentMessage(text) => {
                        if format == OutputFormat::Text && !saw_delta {
                            stdout.write_all(text.as_bytes())?;
                        }
                        let message = if text.is_empty() {
                            std::mem::take(&mut delta_text)
                        } else {
                            text
                        };
                        if !message.is_empty() {
                            final_text = message;
                        }
                        delta_text.clear();
                        saw_delta = false;
                    }
                    Evt::ToolStart(tool) => {
                        let command = tool_command(&tool);
                        let line = if command.trim().is_empty() {
                            tool.name.clone()
                        } else {
                            format!("{}: {}", tool.name, command.trim())
                        };
                        writeln!(stderr, "{line}")?;
                        tool_names.insert(tool.id, line);
                    }
                    Evt::ToolEnd(end) => {
                        let label = tool_names
                            .remove(&end.tool_use_id)
                            .or_else(|| (!end.tool_name.is_empty()).then_some(end.tool_name))
                            .unwrap_or_else(|| end.tool_use_id.clone());
                        let status = match end.status {
                            ante_protocol_shape::ToolEndStatus::Completed => "completed",
                            ante_protocol_shape::ToolEndStatus::Cancelled => "cancelled",
                            ante_protocol_shape::ToolEndStatus::Denied => "denied",
                            ante_protocol_shape::ToolEndStatus::Failed => "failed",
                        };
                        let output = result_text(&end.result_json);
                        let output = output.trim();
                        if output.is_empty() {
                            writeln!(stderr, "{label}: {status}")?;
                        } else {
                            writeln!(stderr, "{label}: {status}\\n{output}")?;
                        }
                    }
                    Evt::Info(notice) => writeln!(stderr, "{notice}")?,
                    Evt::Error(notice) => writeln!(stderr, "error: {notice}")?,
                    Evt::UsageUpdate { usage: latest, .. } => usage = Some(latest),
                    Evt::TurnEnd { status, .. } => break status,
                    _ => {}
                }
            }
            result = &mut interrupt => {
                result.context("listen for Ctrl-C")?;
                let _ = client.send(Op::Interrupt).await;
                client.close().await;
                bail!("interrupted by Ctrl-C");
            }
        }
    };

    if final_text.is_empty() && !delta_text.is_empty() {
        final_text = delta_text;
    }
    if format == OutputFormat::Json {
        let status_label = match &status {
            TurnEndStatus::Completed => "completed",
            TurnEndStatus::Interrupted { .. } => "interrupted",
            TurnEndStatus::Error(_) => "error",
        };
        let error = match &status {
            TurnEndStatus::Error(notice) => Some(notice.to_string()),
            _ => None,
        };
        let reason = match &status {
            TurnEndStatus::Interrupted { reason } => reason.clone(),
            _ => None,
        };
        let output = JsonOutput {
            session_id: session_id.map_or_default(|id| id.to_string()),
            text: final_text,
            usage,
            status: status_label,
            error,
            reason,
        };
        serde_json::to_writer(&mut *stdout, &output)?;
        writeln!(stdout)?;
    }
    stdout.flush()?;
    stderr.flush()?;

    match status {
        TurnEndStatus::Completed => Ok(()),
        TurnEndStatus::Interrupted { reason } => {
            let message = reason.unwrap_or_else(|| "turn interrupted".to_string());
            writeln!(stderr, "interrupted: {message}")?;
            stderr.flush()?;
            bail!("{message}")
        }
        TurnEndStatus::Error(notice) => {
            writeln!(stderr, "error: {notice}")?;
            stderr.flush()?;
            Err(anyhow!("{notice}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ante_protocol_shape::{
        EventMsg, Id, OpMsg, SessionInfo, ToolEnd, ToolEndStatus, ToolUse, TurnEndStatus, event_msg,
    };
    use serde_json::json;
    use tokio::sync::mpsc;

    use crate::client::OpSender;

    fn test_client(
        events: Vec<Evt>,
    ) -> (
        Client,
        mpsc::Receiver<OpMsg>,
        mpsc::UnboundedSender<EventMsg>,
    ) {
        let (op_tx, op_rx) = mpsc::channel(16);
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        for event in events {
            let _ = event_tx.send(event_msg(event, None));
        }
        (
            Client::from_parts(OpSender::new(op_tx), event_rx),
            op_rx,
            event_tx,
        )
    }

    fn session_event(id: Id) -> Evt {
        Evt::SessionStart(Box::new(SessionInfo {
            session_id: id,
            ..Default::default()
        }))
    }

    fn turn_end(status: TurnEndStatus) -> Evt {
        Evt::TurnEnd {
            turn_id: Id::op(),
            status,
            steps: 1,
        }
    }

    fn output(bytes: Vec<u8>) -> Result<String> {
        String::from_utf8(bytes).context("utf-8 output")
    }

    #[tokio::test]
    async fn streams_message_deltas_without_duplicating_agent_message() -> Result<()> {
        let id = Id::ses();
        let (mut client, mut ops, _events) = test_client(vec![
            session_event(id),
            Evt::MessageDelta("Hel".into()),
            Evt::MessageDelta("lo".into()),
            Evt::AgentMessage("Hello".into()),
            Evt::TurnEnd {
                turn_id: Id::op(),
                status: TurnEndStatus::Completed,
                steps: 1,
            },
        ]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        run_with_io(
            &mut client,
            "say hello",
            OutputFormat::Text,
            &mut stdout,
            &mut stderr,
        )
        .await?;

        assert_eq!(output(stdout)?, "Hello");
        assert_eq!(stderr.len(), 0);
        let op = ops.try_recv().context("missing user input op")?;
        assert!(matches!(op.op, Op::UserInput(ref text) if text == "say hello"));
        assert!(ops.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn falls_back_to_agent_message_and_sends_tool_activity_to_stderr() -> Result<()> {
        let (mut client, _ops, _events) = test_client(vec![
            session_event(Id::ses()),
            Evt::Info("prefix ready".into()),
            Evt::ToolStart(ToolUse::new(
                "tool-1",
                "Bash",
                json!({"command": "echo hi"}),
            )),
            Evt::ToolEnd(ToolEnd {
                tool_use_id: "tool-1".into(),
                tool_name: "Bash".into(),
                status: ToolEndStatus::Completed,
                result_json: json!("hi"),
            }),
            Evt::AgentMessage("done".into()),
            turn_end(TurnEndStatus::Completed),
        ]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        run_with_io(
            &mut client,
            "run a command",
            OutputFormat::Text,
            &mut stdout,
            &mut stderr,
        )
        .await?;

        assert_eq!(output(stdout)?, "done");
        let stderr = output(stderr)?;
        assert!(stderr.contains("prefix ready"));
        assert!(stderr.contains("Bash: echo hi"));
        assert!(stderr.contains("completed"));
        assert!(stderr.contains("hi"));
        Ok(())
    }

    #[tokio::test]
    async fn json_output_contains_session_text_usage_and_status() -> Result<()> {
        let id = Id::ses();
        let usage = Usage {
            input_tokens: 12,
            output_tokens: 3,
            cache_read_tokens: Some(4),
            cache_write_tokens: None,
        };
        let (mut client, _ops, _events) = test_client(vec![
            session_event(id),
            Evt::MessageDelta("draft ".into()),
            Evt::AgentMessage("final answer".into()),
            Evt::UsageUpdate {
                usage,
                context: None,
            },
            turn_end(TurnEndStatus::Completed),
        ]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        run_with_io(
            &mut client,
            "question",
            OutputFormat::Json,
            &mut stdout,
            &mut stderr,
        )
        .await?;

        assert_eq!(stderr.len(), 0);
        let parsed: serde_json::Value = serde_json::from_slice(&stdout)?;
        assert_eq!(parsed["session_id"], id.to_string());
        assert_eq!(parsed["text"], "final answer");
        assert_eq!(parsed["usage"]["input_tokens"], 12);
        assert_eq!(parsed["usage"]["output_tokens"], 3);
        assert_eq!(parsed["usage"]["cache_read_tokens"], 4);
        assert_eq!(parsed["status"], "completed");
        Ok(())
    }

    #[tokio::test]
    async fn turn_error_returns_failure_and_prints_diagnostic() -> Result<()> {
        let (mut client, _ops, _events) = test_client(vec![
            session_event(Id::ses()),
            Evt::AgentMessage("partial".into()),
            turn_end(TurnEndStatus::Error("provider failed".into())),
        ]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let result = run_with_io(
            &mut client,
            "fail",
            OutputFormat::Text,
            &mut stdout,
            &mut stderr,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(output(stdout)?, "partial");
        assert!(output(stderr)?.contains("provider failed"));
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_turn_returns_failure_and_prints_diagnostic() -> Result<()> {
        let (mut client, _ops, _events) = test_client(vec![
            session_event(Id::ses()),
            turn_end(TurnEndStatus::Interrupted {
                reason: Some("cancelled by test".into()),
            }),
        ]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let result = run_with_io(
            &mut client,
            "stop",
            OutputFormat::Text,
            &mut stdout,
            &mut stderr,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(stdout.len(), 0);
        assert!(output(stderr)?.contains("cancelled by test"));
        Ok(())
    }

    #[tokio::test]
    async fn json_error_output_reports_error_status() -> Result<()> {
        let (mut client, _ops, _events) = test_client(vec![
            session_event(Id::ses()),
            turn_end(TurnEndStatus::Error("bad request".into())),
        ]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let result = run_with_io(
            &mut client,
            "fail",
            OutputFormat::Json,
            &mut stdout,
            &mut stderr,
        )
        .await;

        assert!(result.is_err());
        let parsed: serde_json::Value = serde_json::from_slice(&stdout)?;
        assert_eq!(parsed["status"], "error");
        assert!(
            parsed["error"]
                .as_str()
                .is_some_and(|error| error.contains("bad request"))
        );
        assert!(output(stderr)?.contains("bad request"));
        Ok(())
    }

    #[tokio::test]
    async fn pre_session_error_fails_before_sending_prompt() -> Result<()> {
        let (mut client, mut ops, _events) =
            test_client(vec![Evt::Error("Failed to resume session".into())]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let result = run_with_io(
            &mut client,
            "prompt",
            OutputFormat::Text,
            &mut stdout,
            &mut stderr,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(stdout.len(), 0);
        assert!(output(stderr)?.contains("Failed to resume session"));
        assert!(ops.try_recv().is_err());
        Ok(())
    }
}
