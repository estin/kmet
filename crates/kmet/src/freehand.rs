//! Local `FreeHand` agent loop. The model owns the editable conversation while
//! the system prompt and the single Bash tool stay outside the transcript.

use std::{
    collections::VecDeque,
    env,
    fmt::Write as _,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ante_exec::{CommandOptions, run_with_timeout};
use ante_llm::{
    anthropic::Anthropic,
    auth::{AuthedClient, Placement},
    client::{ChatClient, Client as Transport},
    error::{LlmError, LlmErrorKind},
    gemini::Gemini,
    openai::OpenAi,
    openai_compatible::OpenAiCompatible,
    streaming,
    types::{
        ChatRequest, ChatResponse, Content, ContentPart, Message, StreamEvent, ToolResult, ToolUse,
        Usage,
    },
};
use ante_protocol_shape::{
    ContextWindow, EventMsg, Evt, Id, Op, OpMsg, SessionInfo, SessionRequest, SessionUpdate,
    ToolEnd, ToolEndStatus, TurnEndStatus, event_msg,
};
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use serde_json::json;
use tempfile::{NamedTempFile, TempDir};
use tokio::sync::mpsc;

use crate::{
    client::{Client, OpSender},
    context::{PrefixInputs, StablePrefix, assemble_request, split_editable_and_recent},
    models_dev::SharedCatalog,
    session_store::{ReplaceReason, SessionMeta, SessionStore, validate_messages},
    settings::{ContextSettings, RetrySettings, Settings},
    skills::SkillCatalog,
};

type Events = mpsc::UnboundedSender<EventMsg>;

#[derive(Clone)]
struct AgentSettings {
    base_url: Option<String>,
    default_context_limit: Option<u32>,
    fallback_system_prompt: String,
    context: ContextSettings,
    max_steps: usize,
    bash_timeout: Duration,
    bash_output_bytes: usize,
    skills: Arc<SkillCatalog>,
    retry: RetrySettings,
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

fn provider(id: &str, settings: &Settings) -> Result<Arc<dyn ChatClient>> {
    Ok(match id {
        "openai" => Arc::new(OpenAi::from_key(api_key(settings, "OPENAI_API_KEY", id)?)),
        "anthropic" => Arc::new(Anthropic::from_key(api_key(
            settings,
            "ANTHROPIC_API_KEY",
            id,
        )?)),
        "gemini" => Arc::new(Gemini::from_key(api_key(settings, "GEMINI_API_KEY", id)?)),
        "openai-compatible" => {
            let url = settings
                .compatible_base_url()
                .context("Set KMET__BASE_URL or LLM_BASE_URL for provider openai-compatible.")?;
            let http = reqwest::Client::new();
            let auth = match optional_api_key(settings, "LLM_API_KEY") {
                Some(key) => AuthedClient::static_key(http, Placement::Bearer, key),
                None => AuthedClient::unauthenticated(http),
            };
            Arc::new(OpenAiCompatible::new(Transport::new(url, auth)))
        }
        _ => bail!(
            "Unknown FreeHand provider: {id}. Choose openai, anthropic, gemini, or openai-compatible."
        ),
    })
}

/// Reuse the UI's event channel without starting or connecting to an Ante host.
pub fn start(
    request: &SessionRequest,
    settings: &Settings,
    store: Option<Arc<SessionStore>>,
    skills: Arc<SkillCatalog>,
    model_catalog: SharedCatalog,
) -> Result<Client> {
    let id = request.provider.as_deref().unwrap_or(&settings.provider);
    let model = match request.model.as_deref().map(str::trim) {
        Some(model) if !model.is_empty() => model.to_string(),
        _ => settings.model_id()?,
    };
    let backend = provider(id, settings)?;
    let default_context_limit = Some(settings.context_limit).filter(|limit| *limit > 0);
    let mut info = SessionInfo::default();
    info.provider.id = id.into();
    info.model.id = model;
    info.model.effort = request.effort;
    info.model.context_limit = default_context_limit;
    info.cwd = request
        .cwd
        .clone()
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let transcript = Transcript::new(
        settings.transcript_limit_bytes,
        settings.context.recent_messages,
    )?;
    let fallback_system_prompt = request
        .system_prompt
        .as_deref()
        .unwrap_or(&settings.system_prompt)
        .to_string();
    let agent = AgentSettings {
        base_url: settings.compatible_base_url(),
        default_context_limit,
        fallback_system_prompt,
        context: settings.context.clone(),
        max_steps: request.max_steps_per_turn.unwrap_or(settings.max_steps),
        bash_timeout: Duration::from_secs(settings.bash_timeout_secs),
        bash_output_bytes: settings.bash_output_bytes,
        skills,
        retry: settings.retry.clone(),
    };
    let (sender, ops) = mpsc::channel::<OpMsg>(16);
    let (events, receiver) = mpsc::unbounded_channel();
    tokio::spawn(serve_session(
        Arc::clone(&backend),
        info,
        default_context_limit,
        transcript,
        agent,
        model_catalog,
        events,
        ops,
        store,
    ));
    Ok(Client::from_parts(OpSender::new(sender), receiver).with_backend(backend))
}

#[allow(clippy::too_many_arguments)]
async fn serve_session(
    backend: Arc<dyn ChatClient>,
    mut info: SessionInfo,
    default_context_limit: Option<u32>,
    transcript: Transcript,
    agent: AgentSettings,
    model_catalog: SharedCatalog,
    events: Events,
    mut ops: mpsc::Receiver<OpMsg>,
    store: Option<Arc<SessionStore>>,
) {
    info.model.context_limit =
        resolve_context_limit(backend.as_ref(), &info.model.id, info.model.context_limit).await;
    let mut session_persisted = false;
    let mut session_prefix: Option<StablePrefix> = None;
    let mut is_new_session = true;
    let mut meter = Meter::default();
    'session: while let Some(msg) = ops.recv().await {
        if let Op::Steer(text) = &msg.op
            && crate::decode_cancel_steer(text).is_some()
        {
            continue;
        }
        let id = msg.id;
        let is_steer = matches!(&msg.op, Op::Steer(_));
        match msg.op {
            Op::StartSession(_) => {
                start_session(&mut info, &transcript, &events, id);
                meter = Meter::default();
                session_persisted = false;
                session_prefix = None;
                is_new_session = true;
            }
            Op::UpdateSession(update) => {
                update_session(
                    update,
                    backend.as_ref(),
                    default_context_limit,
                    store.as_deref(),
                    session_persisted,
                    &mut info,
                    &events,
                    id,
                )
                .await;
            }
            Op::ResumeSession { session_id, .. } => {
                if resume_session(
                    session_id,
                    &mut info,
                    &transcript,
                    store.as_deref(),
                    &events,
                    id,
                ) {
                    session_persisted = true;
                    session_prefix = None;
                    is_new_session = false;
                    meter = Meter::default();
                } else {
                    session_persisted = false;
                }
            }
            Op::UserInput(text) | Op::Steer(text) => {
                let mut queued = VecDeque::from([(id, text, is_steer)]);
                if !handle_queued_user_inputs(
                    &mut queued,
                    &backend,
                    &mut info,
                    &mut session_prefix,
                    &mut is_new_session,
                    &transcript,
                    &agent,
                    &model_catalog,
                    &events,
                    &mut ops,
                    &mut meter,
                    store.as_deref(),
                    &mut session_persisted,
                )
                .await
                {
                    break 'session;
                }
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

#[allow(clippy::too_many_arguments)]
async fn handle_queued_user_inputs(
    queued: &mut VecDeque<(Id, String, bool)>,
    backend: &Arc<dyn ChatClient>,
    info: &mut SessionInfo,
    session_prefix: &mut Option<StablePrefix>,
    is_new_session: &mut bool,
    transcript: &Transcript,
    agent: &AgentSettings,
    model_catalog: &SharedCatalog,
    events: &Events,
    ops: &mut mpsc::Receiver<OpMsg>,
    meter: &mut Meter,
    store: Option<&SessionStore>,
    session_persisted: &mut bool,
) -> bool {
    while let Some((turn_id, text, echo)) = queued.pop_front() {
        let Some(prefix) = ensure_session_prefix(
            session_prefix,
            is_new_session,
            info,
            transcript,
            agent,
            events,
            turn_id,
        ) else {
            continue;
        };
        if echo {
            emit(events, turn_id, Evt::UserInput(text.clone()));
        }
        if let Err(error) = prepare_user_turn(store, info, session_persisted, &text) {
            emit(events, turn_id, Evt::TurnStart { turn_id });
            emit(
                events,
                turn_id,
                Evt::TurnEnd {
                    turn_id,
                    status: TurnEndStatus::Error(error.into()),
                    steps: 0,
                },
            );
            continue;
        }
        let context = TurnContext {
            client: backend.as_ref(),
            info,
            transcript,
            prefix,
            model_catalog: Some(model_catalog),
            settings: agent,
            events,
            store: session_persisted.then_some(store).flatten(),
        };
        let Some(leftover) = handle_user_turn(&context, meter, text, turn_id, ops).await else {
            return false;
        };
        queued.extend(leftover.into_iter().map(|(id, text)| (id, text, true)));
    }
    true
}

async fn handle_user_turn(
    context: &TurnContext<'_>,
    meter: &mut Meter,
    text: String,
    id: Id,
    ops: &mut mpsc::Receiver<OpMsg>,
) -> Option<VecDeque<(Id, String)>> {
    emit(context.events, id, Evt::TurnStart { turn_id: id });
    let pending = Arc::new(Mutex::new(VecDeque::new()));
    let turn = run_turn(context, meter, text, id, &pending);
    tokio::pin!(turn);
    let (status, steps) = loop {
        tokio::select! {
            result = &mut turn => break match result {
                Ok(steps) => (TurnEndStatus::Completed, steps),
                Err(error) => {
                    let message = format!("{error:#}");
                    if let Some(store) = context.store
                        && let Err(store_error) =
                            store.record_error(&context.info.session_id, &message)
                    {
                        emit(
                            context.events,
                            id,
                            Evt::Error(
                                format!("Failed to record session error: {store_error}").into(),
                            ),
                        );
                    }
                    (TurnEndStatus::Error(message.into()), 0)
                }
            },
            msg = ops.recv() => match msg {
                Some(OpMsg {
                    op: Op::Interrupt,
                    ..
                }) => {
                    if let Err(error) = context.transcript.restore() {
                        emit(
                            context.events,
                            id,
                            Evt::Error(format!("Failed to restore transcript: {error}").into()),
                        );
                    }
                    break (TurnEndStatus::Interrupted { reason: None }, 0);
                }
                Some(OpMsg {
                    id: input_id,
                    op: Op::Steer(text),
                }) => {
                    if let Some(ids) = crate::decode_cancel_steer(&text) {
                        pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .retain(|(pending_id, _)| !ids.contains(pending_id));
                    } else {
                        pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push_back((input_id, text));
                    }
                }
                Some(OpMsg {
                    op: Op::Shutdown,
                    ..
                })
                | None => return None,
                Some(_) => emit(
                    context.events,
                    id,
                    Evt::Info("Wait for the running turn.".into()),
                ),
            }
        }
    };
    emit(
        context.events,
        id,
        Evt::TurnEnd {
            turn_id: id,
            status,
            steps,
        },
    );
    let leftover = std::mem::take(
        &mut *pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    Some(leftover)
}

fn prepare_user_turn(
    store: Option<&SessionStore>,
    info: &mut SessionInfo,
    persisted: &mut bool,
    text: &str,
) -> std::result::Result<(), String> {
    if !*persisted && let Some(store) = store {
        let meta = SessionMeta {
            id: info.session_id,
            created_at: Utc::now(),
            cwd: info.cwd.clone(),
            git_branch: git_branch(&info.cwd),
            provider: info.provider.id.clone(),
            model: info.model.id.clone(),
            effort: info.model.effort,
            title: info.title.clone(),
        };
        store
            .create_session(meta)
            .map_err(|error| error.to_string())?;
        *persisted = true;
    }
    if info.title.is_none() {
        let title = title_from_prompt(text);
        if !title.is_empty() {
            if *persisted && let Some(store) = store {
                store
                    .set_title(&info.session_id, &title)
                    .map_err(|error| error.to_string())?;
            }
            info.title = Some(title);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn update_session(
    update: SessionUpdate,
    backend: &dyn ChatClient,
    default_context_limit: Option<u32>,
    store: Option<&SessionStore>,
    session_persisted: bool,
    info: &mut SessionInfo,
    events: &Events,
    id: Id,
) {
    let mut changed = false;
    if let Some(model) = update.model {
        let new_id = model.id.trim();
        if new_id.is_empty() {
            emit(events, id, Evt::Error("Model id must not be empty.".into()));
            return;
        }
        info.model.id = new_id.to_string();
        info.model.effort = model.effort;
        info.model.context_limit = match model.context_limit.filter(|limit| *limit > 0) {
            Some(limit) => Some(limit),
            None => resolve_context_limit(backend, &info.model.id, default_context_limit).await,
        };
        changed = true;
    }
    if let Some(raw_title) = update.title {
        let trimmed = raw_title.trim();
        let next_title = (!trimmed.is_empty()).then(|| trimmed.to_string());
        if let Some(title) = &next_title
            && session_persisted
            && let Some(store) = store
            && let Err(error) = store.set_title(&info.session_id, title)
        {
            emit(events, id, Evt::Error(error.to_string().into()));
            return;
        }
        info.title = next_title;
        changed = true;
    }
    if changed {
        emit(events, id, Evt::SessionUpdated(Box::new(info.clone())));
    }
}

fn start_session(info: &mut SessionInfo, transcript: &Transcript, events: &Events, id: Id) {
    if let Err(error) = transcript.save(&[]) {
        emit(events, id, Evt::Error(error.to_string().into()));
        return;
    }
    info.session_id = Id::ses();
    info.title = None;
    emit(events, id, Evt::SessionStart(Box::new(info.clone())));
    emit(
        events,
        id,
        Evt::Info(format!("Editable conversation: {}", transcript.path().display()).into()),
    );
}

fn ensure_session_prefix<'a>(
    session_prefix: &'a mut Option<StablePrefix>,
    is_new_session: &mut bool,
    info: &SessionInfo,
    transcript: &Transcript,
    agent: &AgentSettings,
    events: &Events,
    id: Id,
) -> Option<&'a StablePrefix> {
    if let Some(prefix) = session_prefix {
        return Some(prefix);
    }
    let built = match StablePrefix::build(&PrefixInputs {
        cwd: &info.cwd,
        transcript_path: &transcript.path(),
        fallback_system_prompt: &agent.fallback_system_prompt,
        context: &agent.context,
        skills: agent.skills.as_ref(),
    }) {
        Ok(built) => built,
        Err(error) => {
            emit(events, id, Evt::TurnStart { turn_id: id });
            emit(
                events,
                id,
                Evt::TurnEnd {
                    turn_id: id,
                    status: TurnEndStatus::Error(format!("{error:#}").into()),
                    steps: 0,
                },
            );
            return None;
        }
    };
    if *is_new_session && agent.context.show_prefix_summary {
        emit(events, id, Evt::Info(built.summary.format_message().into()));
    }
    *is_new_session = false;
    Some(session_prefix.insert(built))
}

fn resume_session(
    session_id: Id,
    info: &mut SessionInfo,
    transcript: &Transcript,
    store: Option<&SessionStore>,
    events: &Events,
    id: Id,
) -> bool {
    let Some(store) = store else {
        emit(events, id, Evt::Error("Session store is disabled.".into()));
        return false;
    };
    match store.load_transcript(&session_id) {
        Ok(loaded) => {
            info.session_id = loaded.meta.id;
            info.title.clone_from(&loaded.title);
            match transcript.save(&loaded.messages) {
                Ok(()) => {
                    emit(events, id, Evt::SessionStart(Box::new(info.clone())));
                    emit(
                        events,
                        id,
                        Evt::Info(
                            format!(
                                "Resumed session {} from {}",
                                info.session_id,
                                loaded.path.display()
                            )
                            .into(),
                        ),
                    );
                    true
                }
                Err(error) => {
                    emit(events, id, Evt::Error(error.to_string().into()));
                    false
                }
            }
        }
        Err(error) => {
            emit(
                events,
                id,
                Evt::Error(format!("Failed to resume session {session_id}: {error}").into()),
            );
            false
        }
    }
}

struct Transcript {
    dir: TempDir,
    limit: u64,
    recent_messages: usize,
}

impl Transcript {
    fn new(limit: u64, recent_messages: usize) -> Result<Self> {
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
            recent_messages,
        })
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("transcript.json")
    }

    fn backup_path(&self) -> PathBuf {
        self.dir.path().join("transcript.backup.json")
    }

    fn recent_path(&self) -> PathBuf {
        self.dir.path().join("recent.json")
    }

    fn recent_backup_path(&self) -> PathBuf {
        self.dir.path().join("recent.backup.json")
    }

    fn write_bytes(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let mut file = NamedTempFile::new_in(self.dir.path())?;
        file.write_all(bytes)?;
        file.flush()?;
        file.persist(path)?;
        Ok(())
    }

    fn save(&self, messages: &[Message]) -> Result<()> {
        let (editable, recent) = split_editable_and_recent(messages, self.recent_messages);
        let mut editable_bytes = Vec::new();
        serde_json::to_writer_pretty(&mut editable_bytes, editable)?;
        let mut recent_bytes = Vec::new();
        serde_json::to_writer_pretty(&mut recent_bytes, recent)?;
        let total = u64::try_from(editable_bytes.len())
            .unwrap_or(u64::MAX)
            .saturating_add(u64::try_from(recent_bytes.len()).unwrap_or(u64::MAX));
        ensure!(total <= self.limit, "Transcript size limit reached");
        self.write_bytes(&self.path(), &editable_bytes)?;
        self.write_bytes(&self.backup_path(), &editable_bytes)?;
        self.write_bytes(&self.recent_path(), &recent_bytes)?;
        self.write_bytes(&self.recent_backup_path(), &recent_bytes)?;
        Ok(())
    }

    fn restore(&self) -> Result<()> {
        let backup = self.backup_path();
        if backup.is_file() {
            let bytes = fs::read(backup)?;
            self.write_bytes(&self.path(), &bytes)?;
        }
        let recent_backup = self.recent_backup_path();
        if recent_backup.is_file() {
            let bytes = fs::read(recent_backup)?;
            self.write_bytes(&self.recent_path(), &bytes)?;
        }
        Ok(())
    }

    fn read_messages(&self, path: &Path) -> Result<Vec<Message>> {
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(self.limit.saturating_add(1))
            .read_to_end(&mut bytes)?;
        ensure!(
            u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= self.limit,
            "Transcript is too large"
        );
        let messages: Vec<Message> = serde_json::from_slice(&bytes)?;
        validate_messages(&messages)?;
        Ok(messages)
    }

    fn load_editable(&self) -> Result<Vec<Message>> {
        self.read_messages(&self.path())
    }

    fn load_recent(&self) -> Result<Vec<Message>> {
        let path = self.recent_path();
        if !path.is_file() {
            return Ok(Vec::new());
        }
        self.read_messages(&path)
    }

    fn load(&self) -> Result<Vec<Message>> {
        let mut messages = self.load_editable()?;
        messages.extend(self.load_recent()?);
        validate_messages(&messages)?;
        Ok(messages)
    }
}

fn title_from_prompt(text: &str) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    first
        .chars()
        .take(80)
        .collect::<String>()
        .trim()
        .to_string()
}

fn git_branch(cwd: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if branch.is_empty() || branch == "HEAD" {
        None
    } else {
        Some(branch)
    }
}

struct TurnContext<'a> {
    client: &'a dyn ChatClient,
    info: &'a SessionInfo,
    transcript: &'a Transcript,
    prefix: &'a StablePrefix,
    model_catalog: Option<&'a SharedCatalog>,
    settings: &'a AgentSettings,
    events: &'a Events,
    store: Option<&'a SessionStore>,
}

async fn resolve_context_limit(
    client: &dyn ChatClient,
    model_id: &str,
    fallback: Option<u32>,
) -> Option<u32> {
    let Ok(Ok(models)) = tokio::time::timeout(Duration::from_secs(3), client.list_models()).await
    else {
        return fallback;
    };
    pick_context_limit(model_id, &models, fallback)
}

fn pick_context_limit(
    model_id: &str,
    models: &[ante_llm::types::ModelSpec],
    fallback: Option<u32>,
) -> Option<u32> {
    models
        .iter()
        .find(|model| model.id == model_id)
        .and_then(|model| model.context_limit)
        .filter(|limit| *limit > 0)
        .or(fallback)
}

fn context_window(limit_tokens: Option<u32>, used_tokens: u32) -> Option<ContextWindow> {
    limit_tokens
        .filter(|limit| *limit > 0)
        .map(|limit_tokens| ContextWindow {
            used_tokens,
            limit_tokens,
        })
}

const MIN_OUTPUT_TOKENS: u64 = 1024;
const CONTEXT_WARNING_PERCENT: u64 = 75;

fn estimate_text_tokens(text: &str) -> u64 {
    let mut ascii = 0u64;
    let mut other = 0u64;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii = ascii.saturating_add(1);
        } else {
            other = other.saturating_add(1);
        }
    }
    ascii.div_ceil(3).saturating_add(other.saturating_mul(2))
}

fn estimate_serialized_tokens<T: serde::Serialize>(value: &T) -> u64 {
    serde_json::to_string(value).map_or(0, |text| estimate_text_tokens(&text))
}

fn estimate_message_tokens(message: &Message) -> u64 {
    estimate_serialized_tokens(message).saturating_add(4)
}

fn estimate_request_tokens(request: &ChatRequest) -> u64 {
    let system: u64 = request
        .system
        .iter()
        .map(|block| estimate_text_tokens(block).saturating_add(4))
        .sum();
    let tools: u64 = request
        .tools
        .iter()
        .map(|tool| estimate_serialized_tokens(tool).saturating_add(4))
        .sum();
    let messages: u64 = request
        .messages
        .iter()
        .map(|message| estimate_message_tokens(message))
        .sum();
    system
        .saturating_add(tools)
        .saturating_add(messages)
        .saturating_add(16)
}

fn fit_request_to_context(mut request: ChatRequest, context_limit: Option<u32>) -> ChatRequest {
    let Some(limit) = context_limit.filter(|limit| *limit > 0) else {
        return request;
    };
    let input_tokens = estimate_request_tokens(&request);
    let desired_output = request
        .max_tokens
        .map_or(u64::from(ante_llm::DEFAULT_MAX_TOKENS), u64::from);
    let available_output = u64::from(limit).saturating_sub(input_tokens);

    // This estimate is advisory. Do not reject the request or reduce output to
    // an unusable size when the estimate says that little room remains.
    if available_output >= MIN_OUTPUT_TOKENS {
        let clamped_output = desired_output.min(available_output);
        request.max_tokens = Some(u32::try_from(clamped_output).unwrap_or(u32::MAX));
    }
    request
}

fn estimate_next_input_tokens(
    prefix: &StablePrefix,
    model: &ante_llm::types::ModelSpec,
    messages: &[Message],
    recent_messages: usize,
    sent_request_estimate: u64,
    provider_input_tokens: u32,
) -> u64 {
    let (editable, recent) = split_editable_and_recent(messages, recent_messages);
    let next_request = assemble_request(prefix, model, editable, recent);
    let next_estimate = estimate_request_tokens(&next_request);
    if sent_request_estimate == 0 || provider_input_tokens == 0 {
        return next_estimate;
    }
    next_estimate
        .saturating_mul(u64::from(provider_input_tokens))
        .saturating_div(sent_request_estimate)
}

struct Meter {
    started_at: Instant,
    turn: u64,
    input_tokens: u64,
    cached_tokens: u64,
    output_tokens: u64,
    estimated_cost_usd: Option<f64>,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            started_at: Instant::now(),
            turn: 0,
            input_tokens: 0,
            cached_tokens: 0,
            output_tokens: 0,
            estimated_cost_usd: Some(0.0),
        }
    }
}

