//! Local `FreeHand` agent loop. The model owns the editable conversation while
//! the system prompt and the single Bash tool stay outside the transcript.

use std::{
    collections::HashSet,
    env, fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use ante_exec::{CommandOptions, run_with_timeout};
use ante_llm::{
    anthropic::Anthropic,
    auth::{AuthedClient, Placement},
    client::{ChatClient, Client as Transport},
    gemini::Gemini,
    openai::OpenAi,
    openai_compatible::OpenAiCompatible,
    streaming,
    types::{
        ChatRequest, Content, ContentPart, Message, Role, StreamEvent, ToolDefinition, ToolResult,
        ToolUse, normalize_tool_schema,
    },
};
use ante_protocol_shape::{
    EventMsg, Evt, Id, Op, OpMsg, SessionInfo, SessionRequest, ToolEnd, ToolEndStatus,
    TurnEndStatus, event_msg,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use tempfile::{NamedTempFile, TempDir};
use tokio::sync::mpsc;

use crate::{
    client::{Client, OpSender},
    settings::Settings,
};

type Events = mpsc::UnboundedSender<EventMsg>;

#[derive(Clone)]
struct AgentSettings {
    system_prompt: String,
    max_steps: usize,
    bash_timeout: Duration,
    bash_output_bytes: usize,
}

fn emit(events: &Events, id: Id, event: Evt) {
    let _ = events.send(event_msg(event, Some(id)));
}

fn optional_api_key(settings: &Settings, env_name: &str) -> Option<String> {
    settings
        .api_key
        .as_ref()
        .map(bonfig::Secret::expose)
        .filter(|key| !key.is_empty())
        .cloned()
        .or_else(|| env::var(env_name).ok().filter(|key| !key.is_empty()))
}

fn api_key(settings: &Settings, env_name: &str, provider_id: &str) -> Result<String> {
    optional_api_key(settings, env_name)
        .with_context(|| format!("Set {env_name} or KMET__API_KEY for provider {provider_id}."))
}

fn provider(id: &str, settings: &Settings) -> Result<Box<dyn ChatClient>> {
    Ok(match id {
        "openai" => Box::new(OpenAi::from_key(api_key(settings, "OPENAI_API_KEY", id)?)),
        "anthropic" => Box::new(Anthropic::from_key(api_key(
            settings,
            "ANTHROPIC_API_KEY",
            id,
        )?)),
        "gemini" => Box::new(Gemini::from_key(api_key(settings, "GEMINI_API_KEY", id)?)),
        "openai-compatible" => {
            let url = settings
                .base_url
                .clone()
                .filter(|url| !url.trim().is_empty())
                .or_else(|| {
                    env::var("LLM_BASE_URL")
                        .ok()
                        .filter(|url| !url.trim().is_empty())
                })
                .context("Set KMET__BASE_URL or LLM_BASE_URL for provider openai-compatible.")?;
            let http = reqwest::Client::new();
            let auth = match optional_api_key(settings, "LLM_API_KEY") {
                Some(key) => AuthedClient::static_key(http, Placement::Bearer, key),
                None => AuthedClient::unauthenticated(http),
            };
            Box::new(OpenAiCompatible::new(Transport::new(url, auth)))
        }
        _ => bail!(
            "Unknown FreeHand provider: {id}. Choose openai, anthropic, gemini, or openai-compatible."
        ),
    })
}

/// Reuse the UI's event channel without starting or connecting to an Ante host.
pub fn start(request: &SessionRequest, settings: &Settings) -> Result<Client> {
    let id = request.provider.as_deref().unwrap_or(&settings.provider);
    let model = match request.model.as_deref().map(str::trim) {
        Some(model) if !model.is_empty() => model.to_string(),
        _ => settings.model_id()?,
    };
    let backend = provider(id, settings)?;
    let mut info = SessionInfo::default();
    info.provider.id = id.into();
    info.model.id = model;
    info.model.effort = request.effort;
    let transcript = Transcript::new(settings.transcript_limit_bytes)?;
    let agent = AgentSettings {
        system_prompt: request
            .system_prompt
            .clone()
            .unwrap_or_else(|| settings.system_prompt.clone()),
        max_steps: request.max_steps_per_turn.unwrap_or(settings.max_steps),
        bash_timeout: Duration::from_secs(settings.bash_timeout_secs),
        bash_output_bytes: settings.bash_output_bytes,
    };
    let (sender, ops) = mpsc::channel::<OpMsg>(16);
    let (events, receiver) = mpsc::unbounded_channel();
    tokio::spawn(serve_session(backend, info, transcript, agent, events, ops));
    Ok(Client::from_parts(OpSender::new(sender), receiver))
}

async fn serve_session(
    backend: Box<dyn ChatClient>,
    mut info: SessionInfo,
    transcript: Transcript,
    agent: AgentSettings,
    events: Events,
    mut ops: mpsc::Receiver<OpMsg>,
) {
    'session: while let Some(msg) = ops.recv().await {
        let id = msg.id;
        match msg.op {
            Op::StartSession(_) => match transcript.save(&[]) {
                Ok(()) => {
                    info.session_id = Id::ses();
                    emit(&events, id, Evt::SessionStart(Box::new(info.clone())));
                    emit(
                        &events,
                        id,
                        Evt::Info(
                            format!("Editable conversation: {}", transcript.path().display())
                                .into(),
                        ),
                    );
                }
                Err(error) => emit(&events, id, Evt::Error(error.to_string().into())),
            },
            Op::UserInput(text) => {
                emit(&events, id, Evt::TurnStart { turn_id: id });
                let context = TurnContext {
                    client: backend.as_ref(),
                    info: &info,
                    transcript: &transcript,
                    settings: &agent,
                    events: &events,
                };
                let turn = run_turn(&context, text, id);
                tokio::pin!(turn);
                let (status, steps) = loop {
                    tokio::select! {
                        result = &mut turn => break match result {
                            Ok(steps) => (TurnEndStatus::Completed, steps),
                            Err(error) => {
                                (TurnEndStatus::Error(format!("{error:#}").into()), 0)
                            }
                        },
                        msg = ops.recv() => match msg.map(|msg| msg.op) {
                            Some(Op::Interrupt) => {
                                if let Err(error) = transcript.restore() {
                                    emit(
                                        &events,
                                        id,
                                        Evt::Error(
                                            format!("Failed to restore transcript: {error}").into(),
                                        ),
                                    );
                                }
                                break (TurnEndStatus::Interrupted { reason: None }, 0);
                            }
                            Some(Op::Shutdown) | None => break 'session,
                            _ => emit(
                                &events,
                                id,
                                Evt::Info("Wait for the running turn.".into()),
                            ),
                        }
                    }
                };
                emit(
                    &events,
                    id,
                    Evt::TurnEnd {
                        turn_id: id,
                        status,
                        steps,
                    },
                );
            }
            Op::Shutdown => break,
            Op::Interrupt => (),
            _ => emit(
                &events,
                id,
                Evt::Error("This operation is not supported in FreeHand mode.".into()),
            ),
        }
    }
    let _ = events.send(event_msg(Evt::Goodbye, None));
}

struct Transcript {
    dir: TempDir,
    limit: u64,
}

impl Transcript {
    fn new(limit: u64) -> Result<Self> {
        let mut dir = tempfile::Builder::new();
        dir.prefix("kmet-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            dir.permissions(fs::Permissions::from_mode(0o700));
        }
        Ok(Self {
            dir: dir.tempdir()?,
            limit,
        })
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("transcript.json")
    }

    fn backup_path(&self) -> PathBuf {
        self.dir.path().join("transcript.backup.json")
    }

    fn write_bytes(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let mut file = NamedTempFile::new_in(self.dir.path())?;
        file.write_all(bytes)?;
        file.flush()?;
        file.persist(path)?;
        Ok(())
    }

    fn save(&self, messages: &[Message]) -> Result<()> {
        let mut bytes = Vec::new();
        serde_json::to_writer_pretty(&mut bytes, messages)?;
        ensure!(
            u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= self.limit,
            "Transcript size limit reached"
        );
        self.write_bytes(&self.path(), &bytes)?;
        self.write_bytes(&self.backup_path(), &bytes)?;
        Ok(())
    }

    fn restore(&self) -> Result<()> {
        let backup = self.backup_path();
        if !backup.is_file() {
            return Ok(());
        }
        let bytes = fs::read(backup)?;
        self.write_bytes(&self.path(), &bytes)?;
        Ok(())
    }

    fn load(&self) -> Result<Vec<Message>> {
        let mut bytes = Vec::new();
        fs::File::open(self.path())?
            .take(self.limit.saturating_add(1))
            .read_to_end(&mut bytes)?;
        ensure!(
            u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= self.limit,
            "Transcript is too large"
        );
        let messages: Vec<Message> = serde_json::from_slice(&bytes)?;
        let mut pending = HashSet::new();
        for message in &messages {
            ensure!(
                matches!(message.role, Role::User | Role::Model),
                "Invalid transcript role"
            );
            ensure!(
                pending.is_empty() || message.role == Role::User,
                "Missing tool results"
            );
            for part in message.content.parts() {
                match part {
                    ContentPart::ToolUse(call) => ensure!(
                        message.role == Role::Model && pending.insert(&call.id),
                        "Invalid tool call"
                    ),
                    ContentPart::ToolResult(result) => ensure!(
                        message.role == Role::User && pending.remove(&result.tool_use_id),
                        "Unmatched tool result"
                    ),
                    _ => (),
                }
            }
            if message.role == Role::User {
                ensure!(pending.is_empty(), "Missing tool results");
            }
        }
        ensure!(pending.is_empty(), "Missing tool results");
        Ok(messages)
    }
}

struct TurnContext<'a> {
    client: &'a dyn ChatClient,
    info: &'a SessionInfo,
    transcript: &'a Transcript,
    settings: &'a AgentSettings,
    events: &'a Events,
}

async fn run_turn(context: &TurnContext<'_>, text: String, id: Id) -> Result<usize> {
    let TurnContext {
        client,
        info,
        transcript,
        settings,
        events,
    } = context;
    let tool = ToolDefinition {
        name: "Bash".into(),
        description: Some("Run a Bash command in the working directory.".into()),
        input_schema: normalize_tool_schema(
            &json!({"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}),
        ),
    };
    let base = ChatRequest::for_model(&info.model)
        .with_tools(vec![tool])
        .with_system(format!(
            "{} Your editable conversation is a JSON array in {}. Bash exposes its path as $FREEHAND_TRANSCRIPT. You can shorten, remove, or reorder past messages. Keep tool calls with their results. After Bash finishes, I reload the file and append this step before the next model call.",
            settings.system_prompt,
            transcript.path().display()
        ));
    let mut messages = transcript.load()?;
    messages.push(Message::user_text(text));
    transcript.save(&messages)?;
    for step in 1..=settings.max_steps {
        let request = messages
            .iter()
            .cloned()
            .fold(base.clone(), ChatRequest::with_message);
        let response =
            streaming::collect(client.stream_chat(request).await?, |event| match event {
                StreamEvent::TextDelta(text) => emit(events, id, Evt::MessageDelta(text.clone())),
                StreamEvent::ThinkingDelta { thinking, .. } if !thinking.is_empty() => {
                    emit(events, id, Evt::ThinkingDelta(thinking.clone()));
                }
                StreamEvent::ContentPart(ContentPart::Thinking { text, .. })
                    if !text.is_empty() =>
                {
                    emit(events, id, Evt::ThinkingDelta(text.clone()));
                }
                _ => {}
            })
            .await
            .into_result()?;
        emit(
            events,
            id,
            Evt::UsageUpdate {
                usage: response.usage,
                context: None,
            },
        );
        let reply = response.message;
        let text = reply.content.as_text();
        emit(events, id, Evt::AgentMessage(text));
        let mut results = Vec::new();
        for call in reply.content.tool_uses() {
            let outcome = bash(call, transcript, id, events, settings).await;
            let (output, is_error) = match outcome {
                Ok(text) => (text, false),
                Err(error) => (error.to_string(), true),
            };
            emit(
                events,
                id,
                Evt::ToolEnd(ToolEnd {
                    tool_use_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    status: if is_error {
                        ToolEndStatus::Failed
                    } else {
                        ToolEndStatus::Completed
                    },
                    result_json: json!(output),
                }),
            );
            results.push(ContentPart::ToolResult(ToolResult {
                tool_use_id: call.id.clone(),
                content: Content::text(output),
                is_error,
            }));
        }
        // Accept only complete history. Keep the current call/result batch together.
        if let Some(edited) = apply_edited_transcript(transcript, id, events, &mut results) {
            messages = edited;
        }
        messages.push(reply);
        let done = results.is_empty();
        if !done {
            messages.push(Message::user(Content::Parts(results)));
        }
        transcript.save(&messages)?;
        if done {
            return Ok(step);
        }
    }
    bail!("Stopped after {} model calls", settings.max_steps)
}

fn apply_edited_transcript(
    transcript: &Transcript,
    id: Id,
    events: &Events,
    results: &mut [ContentPart],
) -> Option<Vec<Message>> {
    match transcript.load() {
        Ok(edited) => Some(edited),
        Err(error) => {
            emit(
                events,
                id,
                Evt::Error(format!("Ignored invalid transcript edit: {error}").into()),
            );
            if let Some(ContentPart::ToolResult(last)) = results.last_mut() {
                last.content.add_part(ContentPart::Text(format!(
                    "Transcript edit rejected: {error}"
                )));
                last.is_error = true;
            }
            None
        }
    }
}

async fn bash(
    call: &ToolUse,
    transcript: &Transcript,
    id: Id,
    events: &Events,
    settings: &AgentSettings,
) -> Result<String> {
    ensure!(
        call.name == "Bash" && call.malformed_args.is_none(),
        "Invalid Bash call"
    );
    let command = call.args["command"]
        .as_str()
        .context("Bash needs a command string")?;
    emit(events, id, Evt::ToolStart(call.clone()));
    let output = run_with_timeout(
        CommandOptions::new("bash", ".")
            .args(["-c", command])
            .env("FREEHAND_TRANSCRIPT", transcript.path().to_string_lossy())
            .no_stdin(),
        settings.bash_timeout,
        settings.bash_output_bytes,
    )
    .await?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(!output.timed_out, "Bash timed out: {text}");
    ensure!(
        output.exit_code == Some(0),
        "Bash exited with {:?}: {text}",
        output.exit_code
    );
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ante_llm::{error::LlmError, types::ChatResponseStream};
    use anyhow::bail;
    use std::sync::Mutex;

    struct FakeModel {
        command: String,
        requests: Mutex<Vec<ChatRequest>>,
    }

    #[async_trait::async_trait]
    impl ChatClient for FakeModel {
        async fn stream_chat(&self, request: ChatRequest) -> Result<ChatResponseStream, LlmError> {
            let mut requests = self
                .requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            requests.push(request);
            let event = if requests.len() == 1 {
                StreamEvent::ToolUse(ToolUse::new("c1", "Bash", json!({"command": self.command})))
            } else {
                StreamEvent::TextDelta("done".into())
            };
            Ok(Box::pin(futures_util::stream::iter([
                Ok(event),
                Ok(StreamEvent::MessageStop {
                    usage: ante_llm::types::Usage::default(),
                    stop_reason: None,
                }),
            ])))
        }
    }

    async fn simulate(command: String) -> Result<ChatRequest> {
        let client = FakeModel {
            command,
            requests: Mutex::default(),
        };
        let info = SessionInfo::default();
        let transcript = Transcript::new(1024 * 1024)?;
        transcript.save(&[Message::model("obsolete history".into())])?;
        let (events, _rx) = mpsc::unbounded_channel();
        let settings = AgentSettings {
            system_prompt: "test".into(),
            max_steps: 4,
            bash_timeout: Duration::from_secs(30),
            bash_output_bytes: 32 * 1024,
        };
        let context = TurnContext {
            client: &client,
            info: &info,
            transcript: &transcript,
            settings: &settings,
            events: &events,
        };
        run_turn(&context, "task".into(), Id::op()).await?;
        let saved = transcript.load()?;
        let last = saved.last().context("transcript has a last message")?;
        assert_eq!(last.content.as_text(), "done");
        let mut requests = client
            .requests
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        requests.pop().context("model sent a request")
    }

    #[tokio::test]
    async fn model_edit_replaces_history_before_next_request() -> Result<()> {
        let replacement = Message::user_text("short version".into());
        let json = serde_json::to_string(&[&replacement])?;
        let next = simulate(format!("printf '%s' '{json}' > \"$FREEHAND_TRANSCRIPT\"")).await?;
        assert_eq!(next.messages.len(), 3);
        assert_eq!(next.messages[0].role, replacement.role);
        assert_eq!(next.messages[0].content, replacement.content);
        let Some(call) = next.messages[1].content.tool_uses().next() else {
            bail!("missing tool call");
        };
        assert_eq!(call.id, "c1");
        let Some(part) = next.messages[2].content.parts().first() else {
            bail!("missing tool result");
        };
        assert!(
            matches!(part, ContentPart::ToolResult(result) if !result.is_error && result.tool_use_id == "c1")
        );
        Ok(())
    }

    #[tokio::test]
    async fn invalid_edit_keeps_the_last_valid_history() -> Result<()> {
        let next = simulate("echo invalid > \"$FREEHAND_TRANSCRIPT\"".into()).await?;
        assert_eq!(next.messages[0].content.as_text(), "obsolete history");
        assert_eq!(next.messages[1].content.as_text(), "task");
        let Some(part) = next.messages[3].content.parts().first() else {
            bail!("missing tool result");
        };
        assert!(
            matches!(part, ContentPart::ToolResult(result) if result.is_error && result.content.as_text().contains("edit rejected"))
        );
        Ok(())
    }
    #[test]
    fn interrupt_restores_last_good_transcript() -> Result<()> {
        let transcript = Transcript::new(1024 * 1024)?;
        let good = vec![Message::user_text("keep me".into())];
        transcript.save(&good)?;
        fs::write(transcript.path(), b"{broken")?;
        transcript.restore()?;
        let loaded = transcript.load()?;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].content.as_text(), "keep me");
        Ok(())
    }
}