impl Meter {
    fn record_turn(
        &mut self,
        usage: Usage,
        context_usage: Usage,
        context_limit: Option<u32>,
        cost: Option<&crate::models_dev::Cost>,
        next_input_estimate: Option<u64>,
    ) -> Message {
        self.turn += 1;
        self.input_tokens += u64::from(usage.input_tokens);
        self.cached_tokens += u64::from(usage.cache_read_tokens.unwrap_or_default());
        self.output_tokens += u64::from(usage.output_tokens);
        if let Some(total) = &mut self.estimated_cost_usd {
            if let Some(turn_cost) = cost.and_then(|cost| cost.estimate_usd(usage)) {
                let sum = *total + turn_cost;
                self.estimated_cost_usd = sum.is_finite().then_some(sum);
            } else {
                self.estimated_cost_usd = None;
            }
        }
        let cost = self.estimated_cost_usd.map_or_else(
            || "unknown".to_string(),
            |value| format!("${value:.4} estimated"),
        );
        let mut context = match context_usage.total() {
            0 => "unknown".to_string(),
            tokens => tokens.to_string(),
        };
        if let Some(limit) = context_limit.filter(|limit| *limit > 0) {
            let _ = write!(context, " / {limit}");
        }
        let next = next_input_estimate.map_or_else(
            || "next ~unknown".to_string(),
            |tokens| format!("next ~{tokens}"),
        );
        let warning = context_limit
            .filter(|limit| *limit > 0)
            .filter(|limit| {
                next_input_estimate.is_some_and(|tokens| {
                    tokens.saturating_add(MIN_OUTPUT_TOKENS).saturating_mul(100)
                        >= u64::from(*limit).saturating_mul(CONTEXT_WARNING_PERCENT)
                })
            })
            .map_or_else(String::new, |_| {
                " | Context near limit: decide whether to shorten $FREEHAND_TRANSCRIPT".to_string()
            });
        Message::system(format!(
            "[harness] turn {} | context {context} tokens | total in {} (cached {}) out {} | cost {cost} | {:.1} min elapsed | {next} tokens estimated for next request{warning}",
            self.turn,
            self.input_tokens,
            self.cached_tokens,
            self.output_tokens,
            self.started_at.elapsed().as_secs_f64() / 60.0,
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn save_step(
    transcript: &Transcript,
    store: Option<&SessionStore>,
    session_id: Id,
    messages: &mut Vec<Message>,
    persisted_len: &mut usize,
    committed: &mut Vec<Message>,
    added: Vec<Message>,
    edited: Option<Vec<Message>>,
) -> Result<()> {
    let replaced = edited.is_some();
    if let Some(store) = store {
        let mut next_messages = match edited {
            Some(edited) => edited,
            None => messages.clone(),
        };
        next_messages.extend(added);
        transcript.save(&next_messages)?;
        let persisted = if replaced {
            store.record_replace(&session_id, &next_messages, ReplaceReason::ModelEdit)
        } else {
            store.append_messages(&session_id, &next_messages[*persisted_len..])
        };
        if let Err(error) = persisted {
            let _ = transcript.save(messages);
            return Err(error);
        }
        *messages = next_messages;
        *persisted_len = messages.len();
        committed.clone_from(messages);
        return Ok(());
    }
    if let Some(edited) = edited {
        *messages = edited;
    }
    messages.extend(added);
    transcript.save(messages)?;
    *persisted_len = messages.len();
    committed.clone_from(messages);
    Ok(())
}

async fn run_tool_calls(
    reply: &Message,
    transcript: &Transcript,
    cwd: &Path,
    id: Id,
    events: &Events,
    settings: &AgentSettings,
) -> (Vec<ContentPart>, bool) {
    let mut results = Vec::new();
    let mut ran_tool = false;
    for call in reply.content.tool_uses() {
        ran_tool = true;
        let outcome = bash(call, transcript, cwd, id, events, settings).await;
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
    (results, ran_tool)
}

fn drain_pending(pending: &Arc<Mutex<VecDeque<(Id, String)>>>) -> Vec<(Id, String)> {
    let mut queue = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    queue.drain(..).collect()
}

async fn stream_chat_with_retry(
    client: &dyn ChatClient,
    request: &ChatRequest,
    retry: &RetrySettings,
    events: &Events,
    id: Id,
) -> std::result::Result<ChatResponse, LlmError> {
    let max_retries = if retry.enabled { retry.max_retries } else { 0 };
    let mut attempt = 1u32;
    loop {
        let mut pending = Vec::new();
        let result = async {
            let stream = client.stream_chat(request.clone()).await?;
            streaming::collect(stream, |event| match event {
                StreamEvent::TextDelta(text) => {
                    pending.push(Evt::MessageDelta(text.clone()));
                }
                StreamEvent::ThinkingDelta { thinking, .. } if !thinking.is_empty() => {
                    pending.push(Evt::ThinkingDelta(thinking.clone()));
                }
                StreamEvent::ContentPart(ContentPart::Thinking { text, .. })
                    if !text.is_empty() =>
                {
                    pending.push(Evt::ThinkingDelta(text.clone()));
                }
                _ => {}
            })
            .await
            .into_result()
        }
        .await;
        match result {
            Ok(response) => {
                for event in pending {
                    emit(events, id, event);
                }
                return Ok(response);
            }
            Err(error) => {
                let Some(delay) = error
                    .retry_delay(attempt)
                    .filter(|_| attempt <= max_retries)
                else {
                    return Err(error);
                };
                emit(
                    events,
                    id,
                    Evt::Info(
                        format!("Retrying LLM request in {}s: {error}", delay.as_secs()).into(),
                    ),
                );
                tokio::time::sleep(delay).await;
                attempt = attempt.saturating_add(1);
            }
        }
    }
}

async fn run_turn(
    context: &TurnContext<'_>,
    meter: &mut Meter,
    text: String,
    id: Id,
    pending: &Arc<Mutex<VecDeque<(Id, String)>>>,
) -> Result<usize> {
    let mut committed = context.transcript.load()?;
    let result = run_turn_inner(context, meter, text, id, pending, &mut committed).await;
    if result.is_err() {
        context.transcript.save(&committed)?;
    }
    result
}

#[allow(clippy::too_many_lines)]
async fn run_turn_inner(
    context: &TurnContext<'_>,
    meter: &mut Meter,
    text: String,
    id: Id,
    pending: &Arc<Mutex<VecDeque<(Id, String)>>>,
    committed: &mut Vec<Message>,
) -> Result<usize> {
    let TurnContext {
        client,
        info,
        transcript,
        prefix,
        model_catalog,
        settings,
        events,
        store,
    } = context;
    let model_info = if let Some(catalog) = model_catalog {
        match crate::models_dev::load_shared(catalog).await {
            Ok(catalog) => catalog.find_model(
                &info.provider.id,
                settings.base_url.as_deref(),
                &info.model.id,
            ),
            Err(_) => None,
        }
    } else {
        None
    };
    let context_limit = info
        .model
        .context_limit
        .filter(|limit| Some(*limit) != settings.default_context_limit)
        .or_else(|| model_info.as_ref().and_then(|model| model.context_limit))
        .or(info.model.context_limit);
    let model_cost = model_info.and_then(|model| model.cost);
    let mut messages = transcript.load()?;
    let user_message = Message::user_text(text.clone());
    let mut persisted_len = messages.len();
    committed.clone_from(&messages);
    messages.push(user_message);
    // Keep the prompt in the temporary transcript while the model works. The
    // session store records it only when the step is saved.
    transcript.save(&messages)?;
    let mut recovery_used = false;
    let mut step = 1;
    while step <= settings.max_steps {
        let (editable, recent) =
            split_editable_and_recent(&messages, settings.context.recent_messages);
        let unbounded_request = assemble_request(prefix, &info.model, editable, recent);
        let sent_request_estimate = estimate_request_tokens(&unbounded_request);
        let request = fit_request_to_context(unbounded_request, context_limit);
        let response = match stream_chat_with_retry(*client, &request, &settings.retry, events, id)
            .await
        {
            Ok(response) => response,
            Err(error) if error.kind == LlmErrorKind::ContextOverflow && !recovery_used => {
                recovery_used = true;
                let Some((
                    edited,
                    usage,
                    context_usage,
                    recovery_request_estimate,
                    recovery_input_tokens,
                )) = recover_context_with_model(
                    *client,
                    prefix,
                    &info.model,
                    &messages,
                    &text,
                    context_limit,
                    transcript,
                    &info.cwd,
                    id,
                    events,
                    settings,
                )
                .await?
                else {
                    return Err(anyhow::anyhow!(
                        "Provider rejected the request because the context is too large. The model did not make a valid transcript edit with Bash. Original error: {error}"
                    ));
                };
                let context = context_window(context_limit, context_usage.total());
                emit(events, id, Evt::UsageUpdate { usage, context });
                emit(
                    events,
                    id,
                    Evt::Info(
                        "The model edited the transcript after the provider rejected the context size. Retrying the request."
                            .into(),
                    ),
                );
                let mut added = Vec::new();
                let mut projected = edited.clone();
                projected.push(Message::system("[harness] next request estimate".into()));
                let next_input_estimate = estimate_next_input_tokens(
                    prefix,
                    &info.model,
                    &projected,
                    settings.context.recent_messages,
                    recovery_request_estimate,
                    recovery_input_tokens,
                );
                added.push(meter.record_turn(
                    usage,
                    context_usage,
                    context_limit,
                    model_cost.as_ref(),
                    Some(next_input_estimate),
                ));
                save_step(
                    transcript,
                    *store,
                    info.session_id,
                    &mut messages,
                    &mut persisted_len,
                    committed,
                    added,
                    Some(edited),
                )?;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let usage = response.usage;
        let context = context_window(context_limit, usage.total());
        emit(events, id, Evt::UsageUpdate { usage, context });
        let reply = response.message;
        let text = reply.content.as_text();
        emit(events, id, Evt::AgentMessage(text));
        let (mut results, ran_tool) =
            run_tool_calls(&reply, transcript, &info.cwd, id, events, settings).await;
        // Accept only complete editable history. Keep recent context and the current step intact.
        let edited = if ran_tool {
            apply_edited_transcript(transcript, id, events, editable, recent, &mut results)
        } else {
            None
        };
        let queued_inputs = if ran_tool {
            drain_pending(pending)
        } else {
            Vec::new()
        };
        let done = results.is_empty() && queued_inputs.is_empty();
        let mut added = vec![reply];
        if !results.is_empty() {
            added.push(Message::user(Content::Parts(results)));
        }
        for (input_id, input_text) in queued_inputs {
            added.push(Message::user_text(input_text.clone()));
            emit(events, input_id, Evt::UserInput(input_text));
        }
        let mut projected = edited.clone().unwrap_or_else(|| messages.clone());
        projected.extend(added.iter().cloned());
        projected.push(Message::system("[harness] next request estimate".into()));
        let next_input_estimate = estimate_next_input_tokens(
            prefix,
            &info.model,
            &projected,
            settings.context.recent_messages,
            sent_request_estimate,
            usage.input_tokens,
        );
        added.push(meter.record_turn(
            usage,
            usage,
            context_limit,
            model_cost.as_ref(),
            Some(next_input_estimate),
        ));
        save_step(
            transcript,
            *store,
            info.session_id,
            &mut messages,
            &mut persisted_len,
            committed,
            added,
            edited,
        )?;
        if done {
            return Ok(step);
        }
        step += 1;
    }
    bail!("Stopped after {} model calls", settings.max_steps)
}

#[allow(clippy::too_many_arguments)]
async fn recover_context_with_model(
    client: &dyn ChatClient,
    prefix: &StablePrefix,
    model: &ante_llm::types::ModelSpec,
    messages: &[Message],
    task: &str,
    context_limit: Option<u32>,
    transcript: &Transcript,
    cwd: &Path,
    id: Id,
    events: &Events,
    settings: &AgentSettings,
) -> Result<Option<(Vec<Message>, Usage, Usage, u64, u32)>> {
    const MAX_RECOVERY_CALLS: usize = 3;
    let prompt = format!(
        "The provider rejected the previous request because it exceeded the model context window. This is a one-time recovery request. Inspect $FREEHAND_TRANSCRIPT with Bash. You decide whether to shorten or summarize older history so the original task can continue. Keep essential decisions and pair every tool call with its result. If you edit the file, write a valid JSON array. Use Bash to make the edit, then stop. Do not answer the task yet.\n\nOriginal task:\n{task}"
    );
    let mut recovery_messages = vec![Message::user_text(prompt)];
    let mut total_usage = Usage::default();
    for _ in 0..MAX_RECOVERY_CALLS {
        let mut request = prefix.base_request(model);
        for message in &recovery_messages {
            request = request.with_message(message.clone());
        }
        request.max_tokens = Some(256);
        let request = fit_request_to_context(request, context_limit);
        let request_estimate = estimate_request_tokens(&request);
        let response =
            match stream_chat_with_retry(client, &request, &settings.retry, events, id).await {
                Ok(response) => response,
                Err(error) if error.kind == LlmErrorKind::ContextOverflow => return Ok(None),
                Err(error) => return Err(error).context("The context recovery request failed"),
            };
        let last_usage = response.usage;
        let current_input_tokens = last_usage.input_tokens;
        total_usage += last_usage;
        let reply = response.message;
        emit(events, id, Evt::AgentMessage(reply.content.as_text()));
        let (mut results, ran_tool) =
            run_tool_calls(&reply, transcript, cwd, id, events, settings).await;
        if !ran_tool {
            return Ok(None);
        }
        let (prior_editable, prior_recent) =
            split_editable_and_recent(messages, settings.context.recent_messages);
        if let Some(mut edited) = apply_edited_transcript(
            transcript,
            id,
            events,
            prior_editable,
            prior_recent,
            &mut results,
        ) {
            let latest_user_message = messages.iter().rev().find(|message| {
                message.role == ante_llm::types::Role::User
                    && !message
                        .content
                        .parts()
                        .iter()
                        .any(|part| matches!(part, ContentPart::ToolResult(_)))
            });
            if let Some(latest_user_message) = latest_user_message
                && !edited.iter().any(|message| {
                    messages_equal(
                        std::slice::from_ref(message),
                        std::slice::from_ref(latest_user_message),
                    )
                })
            {
                let open_tool_result = edited.last().is_some_and(|message| {
                    message
                        .content
                        .parts()
                        .iter()
                        .any(|part| matches!(part, ContentPart::ToolResult(_)))
                });
                if open_tool_result {
                    return Ok(None);
                }
                edited.push(latest_user_message.clone());
            }
            validate_messages(&edited)?;
            return Ok(Some((
                edited,
                total_usage,
                last_usage,
                request_estimate,
                current_input_tokens,
            )));
        }
        recovery_messages.push(reply);
        recovery_messages.push(Message::user(Content::Parts(results)));
    }
    Ok(None)
}

fn messages_equal(left: &[Message], right: &[Message]) -> bool {
    match (serde_json::to_vec(left), serde_json::to_vec(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn apply_edited_transcript(
    transcript: &Transcript,
    id: Id,
    events: &Events,
    prior_editable: &[Message],
    prior_recent: &[Message],
    results: &mut [ContentPart],
) -> Option<Vec<Message>> {
    match transcript.load_editable() {
        Ok(mut edited) if !messages_equal(&edited, prior_editable) => {
            edited.extend(prior_recent.iter().cloned());
            Some(edited)
        }
        Ok(_) => None,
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

fn stream_output(bytes: &[u8], head_bytes: usize, omitted_bytes: usize) -> String {
    let head = head_bytes.min(bytes.len());
    if omitted_bytes == 0 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    format!(
        "{}\n...[truncated {omitted_bytes} bytes]...\n{}",
        String::from_utf8_lossy(&bytes[..head]),
        String::from_utf8_lossy(&bytes[head..])
    )
}

fn format_bash_output(output: &ante_exec::RunOutput) -> String {
    let stdout = stream_output(
        &output.stdout,
        output.stdout_head_bytes,
        output.stdout_omitted_bytes,
    );
    let stderr = stream_output(
        &output.stderr,
        output.stderr_head_bytes,
        output.stderr_omitted_bytes,
    );
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("stdout:\n{stdout}"),
        (true, false) => format!("stderr:\n{stderr}"),
        (false, false) => format!("stdout:\n{stdout}\nstderr:\n{stderr}"),
    }
}

async fn bash(
    call: &ToolUse,
    transcript: &Transcript,
    cwd: &Path,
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
    let cwd = if cwd.as_os_str().is_empty() {
        Path::new(".")
    } else {
        cwd
    };
    let output = run_with_timeout(
        CommandOptions::new("bash", cwd)
            .args(["-c", command])
            .env("FREEHAND_TRANSCRIPT", transcript.path().to_string_lossy())
            .no_stdin(),
        settings.bash_timeout,
        settings.bash_output_bytes,
    )
    .await?;
    let text = format_bash_output(&output);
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
    use ante_llm::types::Role;

    fn empty_pending() -> Arc<Mutex<VecDeque<(Id, String)>>> {
        Arc::new(Mutex::new(VecDeque::new()))
    }
    use ante_llm::{
        error::{LlmError, LlmErrorKind},
        types::{ChatRequest, ChatResponseStream},
    };
    use anyhow::bail;
    use std::sync::Mutex;

    fn test_agent_settings(
        transcript: &Transcript,
        recent_messages: usize,
    ) -> Result<(AgentSettings, StablePrefix)> {
        let context = ContextSettings::builder()
            .recent_messages(recent_messages)
            .global_agents(
                crate::settings::GlobalAgentsSettings::builder()
                    .enabled(false)
                    .build(),
            )
            .project_agents(
                crate::settings::ProjectAgentsSettings::builder()
                    .enabled(false)
                    .build(),
            )
            .build();
        let settings = AgentSettings {
            base_url: None,
            default_context_limit: None,
            fallback_system_prompt: "test".into(),
            context,
            max_steps: 4,
            bash_timeout: Duration::from_secs(30),
            bash_output_bytes: 32 * 1024,
            skills: Arc::new(SkillCatalog::default()),
            retry: RetrySettings::default(),
        };
        let prefix = StablePrefix::build(&PrefixInputs {
            cwd: Path::new("."),
            transcript_path: &transcript.path(),
            fallback_system_prompt: &settings.fallback_system_prompt,
            context: &settings.context,
            skills: settings.skills.as_ref(),
        })?;
        Ok((settings, prefix))
    }

    struct OverflowEditModel {
        requests: Mutex<Vec<ChatRequest>>,
        edit_command: Option<String>,
    }

    #[async_trait::async_trait]
    impl ChatClient for OverflowEditModel {
        async fn stream_chat(&self, request: ChatRequest) -> Result<ChatResponseStream, LlmError> {
            let index = {
                let mut requests = self
                    .requests
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                requests.push(request);
                requests.len()
            };
            if index == 1 {
                return Err(LlmError::message(
                    LlmErrorKind::ContextOverflow,
                    "provider rejected oversized input",
                ));
            }
            if index == 2
                && let Some(command) = &self.edit_command
            {
                return Ok(Box::pin(futures_util::stream::iter([
                    Ok(StreamEvent::ToolUse(ToolUse::new(
                        "recover-1",
                        "Bash",
                        json!({"command": command}),
                    ))),
                    Ok(StreamEvent::MessageStop {
                        usage: Usage::new(300, 10),
                        stop_reason: None,
                    }),
                ])));
            }
            Ok(Box::pin(futures_util::stream::iter([
                Ok(StreamEvent::TextDelta("done".into())),
                Ok(StreamEvent::MessageStop {
                    usage: Usage::new(200, 10),
                    stop_reason: None,
                }),
            ])))
        }
    }

    #[tokio::test]
    async fn provider_overflow_lets_the_model_edit_before_one_retry() -> Result<()> {
        let transcript = Transcript::new(1024 * 1024, 0)?;
        let original = vec![
            Message::user_text("obsolete context".into()),
            Message::model("obsolete answer".into()),
        ];
        transcript.save(&original)?;
        let summary = vec![
            Message::user_text("summary".into()),
            Message::model("summary reply".into()),
        ];
        let json = serde_json::to_string(&summary)?;
        let command = format!("printf '%s' '{json}' > \"$FREEHAND_TRANSCRIPT\"");
        let client = OverflowEditModel {
            requests: Mutex::default(),
            edit_command: Some(command),
        };
        let info = SessionInfo {
            model: test_model(100, 256),
            ..SessionInfo::default()
        };
        let (events, _rx) = mpsc::unbounded_channel();
        let (mut settings, prefix) = test_agent_settings(&transcript, 0)?;
        settings.retry.enabled = false;
        let context = TurnContext {
            client: &client,
            info: &info,
            transcript: &transcript,
            prefix: &prefix,
            model_catalog: None,
            settings: &settings,
            events: &events,
            store: None,
        };
        let result = run_turn(
            &context,
            &mut Meter::default(),
            "current task".into(),
            Id::op(),
            &empty_pending(),
        )
        .await;
        assert!(result.is_ok());
        let requests = client
            .requests
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 3);
        assert!(
            requests[0]
                .messages
                .iter()
                .any(|message| message.content.as_text().contains("current task"))
        );
        assert_eq!(requests[1].messages.len(), 1);
        assert!(
            requests[1].messages[0]
                .content
                .as_text()
                .contains("exceeded the model context window")
        );
        assert!(
            requests[2]
                .messages
                .iter()
                .any(|message| message.content.as_text().contains("summary"))
        );
        assert!(
            requests[2]
                .messages
                .iter()
                .any(|message| message.content.as_text().contains("current task"))
        );
        let saved = transcript.load()?;
        assert!(
            saved
                .iter()
                .any(|message| message.content.as_text().contains("current task"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn provider_overflow_without_model_edit_fails_once() -> Result<()> {
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let client = OverflowEditModel {
            requests: Mutex::default(),
            edit_command: None,
        };
        let (events, _rx) = mpsc::unbounded_channel();
        let (mut settings, prefix) = test_agent_settings(&transcript, 0)?;
        settings.retry.enabled = false;
        let context = TurnContext {
            client: &client,
            info: &SessionInfo::default(),
            transcript: &transcript,
            prefix: &prefix,
            model_catalog: None,
            settings: &settings,
            events: &events,
            store: None,
        };
        let result = run_turn(
            &context,
            &mut Meter::default(),
            "current task".into(),
            Id::op(),
            &empty_pending(),
        )
        .await;
        assert!(result.is_err());
        let requests = client
            .requests
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 2);
        assert!(transcript.load()?.is_empty());
        Ok(())
    }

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
                    usage: Usage {
                        input_tokens: if requests.len() == 1 { 100 } else { 120 },
                        output_tokens: 20,
                        cache_read_tokens: Some(50),
                        ..Usage::default()
                    },
                    stop_reason: None,
                }),
            ])))
        }
    }

    async fn simulate_with_events(command: String) -> Result<(ChatRequest, Vec<EventMsg>)> {
        let client = FakeModel {
            command,
            requests: Mutex::default(),
        };
        let mut info = SessionInfo::default();
        info.model.context_limit = Some(200_000);
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[
            Message::model("obsolete history".into()),
            Message::system("[harness] turn 1 | context 30 tokens | total in 20 (cached 0) out 10 | cost unknown | 0.1 min elapsed | next ~unknown tokens estimated for next request".into()),
        ])?;
        let (events, mut rx) = mpsc::unbounded_channel();
        let (settings, prefix) = test_agent_settings(&transcript, 0)?;
        let context = TurnContext {
            client: &client,
            info: &info,
            transcript: &transcript,
            prefix: &prefix,
            model_catalog: None,
            settings: &settings,
            events: &events,
            store: None,
        };
        let pending = empty_pending();
        run_turn(
            &context,
            &mut Meter::default(),
            "task".into(),
            Id::op(),
            &pending,
        )
        .await?;
        drop(events);
        let mut emitted = Vec::new();
        while let Some(msg) = rx.recv().await {
            emitted.push(msg);
        }
        let saved = transcript.load()?;
        assert_eq!(saved[saved.len() - 2].content.as_text(), "done");
        let last = saved.last().context("transcript has a last message")?;
        assert_eq!(last.role, Role::System);
        assert!(last.content.as_text().starts_with(
            "[harness] turn 2 | context 140 / 200000 tokens | total in 220 (cached 100) out 40 | cost unknown | "
        ));
        let mut requests = client
            .requests
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let last_request = requests.pop().context("model sent a request")?;
        Ok((last_request, emitted))
    }

    async fn simulate(command: String) -> Result<ChatRequest> {
        let (request, _) = simulate_with_events(command).await?;
        Ok(request)
    }

    #[tokio::test]
    async fn model_edit_replaces_history_before_next_request() -> Result<()> {
        let replacement = Message::user_text("short version".into());
        let json = serde_json::to_string(&[&replacement])?;
        let next = simulate(format!("printf '%s' '{json}' > \"$FREEHAND_TRANSCRIPT\"")).await?;
        assert_eq!(next.messages.len(), 4);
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
        let note = &next.messages[3];
        assert_eq!(note.role, Role::System);
        assert!(note.content.as_text().starts_with(
            "[harness] turn 1 | context 120 / 200000 tokens | total in 100 (cached 50) out 20 | cost unknown | "
        ));
        Ok(())
    }

    #[tokio::test]
    async fn invalid_edit_keeps_the_last_valid_history() -> Result<()> {
        let next = simulate("echo invalid > \"$FREEHAND_TRANSCRIPT\"".into()).await?;
        assert_eq!(next.messages[0].content.as_text(), "obsolete history");
        assert_eq!(next.messages[2].content.as_text(), "task");
        let Some(part) = next.messages[4].content.parts().first() else {
            bail!("missing tool result");
        };
        assert!(
            matches!(part, ContentPart::ToolResult(result) if result.is_error && result.content.as_text().contains("edit rejected"))
        );
        Ok(())
    }
    #[tokio::test]
    async fn queued_steer_is_sent_after_tool_call() -> Result<()> {
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let client = FakeModel {
            command: "sleep 0.1 && echo tool output".into(),
            requests: Mutex::default(),
        };
        let info = SessionInfo::default();
        let (settings, prefix) = test_agent_settings(&transcript, 0)?;
        let (events, mut rx) = mpsc::unbounded_channel();
        let (ops_tx, mut ops_rx) = mpsc::channel(4);
        let steer_tx = ops_tx.clone();
        let steer_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = steer_tx
                .send(ante_protocol_shape::op_msg(Op::Steer(
                    "queued guidance".into(),
                )))
                .await;
        });
        let context = TurnContext {
            client: &client,
            info: &info,
            transcript: &transcript,
            prefix: &prefix,
            model_catalog: None,
            settings: &settings,
            events: &events,
            store: None,
        };
        let leftover = handle_user_turn(
            &context,
            &mut Meter::default(),
            "task".into(),
            Id::op(),
            &mut ops_rx,
        )
        .await;
        let leftover = leftover.ok_or_else(|| anyhow::anyhow!("turn should keep running"))?;
        assert!(leftover.is_empty());
        steer_task.await?;
        drop(events);
        let mut emitted = Vec::new();
        while let Some(msg) = rx.recv().await {
            emitted.push(msg);
        }
        assert!(emitted.iter().any(|msg| matches!(
            &msg.event,
            Evt::UserInput(text) if text == "queued guidance"
        )));

        let requests = client
            .requests
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 2);
        let second = requests
            .get(1)
            .ok_or_else(|| anyhow::anyhow!("missing second request"))?;
        let guidance = second
            .messages
            .iter()
            .position(|message| {
                message.role == Role::User && message.content.as_text() == "queued guidance"
            })
            .ok_or_else(|| anyhow::anyhow!("missing queued guidance in next request"))?;
        let tool_result = second
            .messages
            .iter()
            .position(|message| {
                message
                    .content
                    .parts()
                    .iter()
                    .any(|part| matches!(part, ContentPart::ToolResult(_)))
            })
            .ok_or_else(|| anyhow::anyhow!("missing tool result in next request"))?;
        assert!(guidance > tool_result);
        Ok(())
    }

    #[tokio::test]
    async fn queued_steer_cancel_removes_only_the_targeted_item() -> Result<()> {
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let client = FakeModel {
            command: "sleep 0.1 && echo tool output".into(),
            requests: Mutex::default(),
        };
        let info = SessionInfo::default();
        let (settings, prefix) = test_agent_settings(&transcript, 0)?;
        let (events, mut rx) = mpsc::unbounded_channel();
        let (ops_tx, mut ops_rx) = mpsc::channel(4);
        let steer_tx = ops_tx.clone();
        let steer_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let first = ante_protocol_shape::op_msg(Op::Steer("duplicate".into()));
            let first_id = first.id;
            let second = ante_protocol_shape::op_msg(Op::Steer("duplicate".into()));
            let second_id = second.id;
            let _ = steer_tx.send(first).await;
            let _ = steer_tx.send(second).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = steer_tx
                .send(ante_protocol_shape::op_msg(Op::Steer(
                    crate::encode_cancel_steer(&[first_id]),
                )))
                .await;
            (first_id, second_id)
        });
        let context = TurnContext {
            client: &client,
            info: &info,
            transcript: &transcript,
            prefix: &prefix,
            model_catalog: None,
            settings: &settings,
            events: &events,
            store: None,
        };
        let leftover = handle_user_turn(
            &context,
            &mut Meter::default(),
            "task".into(),
            Id::op(),
            &mut ops_rx,
        )
        .await;
        let leftover = leftover.ok_or_else(|| anyhow::anyhow!("turn should keep running"))?;
        let (first_id, second_id) = steer_task.await?;
        assert!(leftover.is_empty());
        drop(events);
        let mut emitted = Vec::new();
        while let Some(msg) = rx.recv().await {
            emitted.push(msg);
        }
        let user_inputs: Vec<_> = emitted
            .iter()
            .filter(|msg| matches!(&msg.event, Evt::UserInput(text) if text == "duplicate"))
            .collect();
        assert_eq!(user_inputs.len(), 1);
        assert_eq!(user_inputs[0].parent, Some(second_id));
        assert_ne!(user_inputs[0].parent, Some(first_id));
        Ok(())
    }

    #[tokio::test]
    async fn normal_steps_write_append_records() -> Result<()> {
        use crate::session_store::SessionStoreConfig;

        let temp = TempDir::new()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(temp.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1024 * 1024,
        })?);
        let info = SessionInfo {
            session_id: Id::ses(),
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
        store.create_session(SessionMeta {
            id: info.session_id,
            created_at: Utc::now(),
            cwd: info.cwd.clone(),
            git_branch: None,
            provider: "p".into(),
            model: "m".into(),
            effort: None,
            title: None,
        })?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let client = FakeModel {
            command: "echo hi".into(),
            requests: Mutex::default(),
        };
        let (events, _rx) = mpsc::unbounded_channel();
        let (settings, prefix) = test_agent_settings(&transcript, 0)?;
        let context = TurnContext {
            client: &client,
            info: &info,
            transcript: &transcript,
            prefix: &prefix,
            model_catalog: None,
            settings: &settings,
            events: &events,
            store: Some(&store),
        };
        let pending = empty_pending();
        run_turn(
            &context,
            &mut Meter::default(),
            "task".into(),
            Id::op(),
            &pending,
        )
        .await?;

        let saved = transcript.load()?;
        let loaded = store.load_transcript(&info.session_id)?;
        assert_eq!(
            serde_json::to_value(&loaded.messages)?,
            serde_json::to_value(&saved)?
        );
        let mut raw = Vec::new();
        store.export(
            &info.session_id,
            crate::session_store::ExportFormat::Jsonl,
            &mut raw,
        )?;
        let raw = String::from_utf8(raw)?;
        assert!(raw.contains("\"type\":\"append\""));
        assert!(!raw.contains("\"type\":\"replace\""));
        Ok(())
    }

    struct ModelCatalogClient {
        models: Vec<ante_llm::types::ModelSpec>,
    }

    #[async_trait::async_trait]
    impl ChatClient for ModelCatalogClient {
        async fn stream_chat(&self, _: ChatRequest) -> Result<ChatResponseStream, LlmError> {
            Err(LlmError::message(
                ante_llm::error::LlmErrorKind::InvalidRequest,
                "not used",
            ))
        }

        async fn list_models(&self) -> Result<Vec<ante_llm::types::ModelSpec>, LlmError> {
            Ok(self.models.clone())
        }
    }

    #[tokio::test]
    async fn fetches_context_limit_from_provider_list_models() {
        let client = ModelCatalogClient {
            models: vec![ante_llm::types::ModelSpec {
                id: "chosen".into(),
                context_limit: Some(1_000_000),
                ..Default::default()
            }],
        };
        assert_eq!(
            resolve_context_limit(&client, "chosen", Some(200_000)).await,
            Some(1_000_000)
        );
        assert_eq!(
            resolve_context_limit(&client, "missing", Some(200_000)).await,
            Some(200_000)
        );
    }

    #[test]
    fn context_limit_prefers_provider_model_listing() {
        let models = vec![
            ante_llm::types::ModelSpec {
                id: "other".into(),
                context_limit: Some(64_000),
                ..Default::default()
            },
            ante_llm::types::ModelSpec {
                id: "chosen".into(),
                context_limit: Some(1_000_000),
                ..Default::default()
            },
        ];
        assert_eq!(
            pick_context_limit("chosen", &models, Some(200_000)),
            Some(1_000_000)
        );
        assert_eq!(
            pick_context_limit("missing", &models, Some(200_000)),
            Some(200_000)
        );
        assert_eq!(
            pick_context_limit("other", &models, Some(200_000)),
            Some(64_000)
        );
    }

    #[test]
    fn meter_accumulates_estimated_cost_in_valid_notes() -> Result<()> {
        let cost = serde_json::from_str(r#"{"input": 2, "output": 5}"#)?;
        let mut meter = Meter::default();
        let usage = Usage::new(1000, 1000);
        meter.record_turn(usage, usage, Some(128_000), Some(&cost), Some(10_000));
        let note = meter.record_turn(usage, usage, Some(128_000), Some(&cost), Some(10_000));
        assert!(note.content.as_text().contains("cost $0.0140 estimated"));
        validate_messages(&[note])
    }

    #[test]
    fn meter_warns_from_approximate_next_request_estimate() {
        let mut meter = Meter::default();
        let note = meter.record_turn(
            Usage::new(100, 20),
            Usage::new(100, 20),
            Some(10_000),
            None,
            Some(8_000),
        );
        let text = note.content.as_text();
        assert!(text.contains("context 120 / 10000 tokens"));
        assert!(text.contains("next ~8000 tokens estimated for next request"));
        assert!(text.contains("decide whether to shorten $FREEHAND_TRANSCRIPT"));
    }

    #[test]
    fn context_window_uses_usage_and_model_limit() {
        assert_eq!(
            context_window(Some(200_000), 42_000),
            Some(ContextWindow {
                used_tokens: 42_000,
                limit_tokens: 200_000,
            })
        );
        assert!(context_window(None, 42_000).is_none());
        assert!(context_window(Some(0), 42_000).is_none());
    }

    fn test_model(context_limit: u32, max_tokens: u32) -> ante_llm::types::ModelSpec {
        ante_llm::types::ModelSpec {
            id: "test-model".into(),
            context_limit: Some(context_limit),
            max_tokens: Some(max_tokens),
            ..Default::default()
        }
    }

    #[test]
    fn context_estimate_clamps_output_only_when_it_leaves_a_usable_budget() -> Result<()> {
        let transcript = Transcript::new(1024 * 1024, 0)?;
        let (_, prefix) = test_agent_settings(&transcript, 0)?;
        let model = test_model(20_000, 19_000);
        let request = assemble_request(&prefix, &model, &[Message::user_text("hello".into())], &[]);
        let fitted = fit_request_to_context(request, Some(5_000));
        let input = estimate_request_tokens(&fitted);
        let output = u64::from(fitted.max_tokens.context("max_tokens set")?);
        assert!(input.saturating_add(output) <= 5_000);
        assert!(output < 19_000);

        let oversized = assemble_request(
            &prefix,
            &model,
            &[Message::user_text("x".repeat(100_000))],
            &[],
        );
        let fitted = fit_request_to_context(oversized, Some(20_000));
        assert_eq!(fitted.max_tokens, Some(19_000));
        Ok(())
    }

    #[tokio::test]
    async fn estimated_oversized_history_is_sent_without_harness_compaction() -> Result<()> {
        let client = FakeModel {
            command: "true".into(),
            requests: Mutex::default(),
        };
        let info = SessionInfo {
            model: test_model(800, 256),
            ..SessionInfo::default()
        };
        let transcript = Transcript::new(1024 * 1024, 2)?;
        let original = vec![
            Message::user_text("x".repeat(3000)),
            Message::model("recent".into()),
        ];
        transcript.save(&original)?;
        let (events, _rx) = mpsc::unbounded_channel();
        let (settings, prefix) = test_agent_settings(&transcript, 2)?;
        let context = TurnContext {
            client: &client,
            info: &info,
            transcript: &transcript,
            prefix: &prefix,
            model_catalog: None,
            settings: &settings,
            events: &events,
            store: None,
        };
        let result = run_turn(
            &context,
            &mut Meter::default(),
            "task".into(),
            Id::op(),
            &empty_pending(),
        )
        .await;
        assert!(result.is_ok());
        let saved = transcript.load()?;
        assert!(
            saved
                .iter()
                .any(|message| message.content.as_text() == "task")
        );
        let requests = client
            .requests
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!requests.is_empty());
        assert!(requests[0].messages.len() > original.len());
        Ok(())
    }

    #[test]
    fn start_session_does_not_persist_until_first_prompt() -> Result<()> {
        use crate::session_store::{ListFilter, SessionStoreConfig};

        let temp = TempDir::new()?;
        let store = SessionStore::open(SessionStoreConfig {
            dir: Some(temp.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1024 * 1024,
        })?;
        let mut info = SessionInfo {
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
        let transcript = Transcript::new(1024 * 1024, 0)?;
        let (events, _rx) = mpsc::unbounded_channel();
        start_session(&mut info, &transcript, &events, Id::op());
        assert!(store.list_sessions(&ListFilter::default())?.is_empty());

        let mut persisted = false;
        prepare_user_turn(Some(&store), &mut info, &mut persisted, "first prompt")
            .map_err(anyhow::Error::msg)?;
        assert!(persisted);
        assert!(store.list_sessions(&ListFilter::default())?.is_empty());
        store.append_messages(
            &info.session_id,
            &[Message::user_text("first prompt".into())],
        )?;
        let sessions = store.list_sessions(&ListFilter::default())?;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, info.session_id);
        Ok(())
    }

    #[test]
    fn resume_keeps_active_provider_model_and_cwd() -> Result<()> {
        use crate::session_store::SessionStoreConfig;

        let temp = TempDir::new()?;
        let store = SessionStore::open(SessionStoreConfig {
            dir: Some(temp.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1024 * 1024,
        })?;
        let saved_id = Id::ses();
        store.create_session(SessionMeta {
            id: saved_id,
            created_at: Utc::now(),
            cwd: PathBuf::from("/saved/cwd"),
            git_branch: Some("saved".into()),
            provider: "saved-provider".into(),
            model: "saved-model".into(),
            effort: None,
            title: Some("Saved title".into()),
        })?;
        store.append_messages(&saved_id, &[Message::user_text("saved prompt".into())])?;
        let mut info = SessionInfo {
            cwd: PathBuf::from("/active/cwd"),
            ..SessionInfo::default()
        };
        info.provider.id = "active-provider".into();
        info.model.id = "active-model".into();
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let (events, _rx) = mpsc::unbounded_channel();
        let resumed = resume_session(
            saved_id,
            &mut info,
            &transcript,
            Some(&store),
            &events,
            Id::op(),
        );
        assert!(resumed);
        assert_eq!(info.session_id, saved_id);
        assert_eq!(info.title.as_deref(), Some("Saved title"));
        assert_eq!(info.provider.id, "active-provider");
        assert_eq!(info.model.id, "active-model");
        assert_eq!(info.cwd, PathBuf::from("/active/cwd"));
        assert_eq!(transcript.load()?[0].content.as_text(), "saved prompt");
        Ok(())
    }

    #[tokio::test]
    async fn model_edit_persists_reloaded_session_store_transcript() -> Result<()> {
        use crate::session_store::SessionStoreConfig;

        let temp = TempDir::new()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(temp.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1024 * 1024,
        })?);
        let info = SessionInfo {
            session_id: Id::ses(),
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
        store.create_session(SessionMeta {
            id: info.session_id,
            created_at: Utc::now(),
            cwd: info.cwd.clone(),
            git_branch: None,
            provider: "test-provider".into(),
            model: "test-model".into(),
            effort: None,
            title: None,
        })?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let replacement = Message::user_text("short version".into());
        let json = serde_json::to_string(&[&replacement])?;
        let client = FakeModel {
            command: format!("printf '%s' '{json}' > \"$FREEHAND_TRANSCRIPT\""),
            requests: Mutex::default(),
        };
        let (events, _rx) = mpsc::unbounded_channel();
        let (settings, prefix) = test_agent_settings(&transcript, 0)?;
        let context = TurnContext {
            client: &client,
            info: &info,
            transcript: &transcript,
            prefix: &prefix,
            model_catalog: None,
            settings: &settings,
            events: &events,
            store: Some(&store),
        };
        let pending = empty_pending();
        run_turn(
            &context,
            &mut Meter::default(),
            "task".into(),
            Id::op(),
            &pending,
        )
        .await?;

        let saved = transcript.load()?;
        let loaded = store.load_transcript(&info.session_id)?;
        assert_eq!(loaded.messages.len(), saved.len());
        assert_eq!(
            serde_json::to_value(&loaded.messages)?,
            serde_json::to_value(&saved)?
        );
        assert_eq!(loaded.messages[0].content.as_text(), "short version");
        Ok(())
    }

    #[test]
    fn interrupt_restores_last_good_transcript() -> Result<()> {
        let transcript = Transcript::new(1024 * 1024, 0)?;
        let good = vec![Message::user_text("keep me".into())];
        transcript.save(&good)?;
        fs::write(transcript.path(), b"{broken")?;
        transcript.restore()?;
        let loaded = transcript.load()?;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].content.as_text(), "keep me");
        Ok(())
    }

    #[tokio::test]
    async fn update_session_switches_model_and_emits_session_updated() {
        let client = FakeModel {
            command: String::new(),
            requests: Mutex::default(),
        };
        let mut info = SessionInfo::default();
        info.model.id = "old-model".into();
        info.model.effort = Some(ante_protocol_shape::Effort::High);
        info.model.context_limit = Some(128_000);
        let (events, mut rx) = mpsc::unbounded_channel();

        update_session(
            SessionUpdate {
                model: Some(ante_protocol_shape::ModelSpec {
                    id: "new-model".into(),
                    context_limit: Some(256_000),
                    ..Default::default()
                }),
                ..Default::default()
            },
            &client,
            Some(200_000),
            None,
            false,
            &mut info,
            &events,
            Id::op(),
        )
        .await;

        assert_eq!(info.model.id, "new-model");
        assert_eq!(info.model.effort, None);
        assert_eq!(info.model.context_limit, Some(256_000));
        let received = rx.try_recv();
        assert!(matches!(
            received,
            Ok(EventMsg {
                event: Evt::SessionUpdated(updated),
                ..
            }) if updated.model.id == "new-model" && updated.model.context_limit == Some(256_000)
        ));
    }

    #[tokio::test]
    async fn update_session_renames_persisted_session_and_preserves_pre_turn_title() -> Result<()> {
        use crate::session_store::SessionStoreConfig;

        let dir = tempfile::tempdir()?;
        let store = SessionStore::open(SessionStoreConfig {
            dir: Some(dir.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1_048_576,
        })?;
        let client = FakeModel {
            command: String::new(),
            requests: Mutex::default(),
        };
        let (events, mut rx) = mpsc::unbounded_channel();
        let session_id = Id::ses();
        let mut info = SessionInfo {
            session_id,
            cwd: PathBuf::from("/tmp/project"),
            ..SessionInfo::default()
        };
        let mut persisted = false;

        // Rename before the first prompt.
        update_session(
            SessionUpdate {
                title: Some("  its very useful conversation  ".into()),
                ..Default::default()
            },
            &client,
            None,
            Some(&store),
            persisted,
            &mut info,
            &events,
            Id::op(),
        )
        .await;
        assert_eq!(info.title.as_deref(), Some("its very useful conversation"));
        let received = rx.try_recv();
        assert!(matches!(
            received,
            Ok(EventMsg {
                event: Evt::SessionUpdated(updated),
                ..
            }) if updated.title.as_deref() == Some("its very useful conversation")
        ));

        // First prompt persists the session and keeps the custom title.
        prepare_user_turn(Some(&store), &mut info, &mut persisted, "first prompt text")
            .map_err(anyhow::Error::msg)?;
        assert!(persisted);
        assert_eq!(info.title.as_deref(), Some("its very useful conversation"));
        assert_eq!(
            store.load_transcript(&session_id)?.title.as_deref(),
            Some("its very useful conversation")
        );

        // Rename again after persistence.
        update_session(
            SessionUpdate {
                title: Some("renamed after turn".into()),
                ..Default::default()
            },
            &client,
            None,
            Some(&store),
            persisted,
            &mut info,
            &events,
            Id::op(),
        )
        .await;
        assert_eq!(
            store.load_transcript(&session_id)?.title.as_deref(),
            Some("renamed after turn")
        );
        Ok(())
    }

    #[tokio::test]
    async fn recent_context_is_preserved_when_model_edits_editable_history() -> Result<()> {
        let replacement = Message::user_text("short summary".into());
        let json = serde_json::to_string(&[&replacement])?;
        let client = FakeModel {
            command: format!("printf '%s' '{json}' > \"$FREEHAND_TRANSCRIPT\""),
            requests: Mutex::default(),
        };
        let info = SessionInfo::default();
        let transcript = Transcript::new(1024 * 1024, 2)?;
        transcript.save(&[
            Message::user_text("old task".into()),
            Message::model("old answer".into()),
            Message::user_text("recent question".into()),
        ])?;
        let (events, _rx) = mpsc::unbounded_channel();
        let (settings, prefix) = test_agent_settings(&transcript, 2)?;
        let context = TurnContext {
            client: &client,
            info: &info,
            transcript: &transcript,
            prefix: &prefix,
            model_catalog: None,
            settings: &settings,
            events: &events,
            store: None,
        };

        let pending = empty_pending();
        run_turn(
            &context,
            &mut Meter::default(),
            "latest task".into(),
            Id::op(),
            &pending,
        )
        .await?;
        let requests = client
            .requests
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 2);
        // Stable prefix stays identical across steps.
        assert_eq!(requests[0].system, requests[1].system);
        assert_eq!(requests[0].tools.len(), requests[1].tools.len());
        assert_eq!(requests[0].cache_ttl, requests[1].cache_ttl);

        // Second request keeps edited history + preserved recent context + latest tool call/result.
        let next = &requests[1];
        assert_eq!(next.messages.len(), 6);
        assert_eq!(next.messages[0].content.as_text(), "short summary");
        assert_eq!(next.messages[1].content.as_text(), "recent question");
        assert_eq!(next.messages[2].content.as_text(), "latest task");
        assert!(next.messages[3].content.tool_uses().next().is_some());
        assert!(matches!(
            next.messages[4].content.parts().first(),
            Some(ContentPart::ToolResult(_))
        ));
        assert_eq!(next.messages[5].role, Role::System);
        assert!(
            next.messages[5]
                .content
                .as_text()
                .starts_with("[harness] turn 1")
        );
        Ok(())
    }

    #[test]
    fn prefix_is_built_lazily_and_summary_emits_only_on_first_input_of_new_session() -> Result<()> {
        let transcript = Transcript::new(1024 * 1024, 2)?;
        let mut info = SessionInfo {
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
        let (agent, _) = test_agent_settings(&transcript, 2)?;

        // start_session does not emit a prefix summary.
        let (events, mut rx) = mpsc::unbounded_channel();
        start_session(&mut info, &transcript, &events, Id::op());
        while let Ok(msg) = rx.try_recv() {
            if let Evt::Info(text) = msg.event {
                assert!(!text.to_string().starts_with("Context prefix"));
            }
        }

        // First input in a new session builds the prefix and emits the summary once.
        let mut session_prefix = None;
        let mut is_new_session = true;
        assert!(
            ensure_session_prefix(
                &mut session_prefix,
                &mut is_new_session,
                &info,
                &transcript,
                &agent,
                &events,
                Id::op(),
            )
            .is_some()
        );
        assert!(session_prefix.is_some());
        assert!(!is_new_session);
        let mut info_messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Evt::Info(text) = msg.event {
                info_messages.push(text.to_string());
            }
        }
        assert_eq!(
            info_messages
                .iter()
                .filter(|msg| msg.starts_with("Context prefix") && msg.contains("Tools: Bash"))
                .count(),
            1
        );

        // Second input reuses the cached prefix and does not emit the summary again.
        assert!(
            ensure_session_prefix(
                &mut session_prefix,
                &mut is_new_session,
                &info,
                &transcript,
                &agent,
                &events,
                Id::op(),
            )
            .is_some()
        );
        assert!(rx.try_recv().is_err());

        // Resumed session builds lazily without emitting the new-session summary.
        let mut resumed_prefix = None;
        let mut resumed_is_new = false;
        assert!(
            ensure_session_prefix(
                &mut resumed_prefix,
                &mut resumed_is_new,
                &info,
                &transcript,
                &agent,
                &events,
                Id::op(),
            )
            .is_some()
        );
        assert!(resumed_prefix.is_some());
        assert!(rx.try_recv().is_err());

        // Disabled option suppresses the summary even on a new session's first input.
        let mut disabled = agent;
        disabled.context.show_prefix_summary = false;
        let mut disabled_prefix = None;
        let mut disabled_is_new = true;
        assert!(
            ensure_session_prefix(
                &mut disabled_prefix,
                &mut disabled_is_new,
                &info,
                &transcript,
                &disabled,
                &events,
                Id::op(),
            )
            .is_some()
        );
        assert!(disabled_prefix.is_some());
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn provider_error_is_recorded_in_session() -> Result<()> {
        use crate::session_store::SessionStoreConfig;

        let temp = TempDir::new()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(temp.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1024 * 1024,
        })?);
        let session_id = Id::ses();
        store.create_session(SessionMeta {
            id: session_id,
            created_at: Utc::now(),
            cwd: PathBuf::from("."),
            git_branch: None,
            provider: "p".into(),
            model: "m".into(),
            effort: None,
            title: None,
        })?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let info = SessionInfo {
            session_id,
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
        let client = RetryModel::new(10, LlmErrorKind::Auth, false);
        let (settings, prefix) = test_agent_settings(&transcript, 0)?;
        let (events, _rx) = mpsc::unbounded_channel();
        let context = TurnContext {
            client: &client,
            info: &info,
            transcript: &transcript,
            prefix: &prefix,
            model_catalog: None,
            settings: &settings,
            events: &events,
            store: Some(&store),
        };
        let (_ops_tx, mut ops_rx) = mpsc::channel(1);
        let leftover = handle_user_turn(
            &context,
            &mut Meter::default(),
            "task".into(),
            Id::op(),
            &mut ops_rx,
        )
        .await;
        assert!(leftover.is_some());
        let loaded = store.load_transcript(&session_id)?;
        let last_error = loaded
            .last_error
            .context("missing recorded provider error")?;
        assert!(last_error.contains("authentication error"));
        Ok(())
    }

    struct RetryModel {
        attempts: Mutex<u32>,
        failures: u32,
        kind: LlmErrorKind,
        mid_stream: bool,
    }

    impl RetryModel {
        fn new(failures: u32, kind: LlmErrorKind, mid_stream: bool) -> Self {
            Self {
                attempts: Mutex::new(0),
                failures,
                kind,
                mid_stream,
            }
        }

        fn attempts(&self) -> u32 {
            *self
                .attempts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
    }

    #[async_trait::async_trait]
    impl ChatClient for RetryModel {
        async fn stream_chat(&self, _: ChatRequest) -> Result<ChatResponseStream, LlmError> {
            let attempt = {
                let mut attempts = self
                    .attempts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *attempts += 1;
                *attempts
            };
            if attempt <= self.failures {
                if self.mid_stream {
                    return Ok(Box::pin(futures_util::stream::iter([
                        Ok(StreamEvent::TextDelta("partial".into())),
                        Err(LlmError::unexpected_eof("stream cut")),
                    ])));
                }
                return Err(LlmError::message(self.kind, "temporary provider failure"));
            }
            Ok(Box::pin(futures_util::stream::iter([
                Ok(StreamEvent::TextDelta("done".into())),
                Ok(StreamEvent::MessageStop {
                    usage: Usage::default(),
                    stop_reason: None,
                }),
            ])))
        }
    }

    async fn run_with_retry_model(
        client: &RetryModel,
        edit: impl FnOnce(&mut AgentSettings),
    ) -> Result<(Result<usize>, Vec<EventMsg>)> {
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let info = SessionInfo::default();
        let (mut settings, prefix) = test_agent_settings(&transcript, 0)?;
        edit(&mut settings);
        let (events, mut rx) = mpsc::unbounded_channel();
        let context = TurnContext {
            client,
            info: &info,
            transcript: &transcript,
            prefix: &prefix,
            model_catalog: None,
            settings: &settings,
            events: &events,
            store: None,
        };
        let pending = empty_pending();
        let result = run_turn(
            &context,
            &mut Meter::default(),
            "task".into(),
            Id::op(),
            &pending,
        )
        .await;
        drop(events);
        let mut emitted = Vec::new();
        while let Some(msg) = rx.recv().await {
            emitted.push(msg);
        }
        Ok((result, emitted))
    }

    #[tokio::test(start_paused = true)]
    async fn retries_transient_model_request_with_wait_notice() -> Result<()> {
        let client = RetryModel::new(1, LlmErrorKind::RateLimited, false);
        let (result, emitted) = run_with_retry_model(&client, |_| {}).await?;
        assert!(result.is_ok());
        assert_eq!(client.attempts(), 2);
        assert!(emitted.iter().any(|msg| matches!(
            &msg.event,
            Evt::AgentMessage(text) if text == "done"
        )));
        assert!(emitted.iter().any(|msg| matches!(
            &msg.event,
            Evt::Info(text) if text.headline.starts_with("Retrying LLM request in 1s:")
        )));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_retry_terminal_model_errors() -> Result<()> {
        let client = RetryModel::new(10, LlmErrorKind::Auth, false);
        let (result, emitted) = run_with_retry_model(&client, |_| {}).await?;
        assert!(result.is_err());
        assert_eq!(client.attempts(), 1);
        assert!(!emitted.iter().any(
            |msg| matches!(&msg.event, Evt::Info(text) if text.headline.starts_with("Retrying"))
        ));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn stops_after_max_retries() -> Result<()> {
        let client = RetryModel::new(10, LlmErrorKind::ServerError, false);
        let (result, emitted) = run_with_retry_model(&client, |settings| {
            settings.retry.max_retries = 2;
        })
        .await?;
        assert!(result.is_err());
        assert_eq!(client.attempts(), 3);
        assert_eq!(
            emitted
                .iter()
                .filter(|msg| matches!(&msg.event, Evt::Info(text) if text.headline.starts_with("Retrying")))
                .count(),
            2
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn disabled_retries_fail_immediately() -> Result<()> {
        let client = RetryModel::new(1, LlmErrorKind::RateLimited, false);
        let (result, _) = run_with_retry_model(&client, |settings| {
            settings.retry.enabled = false;
        })
        .await?;
        assert!(result.is_err());
        assert_eq!(client.attempts(), 1);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn retries_broken_stream() -> Result<()> {
        let client = RetryModel::new(1, LlmErrorKind::UnexpectedEof, true);
        let (result, emitted) = run_with_retry_model(&client, |_| {}).await?;
        assert!(result.is_ok());
        assert_eq!(client.attempts(), 2);
        assert!(emitted.iter().any(|msg| matches!(
            &msg.event,
            Evt::AgentMessage(text) if text == "done"
        )));
        assert!(!emitted.iter().any(|msg| matches!(
            &msg.event,
            Evt::MessageDelta(text) if text == "partial"
        )));
        assert!(emitted.iter().any(|msg| matches!(
            &msg.event,
            Evt::MessageDelta(text) if text == "done"
        )));
        Ok(())
    }

    #[tokio::test]
    async fn bash_uses_session_cwd_and_labels_truncated_streams() -> Result<()> {
        let dir = TempDir::new()?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let (events, _rx) = mpsc::unbounded_channel();
        let (mut settings, _prefix) = test_agent_settings(&transcript, 0)?;
        settings.bash_output_bytes = 1024;

        let call = ToolUse::new(
            "c1",
            "Bash",
            json!({"command": "pwd; printf out; printf err >&2"}),
        );
        let output = bash(&call, &transcript, dir.path(), Id::op(), &events, &settings).await?;
        assert!(output.contains(&dir.path().display().to_string()));
        assert!(output.starts_with("stdout:\n"));
        assert!(output.contains("stderr:\nerr"));

        settings.bash_output_bytes = 32;
        let call = ToolUse::new(
            "c2",
            "Bash",
            json!({"command": "head -c 100 /dev/zero | tr '\\0' a; head -c 100 /dev/zero | tr '\\0' b >&2"}),
        );
        let output = bash(&call, &transcript, dir.path(), Id::op(), &events, &settings).await?;
        assert!(output.contains("stdout:\n"));
        assert!(output.contains("stderr:\n"));
        assert!(output.contains("truncated"));
        assert!(output.contains("bytes]"));
        Ok(())
    }

    #[tokio::test]
    async fn storage_failure_rolls_back_temporary_transcript() -> Result<()> {
        use crate::session_store::SessionStoreConfig;

        let temp = TempDir::new()?;
        let store = Arc::new(SessionStore::open(SessionStoreConfig {
            dir: Some(temp.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1024 * 1024,
        })?);
        let info = SessionInfo {
            session_id: Id::ses(),
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
        let session_path = store.create_session(SessionMeta {
            id: info.session_id,
            created_at: Utc::now(),
            cwd: info.cwd.clone(),
            git_branch: None,
            provider: "p".into(),
            model: "m".into(),
            effort: None,
            title: None,
        })?;
        fs::remove_file(&session_path)?;

        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let client = FakeModel {
            command: "true".into(),
            requests: Mutex::default(),
        };
        let (events, _rx) = mpsc::unbounded_channel();
        let (settings, prefix) = test_agent_settings(&transcript, 0)?;
        let context = TurnContext {
            client: &client,
            info: &info,
            transcript: &transcript,
            prefix: &prefix,
            model_catalog: None,
            settings: &settings,
            events: &events,
            store: Some(&store),
        };
        let pending = empty_pending();
        let result = run_turn(
            &context,
            &mut Meter::default(),
            "task".into(),
            Id::op(),
            &pending,
        )
        .await;
        assert!(result.is_err());
        assert!(transcript.load()?.is_empty());

        let mut messages = vec![Message::user_text("kept".into())];
        transcript.save(&messages)?;
        let mut persisted_len = messages.len();
        let mut committed = messages.clone();
        let result = save_step(
            &transcript,
            Some(&store),
            info.session_id,
            &mut messages,
            &mut persisted_len,
            &mut committed,
            vec![Message::model("lost".into())],
            None,
        );
        assert!(result.is_err());
        assert_eq!(messages.len(), 1);
        let loaded = transcript.load()?;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].content.as_text(), "kept");
        Ok(())
    }
}
