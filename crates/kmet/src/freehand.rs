//! Local `FreeHand` agent loop. The model owns the editable conversation while
//! the system prompt and the single Bash tool stay outside the transcript.

use std::{
    collections::VecDeque,
    env,
    fmt::Write as _,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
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
        ChatRequest, ChatResponse, Content, ContentPart, Message, StreamEvent, ToolDefinition,
        ToolResult, ToolUse, Usage,
    },
};
use ante_protocol_shape::{
    ContextWindow, EventMsg, Evt, ExtensionRefreshed, Id, McpServerInfo, McpToolInfo, McpToolParam,
    Op, OpMsg, SessionInfo, SessionRequest, SessionUpdate, ToolEnd, ToolEndStatus, TurnEndStatus,
    event_msg,
};
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use serde_json::json;
use tempfile::{NamedTempFile, TempDir};
use tokio::sync::mpsc;

use crate::{
    client::{Client, Notice, OpSender},
    command_summary::CommandSummaryHandle,
    context::{
        BASH_TOOL_NAME, PrefixInputs, StablePrefix, assemble_request, split_editable_and_recent,
    },
    logging::SessionLogger,
    models_dev::SharedCatalog,
    session_store::{
        LoadedSession, ReplaceReason, SessionLock, SessionMeta, SessionStore, create_dir_private,
        validate_messages,
    },
    settings::{ContextSettings, RetrySettings, Settings},
    skills::SkillCatalog,
};

type Events = mpsc::UnboundedSender<EventMsg>;

#[derive(Clone)]
struct McpAgentSettings {
    enabled: bool,
    config_path: Option<PathBuf>,
    options: kmet_mcp::McpOptions,
    state: Arc<tokio::sync::Mutex<Option<kmet_mcp::McpManager>>>,
    notices_emitted: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Clone)]
struct AgentSettings {
    base_url: Option<String>,
    provider_kind: String,
    default_context_limit: Option<u32>,
    fallback_system_prompt: String,
    context: ContextSettings,
    max_steps: usize,
    bash_timeout: Duration,
    bash_output_bytes: usize,
    skills: Arc<SkillCatalog>,
    retry: RetrySettings,
    mcp: McpAgentSettings,
    logger: SessionLogger,
    command_summary: crate::settings::CommandSummarySettings,
    summaries: Arc<CommandSummaryHandle>,
    notices: mpsc::UnboundedSender<Notice>,
}

fn emit(events: &Events, id: Id, event: Evt) {
    let _ = events.send(event_msg(event, Some(id)));
}

fn read_only_message(id: &Id) -> String {
    format!("Session {id} is read-only because another Kmet instance has it active.")
}

fn provider(id: &str, settings: &Settings) -> Result<Arc<dyn ChatClient>> {
    let profile = settings.resolved_provider(id)?;
    let key = settings.provider_api_key(&profile)?;
    let placement = match profile.auth.as_str() {
        "none" => None,
        "bearer" => Some(Placement::Bearer),
        "header" => profile.auth_header.clone().map(Placement::Header),
        _ => match profile.kind.as_str() {
            "anthropic" => Some(Placement::Header("x-api-key".into())),
            "gemini" => Some(Placement::Header("x-goog-api-key".into())),
            "openai" | "openai-compatible" => Some(Placement::Bearer),
            _ => None,
        },
    };
    let http = reqwest::Client::new();
    let auth = match (key, placement) {
        (Some(key), Some(placement)) => AuthedClient::static_key(http, placement, key),
        _ => AuthedClient::unauthenticated(http),
    };
    let base_url = profile
        .base_url
        .as_deref()
        .unwrap_or(match profile.kind.as_str() {
            "openai" => ante_llm::openai::BASE_URL,
            "anthropic" => ante_llm::anthropic::BASE_URL,
            "gemini" => ante_llm::gemini::BASE_URL,
            _ => "",
        });
    let transport = Transport::new(base_url, auth);
    Ok(match profile.kind.as_str() {
        "openai" => Arc::new(OpenAi::new(transport)),
        "anthropic" => Arc::new(Anthropic::new(transport)),
        "gemini" => Arc::new(Gemini::new(transport)),
        "openai-compatible" => Arc::new(OpenAiCompatible::new(transport)),
        _ => bail!(
            "Unknown provider kind '{}' for '{}'.",
            profile.kind,
            profile.name
        ),
    })
}

/// Reuse the UI's event channel without starting or connecting to an Ante host.
/// Command summaries are skipped in focus output mode, where only the
/// grouped call count and timing are shown.
pub(crate) fn command_summaries_enabled(settings: &Settings) -> bool {
    !matches!(
        crate::OutputMode::parse(&settings.output_mode),
        Ok(crate::OutputMode::Focus)
    )
}

pub fn start(
    request: &SessionRequest,
    settings: &Settings,
    store: Option<Arc<SessionStore>>,
    skills: Arc<SkillCatalog>,
    model_catalog: SharedCatalog,
    logger: SessionLogger,
    summaries: Arc<CommandSummaryHandle>,
) -> Result<Client> {
    let id = request.provider.as_deref().unwrap_or(&settings.provider);
    let summaries = if request.terminal == Some(true) && command_summaries_enabled(settings) {
        summaries
    } else {
        Arc::new(CommandSummaryHandle::new(
            crate::settings::CommandSummarySettings::default(),
        ))
    };
    let model = match request.model.as_deref().map(str::trim) {
        Some(model) if !model.is_empty() => model.to_string(),
        _ => settings.model_id()?,
    };
    let resolved_provider = settings.resolved_provider(id)?;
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
    let mcp_timeout = settings.mcp.timeout.max(Duration::from_millis(1));
    let (notice_tx, notice_rx) = mpsc::unbounded_channel::<Notice>();
    let agent = AgentSettings {
        base_url: resolved_provider.base_url.clone(),
        provider_kind: resolved_provider.kind,
        default_context_limit,
        fallback_system_prompt,
        context: settings.context.clone(),
        max_steps: request.max_steps_per_turn.unwrap_or(settings.max_steps),
        bash_timeout: settings.bash_timeout,
        bash_output_bytes: settings.bash_output_bytes,
        skills,
        retry: settings.retry.clone(),
        mcp: McpAgentSettings {
            enabled: settings.mcp.enabled,
            config_path: settings.mcp.config_path.clone(),
            options: kmet_mcp::McpOptions {
                call_timeout: mcp_timeout,
                startup_timeout: mcp_timeout,
                shutdown_timeout: Duration::from_secs(1),
                max_output_bytes: settings.mcp.max_output_bytes,
            },
            state: Arc::new(tokio::sync::Mutex::new(None)),
            notices_emitted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        },
        logger,
        command_summary: summaries.settings().clone(),
        summaries,
        notices: notice_tx,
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
    Ok(Client::from_parts(OpSender::new(sender), receiver)
        .with_backend(backend)
        .with_notices(notice_rx))
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn serve_session(
    backend: Arc<dyn ChatClient>,
    mut info: SessionInfo,
    default_context_limit: Option<u32>,
    mut transcript: Transcript,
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
    let mut deferred_ops: VecDeque<OpMsg> = VecDeque::new();
    let mut _active_lock: Option<SessionLock> = None;
    let mut read_only: Option<Id> = None;
    'session: loop {
        let msg = if let Some(msg) = deferred_ops.pop_front() {
            msg
        } else {
            match ops.recv().await {
                Some(msg) => msg,
                None => break 'session,
            }
        };
        let id = msg.id;
        if let Some(session_id) = read_only
            && matches!(&msg.op, Op::UserInput(_) | Op::Steer(_))
        {
            emit(
                &events,
                id,
                Evt::Error(read_only_message(&session_id).into()),
            );
            continue;
        }
        if let Op::Steer(text) = &msg.op {
            if let Some(name) = crate::decode_mcp_disconnect(text) {
                disconnect_mcp(&agent, name, &info, &events, id).await;
                continue;
            }
            if crate::decode_cancel_steer(text).is_some() {
                continue;
            }
        }
        let is_steer = matches!(&msg.op, Op::Steer(_));
        match msg.op {
            Op::StartSession(_) => {
                _active_lock = None;
                read_only = None;
                start_session(
                    &mut info,
                    &mut transcript,
                    store.as_deref(),
                    &agent.logger,
                    &events,
                    id,
                );
                if let Some(store) = store.as_deref() {
                    match store.try_lock_session(&info.session_id) {
                        Ok(Some(lock)) => _active_lock = Some(lock),
                        Ok(None) => emit(
                            &events,
                            id,
                            Evt::Error(
                                format!(
                                    "Session {} is already active in another Kmet instance.",
                                    info.session_id
                                )
                                .into(),
                            ),
                        ),
                        Err(error) => emit(
                            &events,
                            id,
                            Evt::Error(
                                format!("Failed to lock session {}: {error}", info.session_id)
                                    .into(),
                            ),
                        ),
                    }
                }
                let _ = agent.notices.send(Notice::SessionMode {
                    session_id: info.session_id,
                    read_only: false,
                });
                meter = Meter::default();
                session_persisted = false;
                session_prefix = None;
                is_new_session = true;
                if matches!(
                    connect_mcp_with_ops(&agent, &info, &events, id, &mut ops, &mut deferred_ops,)
                        .await,
                    McpWait::Shutdown
                ) {
                    break 'session;
                }
            }
            Op::UpdateSession(update) => {
                if let Some(session_id) = read_only {
                    emit(
                        &events,
                        id,
                        Evt::Error(read_only_message(&session_id).into()),
                    );
                    continue;
                }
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
                match resume_session(
                    session_id,
                    &mut info,
                    &mut transcript,
                    store.as_deref(),
                    &agent.logger,
                    &events,
                    id,
                ) {
                    ResumeOutcome::Writable(lock) => {
                        _active_lock = Some(lock);
                        read_only = None;
                        session_persisted = true;
                        session_prefix = None;
                        is_new_session = false;
                        meter = Meter::default();
                        info.model.context_limit = resolve_context_limit(
                            backend.as_ref(),
                            &info.model.id,
                            default_context_limit,
                        )
                        .await;
                        emit(&events, id, Evt::SessionUpdated(Box::new(info.clone())));
                        let _ = agent.notices.send(Notice::SessionMode {
                            session_id: info.session_id,
                            read_only: false,
                        });
                        if matches!(
                            connect_mcp_with_ops(
                                &agent,
                                &info,
                                &events,
                                id,
                                &mut ops,
                                &mut deferred_ops,
                            )
                            .await,
                            McpWait::Shutdown
                        ) {
                            break 'session;
                        }
                    }
                    ResumeOutcome::ReadOnly => {
                        _active_lock = None;
                        read_only = Some(info.session_id);
                        session_persisted = false;
                        session_prefix = None;
                        is_new_session = false;
                        meter = Meter::default();
                        info.model.context_limit = resolve_context_limit(
                            backend.as_ref(),
                            &info.model.id,
                            default_context_limit,
                        )
                        .await;
                        emit(&events, id, Evt::SessionUpdated(Box::new(info.clone())));
                        let _ = agent.notices.send(Notice::SessionMode {
                            session_id: info.session_id,
                            read_only: true,
                        });
                    }
                    ResumeOutcome::Failed => {
                        session_persisted = false;
                    }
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
                    &mut deferred_ops,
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
    shutdown_mcp(&agent).await;
    let _ = events.send(event_msg(Evt::Goodbye, None));
}

enum PrefixWait<'a> {
    Ready(Option<&'a StablePrefix>),
    Shutdown,
    Interrupt,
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
    deferred: &mut VecDeque<OpMsg>,
) -> bool {
    while let Some((turn_id, text, echo)) = queued.pop_front() {
        let wait = {
            let ensure = ensure_session_prefix(
                session_prefix,
                is_new_session,
                info,
                transcript,
                agent,
                events,
                turn_id,
            );
            tokio::pin!(ensure);
            loop {
                tokio::select! {
                    result = &mut ensure => break PrefixWait::Ready(result),
                    msg = ops.recv() => match msg {
                        Some(OpMsg { op: Op::Shutdown, .. }) | None => break PrefixWait::Shutdown,
                        Some(OpMsg { op: Op::Interrupt, .. }) => break PrefixWait::Interrupt,
                        Some(other) => deferred.push_back(other),
                    }
                }
            }
        };
        let prefix = match wait {
            PrefixWait::Ready(Some(prefix)) => prefix,
            PrefixWait::Ready(None) => continue,
            PrefixWait::Shutdown => return false,
            PrefixWait::Interrupt => {
                emit(events, turn_id, Evt::TurnStart { turn_id });
                emit(
                    events,
                    turn_id,
                    Evt::TurnEnd {
                        turn_id,
                        status: TurnEndStatus::Interrupted { reason: None },
                        steps: 0,
                    },
                );
                continue;
            }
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
        let mut updated_title = TitleUpdate::Unchanged;
        let leftover = {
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
            handle_user_turn_with_deferred(
                &context,
                meter,
                text,
                turn_id,
                ops,
                deferred,
                &mut updated_title,
            )
            .await
        };
        if let TitleUpdate::Set(title) = updated_title {
            info.title = title;
        }
        let Some(leftover) = leftover else {
            return false;
        };
        queued.extend(leftover.into_iter().map(|(id, text)| (id, text, true)));
    }
    true
}

enum TurnInput {
    Continue,
    Interrupt,
    Shutdown,
    Disconnect(String),
    Rename(Id, String),
}

fn handle_turn_input(
    msg: Option<OpMsg>,
    context: &TurnContext<'_>,
    pending: &Arc<Mutex<VecDeque<(Id, String)>>>,
    id: Id,
) -> TurnInput {
    match msg {
        Some(OpMsg {
            op: Op::Interrupt, ..
        }) => TurnInput::Interrupt,
        Some(OpMsg {
            id: input_id,
            op: Op::Steer(text),
        }) => {
            if let Some(name) = crate::decode_mcp_disconnect(&text) {
                return TurnInput::Disconnect(name.to_string());
            }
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
            TurnInput::Continue
        }
        Some(OpMsg {
            id: op_id,
            op:
                Op::UpdateSession(SessionUpdate {
                    model: None,
                    title: Some(raw_title),
                    ..
                }),
        }) => TurnInput::Rename(op_id, raw_title),
        Some(OpMsg {
            op: Op::Shutdown, ..
        })
        | None => TurnInput::Shutdown,
        Some(_) => {
            emit(
                context.events,
                id,
                Evt::Info("Wait for the running turn.".into()),
            );
            TurnInput::Continue
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
enum TitleUpdate {
    #[default]
    Unchanged,
    Set(Option<String>),
}

fn apply_turn_rename(
    raw_title: &str,
    context: &TurnContext<'_>,
    updated_title: &mut TitleUpdate,
    op_id: Id,
) {
    let trimmed = raw_title.trim();
    let next_title = (!trimmed.is_empty()).then(|| trimmed.to_string());
    if let Some(title) = &next_title
        && let Some(store) = context.store
        && let Err(error) = store.set_title(&context.info.session_id, title)
    {
        emit(context.events, op_id, Evt::Error(error.to_string().into()));
        return;
    }
    *updated_title = TitleUpdate::Set(next_title.clone());
    let mut next_info = context.info.clone();
    next_info.title = next_title;
    emit(
        context.events,
        op_id,
        Evt::SessionUpdated(Box::new(next_info)),
    );
}

#[cfg(test)]
async fn handle_user_turn(
    context: &TurnContext<'_>,
    meter: &mut Meter,
    text: String,
    id: Id,
    ops: &mut mpsc::Receiver<OpMsg>,
) -> Option<VecDeque<(Id, String)>> {
    let mut deferred = VecDeque::new();
    let mut updated_title = TitleUpdate::Unchanged;
    handle_user_turn_with_deferred(
        context,
        meter,
        text,
        id,
        ops,
        &mut deferred,
        &mut updated_title,
    )
    .await
}

#[allow(clippy::too_many_lines)]
async fn handle_user_turn_with_deferred(
    context: &TurnContext<'_>,
    meter: &mut Meter,
    text: String,
    id: Id,
    ops: &mut mpsc::Receiver<OpMsg>,
    deferred: &mut VecDeque<OpMsg>,
    updated_title: &mut TitleUpdate,
) -> Option<VecDeque<(Id, String)>> {
    context.settings.logger.info(
        "turn",
        format!(
            "Turn started (session={}, model={}, prompt_bytes={})",
            context.info.session_id,
            context.info.model.id,
            text.len()
        ),
    );
    emit(context.events, id, Evt::TurnStart { turn_id: id });
    let pending = Arc::new(Mutex::new(VecDeque::new()));
    let turn = run_turn(context, meter, text, id, &pending);
    tokio::pin!(turn);
    let (status, steps) = 'turn: loop {
        while let Some(msg) = deferred.pop_front() {
            match handle_turn_input(Some(msg), context, &pending, id) {
                TurnInput::Continue => {}
                TurnInput::Interrupt => {
                    if let Err(error) = context.transcript.restore() {
                        emit(
                            context.events,
                            id,
                            Evt::Error(format!("Failed to restore transcript: {error}").into()),
                        );
                    }
                    break 'turn (TurnEndStatus::Interrupted { reason: None }, 0);
                }
                TurnInput::Shutdown => return None,
                TurnInput::Disconnect(name) => {
                    disconnect_mcp(context.settings, &name, context.info, context.events, id).await;
                }
                TurnInput::Rename(op_id, raw_title) => {
                    apply_turn_rename(&raw_title, context, updated_title, op_id);
                }
            }
        }
        tokio::select! {
            result = &mut turn => break match result {
                Ok(steps) => {
                    context
                        .settings
                        .logger
                        .info("turn", format!("Turn completed in {steps} step(s)"));
                    (TurnEndStatus::Completed, steps)
                }
                Err(error) => {
                    let message = format!("{error:#}");
                    context
                        .settings
                        .logger
                        .error("turn", format!("Turn failed: {message}"));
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
            msg = ops.recv() => match handle_turn_input(msg, context, &pending, id) {
                TurnInput::Continue => {}
                TurnInput::Interrupt => {
                    if let Err(error) = context.transcript.restore() {
                        emit(
                            context.events,
                            id,
                            Evt::Error(format!("Failed to restore transcript: {error}").into()),
                        );
                    }
                    break 'turn (TurnEndStatus::Interrupted { reason: None }, 0);
                }
                TurnInput::Shutdown => return None,
                TurnInput::Disconnect(name) => {
                    disconnect_mcp(context.settings, &name, context.info, context.events, id)
                        .await;
                }
                TurnInput::Rename(op_id, raw_title) => {
                    apply_turn_rename(&raw_title, context, updated_title, op_id);
                }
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
        let context_limit = match model.context_limit.filter(|limit| *limit > 0) {
            Some(limit) => Some(limit),
            None => resolve_context_limit(backend, new_id, default_context_limit).await,
        };
        if session_persisted
            && let Some(store) = store
            && let Err(error) = store.set_model(&info.session_id, new_id, model.effort)
        {
            emit(events, id, Evt::Error(error.to_string().into()));
            return;
        }
        info.model.id = new_id.to_string();
        info.model.effort = model.effort;
        info.model.context_limit = context_limit;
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

fn start_session(
    info: &mut SessionInfo,
    transcript: &mut Transcript,
    store: Option<&SessionStore>,
    logger: &SessionLogger,
    events: &Events,
    id: Id,
) {
    info.session_id = Id::ses();
    info.title = None;
    if let Some(store) = store
        && let Err(error) = store
            .transcript_dir(&info.session_id)
            .and_then(|dir| transcript.bind(dir))
    {
        logger.error(
            "session",
            format!("Failed to bind session directory: {error}"),
        );
        emit(events, id, Evt::Error(error.to_string().into()));
        return;
    }
    if let Err(error) = logger.bind_path(&transcript.log_path()) {
        emit(
            events,
            id,
            Evt::Error(format!("Failed to initialize session log: {error}").into()),
        );
    } else {
        logger.info(
            "session",
            format!(
                "Started session {} (provider={}, model={}, cwd={})",
                info.session_id,
                info.provider.id,
                info.model.id,
                info.cwd.display()
            ),
        );
    }
    if let Err(error) = transcript.save(&[]) {
        logger.error(
            "session",
            format!("Failed to initialize transcript: {error}"),
        );
        emit(events, id, Evt::Error(error.to_string().into()));
        return;
    }
    emit(events, id, Evt::SessionStart(Box::new(info.clone())));
    emit(
        events,
        id,
        Evt::Info(format!("Editable conversation: {}", transcript.path().display()).into()),
    );
}

async fn ensure_session_prefix<'a>(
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
    let (mcp_tools, mcp_servers) = ensure_mcp_tools(agent, info, events, id, true).await;
    let inputs = PrefixInputs {
        cwd: &info.cwd,
        transcript_path: &transcript.path(),
        fallback_system_prompt: &agent.fallback_system_prompt,
        context: &agent.context,
        skills: agent.skills.as_ref(),
    };
    let prefix_result = if mcp_tools.is_empty() && mcp_servers.is_empty() {
        StablePrefix::build(&inputs)
    } else {
        StablePrefix::build_with_mcp_tools(&inputs, &mcp_tools, &mcp_servers)
    };
    let built = match prefix_result {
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

enum McpWait {
    Ready,
    Shutdown,
    Interrupt,
}

async fn connect_mcp_with_ops(
    agent: &AgentSettings,
    info: &SessionInfo,
    events: &Events,
    id: Id,
    ops: &mut mpsc::Receiver<OpMsg>,
    deferred: &mut VecDeque<OpMsg>,
) -> McpWait {
    let connect = ensure_mcp_tools(agent, info, events, id, false);
    tokio::pin!(connect);
    loop {
        tokio::select! {
            biased;
            _ = &mut connect => return McpWait::Ready,
            msg = ops.recv() => match msg {
                Some(OpMsg { op: Op::Shutdown, .. }) | None => return McpWait::Shutdown,
                Some(OpMsg { op: Op::Interrupt, .. }) => return McpWait::Interrupt,
                Some(other) => deferred.push_back(other),
            }
        }
    }
}

async fn ensure_mcp_tools(
    agent: &AgentSettings,
    info: &SessionInfo,
    events: &Events,
    id: Id,
    announce_notices: bool,
) -> (Vec<ToolDefinition>, Vec<String>) {
    if !agent.mcp.enabled {
        return (Vec::new(), Vec::new());
    }
    let mut guard = agent.mcp.state.lock().await;
    if guard.is_none() {
        let explicit_path = agent
            .mcp
            .config_path
            .as_ref()
            .map(|path| crate::context::resolve_path(&info.cwd, path));
        let manager = if let Some(path) = explicit_path {
            kmet_mcp::McpManager::connect_explicit_path(&path, agent.mcp.options.clone()).await
        } else if let Some(path) = kmet_mcp::default_config_path() {
            kmet_mcp::McpManager::connect_path(&path, agent.mcp.options.clone()).await
        } else {
            kmet_mcp::McpManager::connect_config(
                &kmet_mcp::McpConfig::default(),
                agent.mcp.options.clone(),
            )
            .await
        };
        *guard = Some(manager);
    }
    let Some(manager) = guard.as_ref() else {
        return (Vec::new(), Vec::new());
    };
    if announce_notices
        && !agent
            .mcp
            .notices_emitted
            .swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        for notice in manager.notices() {
            emit(events, id, Evt::Info(notice.clone().into()));
        }
    }
    emit_extension_refreshed(info, manager, events, id);
    let tools = manager
        .tools()
        .iter()
        .map(|tool| ToolDefinition {
            name: tool.name.clone(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
        })
        .collect();
    let servers = manager
        .reports()
        .iter()
        .filter(|report| report.connected)
        .map(|report| report.name.clone())
        .collect();
    (tools, servers)
}

async fn disconnect_mcp(
    agent: &AgentSettings,
    name: &str,
    info: &SessionInfo,
    events: &Events,
    id: Id,
) {
    let mut guard = agent.mcp.state.lock().await;
    let Some(manager) = guard.as_mut() else {
        emit(
            events,
            id,
            Evt::Info(format!("MCP server '{name}' is not connected.").into()),
        );
        return;
    };
    match manager.disconnect(name).await {
        Ok(()) => {
            emit_extension_refreshed(info, manager, events, id);
            emit(
                events,
                id,
                Evt::Info(format!("Disconnected MCP server '{name}'.").into()),
            );
        }
        Err(error) => emit(events, id, Evt::Info(format!("{error}").into())),
    }
}

fn emit_extension_refreshed(
    info: &SessionInfo,
    manager: &kmet_mcp::McpManager,
    events: &Events,
    id: Id,
) {
    let mcp_servers = manager
        .reports()
        .iter()
        .map(|report| McpServerInfo {
            name: report.name.clone(),
            command: report.command.clone(),
            args: report.args.clone(),
            url: None,
            tools: report
                .tools
                .iter()
                .map(|tool| McpToolInfo {
                    name: tool.display_name.clone(),
                    qualified_name: tool.name.clone(),
                    description: tool.description.clone().unwrap_or_default(),
                    parameters: mcp_tool_parameters(&tool.input_schema),
                })
                .collect(),
        })
        .collect();
    emit(
        events,
        id,
        Evt::ExtensionRefreshed(Box::new(ExtensionRefreshed {
            session_id: info.session_id,
            skills: info.skills.clone(),
            subagents: info.subagents.clone(),
            mcp_servers,
        })),
    );
}

fn mcp_tool_parameters(schema: &serde_json::Value) -> Vec<McpToolParam> {
    let required: std::collections::HashSet<&str> = schema
        .get("required")
        .and_then(serde_json::Value::as_array)
        .map_or_else(std::collections::HashSet::new, |items| {
            items.iter().filter_map(serde_json::Value::as_str).collect()
        });
    let Some(properties) = schema
        .get("properties")
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    properties
        .iter()
        .map(|(name, property)| McpToolParam {
            name: name.clone(),
            param_type: property
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("any")
                .to_string(),
            required: required.contains(name.as_str()),
            description: property
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
        })
        .collect()
}

async fn shutdown_mcp(agent: &AgentSettings) {
    let mut guard = agent.mcp.state.lock().await;
    if let Some(manager) = guard.take() {
        manager.shutdown().await;
    }
}

enum ResumeOutcome {
    Writable(SessionLock),
    ReadOnly,
    Failed,
}

fn apply_loaded_session(info: &mut SessionInfo, loaded: &LoadedSession) {
    info.session_id = loaded.meta.id;
    info.title.clone_from(&loaded.title);
    info.model.id.clone_from(&loaded.meta.model);
    info.model.effort = loaded.meta.effort;
    info.model.context_limit = None;
}

fn resume_session(
    session_id: Id,
    info: &mut SessionInfo,
    transcript: &mut Transcript,
    store: Option<&SessionStore>,
    logger: &SessionLogger,
    events: &Events,
    id: Id,
) -> ResumeOutcome {
    let Some(store) = store else {
        emit(events, id, Evt::Error("Session store is disabled.".into()));
        return ResumeOutcome::Failed;
    };
    let loaded = match store.load_transcript(&session_id) {
        Ok(loaded) => loaded,
        Err(error) => {
            emit(
                events,
                id,
                Evt::Error(format!("Failed to resume session {session_id}: {error}").into()),
            );
            return ResumeOutcome::Failed;
        }
    };
    let lock = match store.try_lock_session(&session_id) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            apply_loaded_session(info, &loaded);
            logger.info(
                "session",
                format!(
                    "Session {} is active in another Kmet instance; opened read-only",
                    info.session_id
                ),
            );
            emit(events, id, Evt::SessionStart(Box::new(info.clone())));
            emit(
                events,
                id,
                Evt::Info(read_only_message(&info.session_id).into()),
            );
            return ResumeOutcome::ReadOnly;
        }
        Err(error) => {
            emit(
                events,
                id,
                Evt::Error(format!("Failed to lock session {session_id}: {error}").into()),
            );
            return ResumeOutcome::Failed;
        }
    };
    apply_loaded_session(info, &loaded);
    let saved = store
        .transcript_dir(&info.session_id)
        .and_then(|dir| transcript.bind(dir))
        .and_then(|()| transcript.save(&loaded.messages));
    match saved {
        Ok(()) => {
            let _ = logger.bind_path(&transcript.log_path());
            logger.info(
                "session",
                format!(
                    "Resumed session {} ({} messages, source={})",
                    info.session_id,
                    loaded.messages.len(),
                    loaded.path.display()
                ),
            );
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
            ResumeOutcome::Writable(lock)
        }
        Err(error) => {
            emit(events, id, Evt::Error(error.to_string().into()));
            ResumeOutcome::Failed
        }
    }
}

fn next_output_index(outputs_dir: &Path) -> u64 {
    let mut highest = 0u64;
    let Ok(entries) = fs::read_dir(outputs_dir) else {
        return 1;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some((prefix, _)) = name.split_once('-') else {
            continue;
        };
        if let Ok(index) = prefix.parse::<u64>() {
            highest = highest.max(index);
        }
    }
    highest.saturating_add(1)
}

struct Transcript {
    dir: PathBuf,
    temp: Option<TempDir>,
    limit: u64,
    recent_messages: usize,
    output_index: AtomicU64,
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
        let temp = dir.tempdir()?;
        Ok(Self {
            dir: temp.path().to_path_buf(),
            temp: Some(temp),
            limit,
            recent_messages,
            output_index: AtomicU64::new(1),
        })
    }

    fn bind(&mut self, dir: PathBuf) -> Result<()> {
        create_dir_private(&dir)?;
        let next_index = next_output_index(&dir.join("outputs"));
        self.output_index.store(next_index, Ordering::Relaxed);
        self.dir = dir;
        let old_temp = self.temp.take();
        drop(old_temp);
        Ok(())
    }

    fn path(&self) -> PathBuf {
        self.dir.join("transcript.json")
    }

    fn log_path(&self) -> PathBuf {
        self.dir.join("session.log")
    }

    fn backup_path(&self) -> PathBuf {
        self.dir.join("transcript.backup.json")
    }

    fn outputs_dir(&self) -> PathBuf {
        self.dir.join("outputs")
    }

    fn write_tool_output(&self, tool_use_id: &str, text: &str) -> Result<PathBuf> {
        let dir = self.outputs_dir();
        create_dir_private(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        let sequence = self.output_index.fetch_add(1, Ordering::Relaxed);
        let name = format!("{sequence:04}-{}.txt", sanitize_tool_use_id(tool_use_id));
        let path = dir.join(name);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        file.write_all(text.as_bytes())?;
        file.flush()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(path)
    }

    fn recent_path(&self) -> PathBuf {
        self.dir.join("recent.json")
    }

    fn recent_backup_path(&self) -> PathBuf {
        self.dir.join("recent.backup.json")
    }

    fn write_bytes(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let mut file = NamedTempFile::new_in(&self.dir)?;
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

pub(crate) fn estimate_messages_tokens(messages: &[Message]) -> u64 {
    messages
        .iter()
        .map(estimate_message_tokens)
        .fold(0u64, u64::saturating_add)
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

fn sanitize_tool_use_id(id: &str) -> String {
    let mut sanitized: String = id
        .chars()
        .take(64)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        sanitized.push_str("tool");
    }
    sanitized
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn format_output_stub(path: &Path, output: &str, preview_bytes: usize) -> String {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let bytes = output.len();
    let lines = output.lines().count();
    let mut stub = format!(
        "Tool output too large: {bytes} bytes, {lines} lines.\nfull output file: {}\nUse standard Bash tools such as rg, sed, head, or tail to read slices of the file.\n",
        path.display()
    );
    let head_budget = preview_bytes / 2;
    let tail_budget = preview_bytes.saturating_sub(head_budget);
    let head_end = floor_char_boundary(output, head_budget);
    let tail_start =
        ceil_char_boundary(output, output.len().saturating_sub(tail_budget)).max(head_end);
    let head = &output[..head_end];
    let tail = &output[tail_start..];
    if !head.is_empty() {
        stub.push_str("\n--- head ---\n");
        stub.push_str(head);
    }
    if !tail.is_empty() {
        stub.push_str("\n--- tail ---\n");
        stub.push_str(tail);
    }
    if (!head.is_empty() || !tail.is_empty()) && !stub.ends_with('\n') {
        stub.push('\n');
    }
    stub
}

fn offload_tool_output(
    transcript: &Transcript,
    tool_use_id: &str,
    output: &str,
    settings: &AgentSettings,
) -> Option<String> {
    let threshold = settings.context.offload_output_bytes;
    if threshold == 0 || output.len() <= threshold {
        return None;
    }
    let path = match transcript.write_tool_output(tool_use_id, output) {
        Ok(path) => path,
        Err(error) => {
            settings.logger.warn(
                "tool",
                format!("Failed to save large tool output for '{tool_use_id}': {error}"),
            );
            return None;
        }
    };
    Some(format_output_stub(
        &path,
        output,
        settings.context.offload_preview_bytes,
    ))
}

async fn run_tool_calls(
    reply: &Message,
    transcript: &Transcript,
    cwd: &Path,
    session_id: Id,
    id: Id,
    events: &Events,
    settings: &AgentSettings,
) -> (Vec<ContentPart>, bool) {
    let mut results = Vec::new();
    let mut ran_tool = false;
    for call in reply.content.tool_uses() {
        ran_tool = true;
        let outcome = if call.name == BASH_TOOL_NAME {
            bash(call, transcript, cwd, session_id, id, events, settings).await
        } else {
            mcp_tool(call, settings, id, events).await
        };
        let (body, prefix, is_error) = match outcome {
            Ok(text) => {
                settings.logger.info(
                    "tool",
                    format!("Tool {} completed ({} bytes)", call.name, text.len()),
                );
                (text, String::new(), false)
            }
            Err(error) => {
                if let Some(failure) = error.downcast_ref::<BashCommandFailure>() {
                    (failure.output.clone(), failure.prefix.clone(), true)
                } else {
                    (error.to_string(), String::new(), true)
                }
            }
        };
        let output = if let Some(stub) = offload_tool_output(transcript, &call.id, &body, settings)
        {
            format!("{prefix}{stub}")
        } else {
            format!("{prefix}{body}")
        };
        if is_error {
            settings
                .logger
                .warn("tool", format!("Tool {} failed: {output}", call.name));
        }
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
    logger: &SessionLogger,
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
                    logger.error("llm", format!("LLM request failed: {error}"));
                    return Err(error);
                };
                logger.warn(
                    "llm",
                    format!(
                        "Retrying LLM request in {}s (attempt {attempt}): {error}",
                        delay.as_secs()
                    ),
                );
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
                &settings.provider_kind,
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
        let response = match stream_chat_with_retry(
            *client,
            &request,
            &settings.retry,
            &settings.logger,
            events,
            id,
        )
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
                    info.session_id,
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
        let (mut results, ran_tool) = run_tool_calls(
            &reply,
            transcript,
            &info.cwd,
            info.session_id,
            id,
            events,
            settings,
        )
        .await;
        // Accept only complete editable history. Keep recent context and the current step intact.
        let edited = if ran_tool {
            apply_edited_transcript(transcript, id, events, editable, recent, &mut results)
        } else {
            None
        };
        let transcript_edit_counts = edited.as_ref().map(|next| (messages.len(), next.len()));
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
        if let Some((before, after)) = transcript_edit_counts {
            let notice = format_transcript_edit_notice(before, after);
            settings.logger.info("transcript", &notice);
            emit(events, id, Evt::Info(notice.into()));
        }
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
    session_id: Id,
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
        let response = match stream_chat_with_retry(
            client,
            &request,
            &settings.retry,
            &settings.logger,
            events,
            id,
        )
        .await
        {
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
            run_tool_calls(&reply, transcript, cwd, session_id, id, events, settings).await;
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

fn format_transcript_edit_notice(before: usize, after: usize) -> String {
    let unit = if after == 1 { "message" } else { "messages" };
    format!("Model edited the transcript ({before} -> {after} {unit}).")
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

#[allow(clippy::too_many_arguments)]
fn spawn_command_summary(
    call: &ToolUse,
    command: &str,
    cwd: &Path,
    session_id: Id,
    turn_id: Id,
    events: &Events,
    settings: &AgentSettings,
) -> Option<tokio::sync::oneshot::Sender<()>> {
    if !settings.summaries.is_active() {
        return None;
    }
    let min_duration = settings.command_summary.min_command_duration;
    let handle = Arc::clone(&settings.summaries);
    let notices = settings.notices.clone();
    let events = events.clone();
    let tool_use_id = call.id.clone();
    let command = command.to_owned();
    let cwd = cwd.to_path_buf();
    let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        if !wait_for_summary_threshold(min_duration, finished_rx).await {
            return;
        }
        if let Some(result) = handle.summarize(&command, Some(&cwd)).await {
            let _ = notices.send(Notice::ToolSummary {
                session_id,
                tool_use_id,
                summary: result.summary,
            });
        }
        if let Some(warning) = handle.take_warning() {
            emit(&events, turn_id, Evt::Info(warning.into()));
        }
    });
    Some(finished_tx)
}

async fn wait_for_summary_threshold(
    min_duration: Duration,
    finished: tokio::sync::oneshot::Receiver<()>,
) -> bool {
    if min_duration.is_zero() {
        return true;
    }
    tokio::time::timeout(min_duration, finished).await.is_err()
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

async fn mcp_tool(
    call: &ToolUse,
    settings: &AgentSettings,
    id: Id,
    events: &Events,
) -> Result<String> {
    emit(events, id, Evt::ToolStart(call.clone()));
    ensure!(
        call.malformed_args.is_none(),
        "Invalid {} call: malformed arguments",
        call.name
    );
    if !settings.mcp.enabled {
        bail!("Unknown tool '{}'. Available tools: Bash", call.name);
    }
    let guard = settings.mcp.state.lock().await;
    let Some(manager) = guard.as_ref() else {
        bail!(
            "Unknown tool '{}'. Available tools: Bash (MCP tools are not loaded)",
            call.name
        );
    };
    manager.call_tool(&call.name, call.args.clone()).await
}

#[derive(Debug)]
struct BashCommandFailure {
    prefix: String,
    output: String,
}

impl std::fmt::Display for BashCommandFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}{}", self.prefix, self.output)
    }
}

impl std::error::Error for BashCommandFailure {}

async fn bash(
    call: &ToolUse,
    transcript: &Transcript,
    cwd: &Path,
    session_id: Id,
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
    let summary_finished =
        spawn_command_summary(call, command, cwd, session_id, id, events, settings);
    let output = run_with_timeout(
        CommandOptions::new("bash", cwd)
            .args(["-c", command])
            .env("FREEHAND_TRANSCRIPT", transcript.path().to_string_lossy())
            .env(
                "FREEHAND_OUTPUTS",
                transcript.outputs_dir().to_string_lossy(),
            )
            .no_stdin(),
        settings.bash_timeout,
        settings.bash_output_bytes,
    )
    .await;
    drop(summary_finished);
    let output = output?;
    let text = format_bash_output(&output);
    if output.timed_out {
        return Err(BashCommandFailure {
            prefix: "Bash timed out: ".into(),
            output: text,
        }
        .into());
    }
    if output.exit_code != Some(0) {
        return Err(BashCommandFailure {
            prefix: format!("Bash exited with {:?}: ", output.exit_code),
            output: text,
        }
        .into());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ante_llm::types::Role;
    use ante_protocol_shape::Effort;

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
            provider_kind: "openai-compatible".into(),
            default_context_limit: None,
            fallback_system_prompt: "test".into(),
            context,
            max_steps: 4,
            bash_timeout: Duration::from_secs(30),
            bash_output_bytes: 32 * 1024,
            skills: Arc::new(SkillCatalog::default()),
            retry: RetrySettings::default(),
            mcp: McpAgentSettings {
                enabled: false,
                config_path: None,
                options: kmet_mcp::McpOptions::default(),
                state: Arc::new(tokio::sync::Mutex::new(None)),
                notices_emitted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
            logger: SessionLogger::new(),
            command_summary: crate::settings::CommandSummarySettings::default(),
            summaries: Arc::new(CommandSummaryHandle::new(
                crate::settings::CommandSummarySettings::default(),
            )),
            notices: mpsc::unbounded_channel().0,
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

    #[test]
    fn focus_output_mode_disables_command_summaries() {
        let mut settings = Settings::default();
        assert!(command_summaries_enabled(&settings));
        settings.output_mode = "focus".into();
        assert!(!command_summaries_enabled(&settings));
        settings.output_mode = "minimal".into();
        assert!(!command_summaries_enabled(&settings));
        settings.output_mode = "full".into();
        assert!(command_summaries_enabled(&settings));
        settings.output_mode = "standard".into();
        assert!(command_summaries_enabled(&settings));
    }

    #[tokio::test]
    async fn summary_threshold_waits_while_command_is_running() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(wait_for_summary_threshold(Duration::from_millis(20), rx));
        assert!(task.await.unwrap_or(false));
        drop(tx);

        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        assert!(done_tx.send(()).is_ok());
        assert!(!wait_for_summary_threshold(Duration::from_secs(60), done_rx).await);

        let (_never_tx, never_rx) = tokio::sync::oneshot::channel();
        assert!(wait_for_summary_threshold(Duration::ZERO, never_rx).await);
    }

    const MCP_FAKE_SERVER: &str = r#"
import json
import os
import sys
import time

pid_file = os.environ.get("FAKE_PID_FILE")
if pid_file:
    with open(pid_file, "w", encoding="utf-8") as handle:
        handle.write(str(os.getpid()))
if os.environ.get("FAKE_MODE") == "hang_init":
    time.sleep(30)
    raise SystemExit(0)
tool_names = [name for name in os.environ.get("FAKE_TOOLS", "echo,error").split(",") if name]
tools = [
    {
        "name": name,
        "description": "Fake " + name,
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string", "description": "Text to echo"}},
            "required": ["text"],
        },
    }
    for name in tool_names
]

def send(value):
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    try:
        msg = json.loads(raw)
    except Exception:
        continue
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        protocol = msg.get("params", {}).get("protocolVersion", "2025-06-18")
        send({"jsonrpc": "2.0", "id": msg_id, "result": {"protocolVersion": protocol, "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": msg_id, "result": {"tools": tools}})
    elif method == "tools/call":
        params = msg.get("params", {})
        name = params.get("name")
        arguments = params.get("arguments") or {}
        if name == "error":
            send({"jsonrpc": "2.0", "id": msg_id, "result": {"content": [{"type": "text", "text": "boom"}], "isError": True}})
            continue
        text = "echo:" + str(arguments.get("text", ""))
        send({"jsonrpc": "2.0", "id": msg_id, "result": {"content": [{"type": "text", "text": text}], "isError": False}})
    elif msg_id is not None:
        send({"jsonrpc": "2.0", "id": msg_id, "result": {}})
"#;

    fn write_fake_mcp_script(dir: &Path) -> Result<PathBuf> {
        let path = dir.join("fake_mcp.py");
        fs::write(&path, MCP_FAKE_SERVER)?;
        Ok(path)
    }

    fn write_mcp_config(dir: &Path, servers: &serde_json::Value) -> Result<PathBuf> {
        let path = dir.join("mcp.json");
        fs::write(
            &path,
            serde_json::to_string_pretty(&json!({"mcpServers": servers}))?,
        )?;
        Ok(path)
    }

    fn enable_mcp(agent: &mut AgentSettings, config_path: PathBuf) {
        agent.mcp.enabled = true;
        agent.mcp.config_path = Some(config_path);
        agent.mcp.options = kmet_mcp::McpOptions {
            call_timeout: Duration::from_secs(2),
            startup_timeout: Duration::from_secs(2),
            shutdown_timeout: Duration::from_millis(500),
            max_output_bytes: 64 * 1024,
        };
    }

    fn process_alive(pid: &str) -> bool {
        Path::new("/proc").join(pid).exists()
    }

    async fn wait_for_process_exit(pid: &str) -> bool {
        for _ in 0..100 {
            if !process_alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        !process_alive(pid)
    }

    struct McpToolModel {
        requests: Mutex<Vec<ChatRequest>>,
        calls: Vec<(String, String, serde_json::Value)>,
    }

    #[async_trait::async_trait]
    impl ChatClient for McpToolModel {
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
                let mut events = Vec::new();
                for (id, name, args) in &self.calls {
                    events.push(Ok(StreamEvent::ToolUse(ToolUse::new(
                        id.clone(),
                        name.clone(),
                        args.clone(),
                    ))));
                }
                events.push(Ok(StreamEvent::MessageStop {
                    usage: Usage::new(100, 20),
                    stop_reason: None,
                }));
                return Ok(Box::pin(futures_util::stream::iter(events)));
            }
            Ok(Box::pin(futures_util::stream::iter([
                Ok(StreamEvent::TextDelta("done".into())),
                Ok(StreamEvent::MessageStop {
                    usage: Usage::new(100, 10),
                    stop_reason: None,
                }),
            ])))
        }
    }

    #[tokio::test]
    async fn mcp_disabled_by_default_does_not_read_config_or_spawn_servers() -> Result<()> {
        let temp = TempDir::new()?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let script = write_fake_mcp_script(temp.path())?;
        let pid_file = temp.path().join("disabled.pid");
        let config = write_mcp_config(
            temp.path(),
            &json!({
                "fake": {
                    "command": "python3",
                    "args": [script.display().to_string()],
                    "env": {"FAKE_PID_FILE": pid_file.display().to_string()}
                }
            }),
        )?;
        let info = SessionInfo {
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
        let (events, _rx) = mpsc::unbounded_channel();
        let (mut agent, _) = test_agent_settings(&transcript, 0)?;
        agent.mcp.config_path = Some(config);
        assert!(!agent.mcp.enabled);
        let mut session_prefix = None;
        let mut is_new = true;
        let prefix = ensure_session_prefix(
            &mut session_prefix,
            &mut is_new,
            &info,
            &transcript,
            &agent,
            &events,
            Id::op(),
        )
        .await
        .ok_or_else(|| anyhow::anyhow!("prefix should build"))?;
        let names: Vec<&str> = prefix.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, vec!["Bash"]);
        assert!(!pid_file.exists());
        assert!(agent.mcp.state.lock().await.is_none());

        agent.mcp.config_path = Some(temp.path().join("does-not-exist.json"));
        let mut missing_prefix = None;
        let mut missing_new = true;
        assert!(
            ensure_session_prefix(
                &mut missing_prefix,
                &mut missing_new,
                &info,
                &transcript,
                &agent,
                &events,
                Id::op(),
            )
            .await
            .is_some()
        );
        assert!(!pid_file.exists());
        Ok(())
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn mcp_tools_are_in_first_request_and_dispatch_preserves_tool_ids() -> Result<()> {
        let temp = TempDir::new()?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let script = write_fake_mcp_script(temp.path())?;
        let pid_file = temp.path().join("enabled.pid");
        let config = write_mcp_config(
            temp.path(),
            &json!({
                "fake": {
                    "command": "python3",
                    "args": [script.display().to_string()],
                    "env": {
                        "FAKE_TOOLS": "echo,error",
                        "FAKE_PID_FILE": pid_file.display().to_string()
                    }
                },
                "off": {
                    "command": "python3",
                    "args": [script.display().to_string()],
                    "disabled": true
                }
            }),
        )?;
        let info = SessionInfo {
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
        let (events, mut rx) = mpsc::unbounded_channel();
        let (mut agent, _) = test_agent_settings(&transcript, 0)?;
        enable_mcp(&mut agent, config);
        let mut session_prefix = None;
        let mut is_new = true;
        let prefix = ensure_session_prefix(
            &mut session_prefix,
            &mut is_new,
            &info,
            &transcript,
            &agent,
            &events,
            Id::op(),
        )
        .await
        .ok_or_else(|| anyhow::anyhow!("prefix should build"))?;
        let names: Vec<&str> = prefix.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, vec!["Bash", "mcp__fake__echo", "mcp__fake__error"]);
        assert_eq!(
            prefix.tools[1].input_schema["properties"]["text"]["description"],
            "Text to echo"
        );
        let mut extension_event = None;
        let mut prefix_summary = None;
        while let Ok(msg) = rx.try_recv() {
            match msg.event {
                Evt::ExtensionRefreshed(refreshed) => extension_event = Some(*refreshed),
                Evt::Info(text) if text.to_string().starts_with("Context prefix") => {
                    prefix_summary = Some(text.to_string());
                }
                _ => {}
            }
        }
        let summary = prefix_summary.ok_or_else(|| anyhow::anyhow!("missing prefix summary"))?;
        assert!(summary.contains("Tools: Bash\n  MCP: fake"));
        assert!(!summary.contains("mcp__fake__echo"));
        assert!(!summary.contains("off"));
        let refreshed = extension_event.ok_or_else(|| anyhow::anyhow!("missing MCP metadata"))?;
        assert_eq!(refreshed.mcp_servers.len(), 1);
        assert_eq!(refreshed.mcp_servers[0].name, "fake");
        assert_eq!(refreshed.mcp_servers[0].tools.len(), 2);
        assert_eq!(
            refreshed.mcp_servers[0].tools[0].qualified_name,
            "mcp__fake__echo"
        );
        assert_eq!(refreshed.mcp_servers[0].tools[0].parameters[0].name, "text");
        assert!(refreshed.mcp_servers[0].tools[0].parameters[0].required);

        let model = McpToolModel {
            requests: Mutex::new(Vec::new()),
            calls: vec![
                (
                    "call-echo".into(),
                    "mcp__fake__echo".into(),
                    json!({"text": "hi"}),
                ),
                ("call-error".into(), "mcp__fake__error".into(), json!({})),
            ],
        };
        let context = TurnContext {
            client: &model,
            info: &info,
            transcript: &transcript,
            prefix,
            model_catalog: None,
            settings: &agent,
            events: &events,
            store: None,
        };
        let steps = run_turn(
            &context,
            &mut Meter::default(),
            "use tools".into(),
            Id::op(),
            &empty_pending(),
        )
        .await?;
        assert_eq!(steps, 2);
        let requests = model
            .requests
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            requests[0]
                .tools
                .iter()
                .any(|tool| tool.name == "mcp__fake__echo")
        );
        assert_eq!(requests.len(), 2);
        let messages = transcript.load()?;
        let mut echo_result = None;
        let mut error_result = None;
        for message in &messages {
            for part in message.content.parts() {
                if let ContentPart::ToolResult(result) = part {
                    if result.tool_use_id == "call-echo" {
                        echo_result = Some(result.clone());
                    } else if result.tool_use_id == "call-error" {
                        error_result = Some(result.clone());
                    }
                }
            }
        }
        let echo_result = echo_result.ok_or_else(|| anyhow::anyhow!("missing echo result"))?;
        assert!(!echo_result.is_error);
        assert_eq!(echo_result.content.as_text(), "echo:hi");
        let error_result = error_result.ok_or_else(|| anyhow::anyhow!("missing error result"))?;
        assert!(error_result.is_error);
        assert!(error_result.content.as_text().contains("boom"));
        let mut tool_starts = Vec::new();
        let mut tool_ends = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            match msg.event {
                Evt::ToolStart(tool) => tool_starts.push(tool.id),
                Evt::ToolEnd(end) => tool_ends.push((end.tool_use_id, end.status, end.tool_name)),
                _ => {}
            }
        }
        assert_eq!(tool_starts, vec!["call-echo", "call-error"]);
        assert_eq!(tool_ends.len(), 2);
        assert_eq!(tool_ends[0].0, "call-echo");
        assert_eq!(tool_ends[1].0, "call-error");
        assert_eq!(tool_ends[1].1, ToolEndStatus::Failed);
        assert_eq!(tool_ends[0].2, "mcp__fake__echo");

        let pid = fs::read_to_string(&pid_file)?;
        assert!(process_alive(&pid));
        shutdown_mcp(&agent).await;
        assert!(
            wait_for_process_exit(&pid).await,
            "process {pid} still alive"
        );
        Ok(())
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn mcp_explicit_missing_path_notices_and_new_session_refreshes_metadata() -> Result<()> {
        let temp = TempDir::new()?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let info = SessionInfo {
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
        let (events, mut rx) = mpsc::unbounded_channel();
        let (mut agent, _) = test_agent_settings(&transcript, 0)?;
        enable_mcp(&mut agent, temp.path().join("missing.json"));
        let mut missing_prefix = None;
        let mut is_new = true;
        let prefix = ensure_session_prefix(
            &mut missing_prefix,
            &mut is_new,
            &info,
            &transcript,
            &agent,
            &events,
            Id::op(),
        )
        .await
        .ok_or_else(|| anyhow::anyhow!("prefix should build"))?;
        assert_eq!(prefix.tools.len(), 1);
        assert_eq!(prefix.tools[0].name, "Bash");
        let mut missing_notice = false;
        while let Ok(msg) = rx.try_recv() {
            if let Evt::Info(text) = msg.event
                && text.to_string().contains("not found")
            {
                missing_notice = true;
            }
        }
        assert!(missing_notice);
        shutdown_mcp(&agent).await;

        let script = write_fake_mcp_script(temp.path())?;
        let _config = write_mcp_config(
            temp.path(),
            &json!({
                "fake": {
                    "command": "python3",
                    "args": [script.display().to_string()],
                    "env": {"FAKE_TOOLS": "echo"}
                }
            }),
        )?;
        let first_id = Id::ses();
        let mut info = SessionInfo {
            session_id: first_id,
            cwd: temp.path().to_path_buf(),
            ..SessionInfo::default()
        };
        let (events, mut rx) = mpsc::unbounded_channel();
        let (mut agent, _) = test_agent_settings(&transcript, 0)?;
        enable_mcp(&mut agent, PathBuf::from("mcp.json"));
        let mut session_prefix = None;
        let mut is_new = true;
        let prefix = ensure_session_prefix(
            &mut session_prefix,
            &mut is_new,
            &info,
            &transcript,
            &agent,
            &events,
            Id::op(),
        )
        .await
        .ok_or_else(|| anyhow::anyhow!("prefix should build"))?;
        assert!(
            prefix
                .tools
                .iter()
                .any(|tool| tool.name == "mcp__fake__echo")
        );
        let mut first_refresh = None;
        while let Ok(msg) = rx.try_recv() {
            if let Evt::ExtensionRefreshed(refreshed) = msg.event {
                first_refresh = Some(refreshed.session_id);
            }
        }
        assert_eq!(first_refresh, Some(first_id));

        let second_id = Id::ses();
        info.session_id = second_id;
        session_prefix = None;
        let prefix = ensure_session_prefix(
            &mut session_prefix,
            &mut is_new,
            &info,
            &transcript,
            &agent,
            &events,
            Id::op(),
        )
        .await
        .ok_or_else(|| anyhow::anyhow!("prefix should rebuild"))?;
        assert!(
            prefix
                .tools
                .iter()
                .any(|tool| tool.name == "mcp__fake__echo")
        );
        let mut second_refresh = None;
        while let Ok(msg) = rx.try_recv() {
            if let Evt::ExtensionRefreshed(refreshed) = msg.event {
                second_refresh = Some(refreshed.session_id);
            }
        }
        assert_eq!(second_refresh, Some(second_id));
        shutdown_mcp(&agent).await;
        Ok(())
    }

    #[tokio::test]
    async fn mcp_startup_yields_to_interrupt_and_shutdown() -> Result<()> {
        let temp = TempDir::new()?;
        let script = write_fake_mcp_script(temp.path())?;
        for (op, expect_continue) in [(Op::Interrupt, true), (Op::Shutdown, false)] {
            let transcript = Transcript::new(1024 * 1024, 0)?;
            transcript.save(&[])?;
            let pid_file = temp.path().join(format!(
                "hang-{}.pid",
                if expect_continue {
                    "interrupt"
                } else {
                    "shutdown"
                }
            ));
            let config = write_mcp_config(
                temp.path(),
                &json!({
                    "hang": {
                        "command": "python3",
                        "args": [script.display().to_string()],
                        "env": {
                            "FAKE_MODE": "hang_init",
                            "FAKE_PID_FILE": pid_file.display().to_string()
                        }
                    }
                }),
            )?;
            let (events, _rx) = mpsc::unbounded_channel();
            let (mut agent, _) = test_agent_settings(&transcript, 0)?;
            enable_mcp(&mut agent, config);
            agent.mcp.options.startup_timeout = Duration::from_secs(5);
            let mut info = SessionInfo {
                cwd: PathBuf::from("."),
                ..SessionInfo::default()
            };
            let backend: Arc<dyn ChatClient> = Arc::new(McpToolModel {
                requests: Mutex::new(Vec::new()),
                calls: Vec::new(),
            });
            let catalog = SharedCatalog::default();
            let (ops_tx, mut ops_rx) = mpsc::channel(4);
            let sender = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = ops_tx.send(ante_protocol_shape::op_msg(op)).await;
            });
            let mut queued = VecDeque::from([(Id::op(), "prompt".into(), false)]);
            let mut session_prefix = None;
            let mut is_new = true;
            let mut meter = Meter::default();
            let mut persisted = false;
            let mut deferred = VecDeque::new();
            let started = Instant::now();
            let keep = handle_queued_user_inputs(
                &mut queued,
                &backend,
                &mut info,
                &mut session_prefix,
                &mut is_new,
                &transcript,
                &agent,
                &catalog,
                &events,
                &mut ops_rx,
                &mut meter,
                None,
                &mut persisted,
                &mut deferred,
            )
            .await;
            let elapsed = started.elapsed();
            sender.await?;
            assert_eq!(keep, expect_continue);
            assert!(
                elapsed < Duration::from_secs(1),
                "MCP startup blocked for {elapsed:?}"
            );
            assert!(agent.mcp.state.lock().await.is_none());
            if pid_file.is_file() {
                let pid = fs::read_to_string(&pid_file)?;
                assert!(
                    wait_for_process_exit(&pid).await,
                    "process {pid} still alive"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn mcp_connects_before_first_prompt_and_disconnect_stops_server() -> Result<()> {
        let temp = TempDir::new()?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let script = write_fake_mcp_script(temp.path())?;
        let pid_file = temp.path().join("start.pid");
        let config = write_mcp_config(
            temp.path(),
            &json!({
                "fake": {
                    "command": "python3",
                    "args": [script.display().to_string()],
                    "env": {
                        "FAKE_TOOLS": "echo",
                        "FAKE_PID_FILE": pid_file.display().to_string()
                    }
                }
            }),
        )?;
        let info = SessionInfo {
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
        let (events, mut rx) = mpsc::unbounded_channel();
        let (mut agent, _) = test_agent_settings(&transcript, 0)?;
        enable_mcp(&mut agent, config);
        let (_ops_tx, mut ops_rx) = mpsc::channel(4);
        let mut deferred = VecDeque::new();
        let wait =
            connect_mcp_with_ops(&agent, &info, &events, Id::op(), &mut ops_rx, &mut deferred)
                .await;
        assert!(matches!(wait, McpWait::Ready));
        assert!(agent.mcp.state.lock().await.is_some());
        let mut refreshed = None;
        while let Ok(msg) = rx.try_recv() {
            if let Evt::ExtensionRefreshed(state) = msg.event {
                refreshed = Some(*state);
            }
        }
        let state = refreshed.ok_or_else(|| anyhow::anyhow!("missing startup refresh"))?;
        assert_eq!(state.mcp_servers.len(), 1);
        assert_eq!(state.mcp_servers[0].tools.len(), 1);
        let pid = fs::read_to_string(&pid_file)?;
        assert!(process_alive(&pid));

        disconnect_mcp(&agent, "fake", &info, &events, Id::op()).await;
        let mut refreshed_after = None;
        let mut notice = None;
        while let Ok(msg) = rx.try_recv() {
            match msg.event {
                Evt::ExtensionRefreshed(state) => refreshed_after = Some(*state),
                Evt::Info(text) if text.to_string().contains("Disconnected MCP server") => {
                    notice = Some(text.to_string());
                }
                _ => {}
            }
        }
        let state = refreshed_after.ok_or_else(|| anyhow::anyhow!("missing disconnect refresh"))?;
        assert_eq!(state.mcp_servers[0].name, "fake");
        assert!(state.mcp_servers[0].tools.is_empty());
        assert!(notice.is_some());
        assert!(wait_for_process_exit(&pid).await);
        {
            let guard = agent.mcp.state.lock().await;
            let manager = guard
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing manager"))?;
            assert!(!manager.reports()[0].connected);
            assert_eq!(manager.tools().len(), 0);
            let error = manager
                .call_tool("mcp__fake__echo", json!({"text": "hi"}))
                .await
                .err()
                .map_or_else(String::new, |error| error.to_string());
            assert!(error.contains("Unknown tool") || error.contains("not connected"));
        }
        shutdown_mcp(&agent).await;
        Ok(())
    }

    #[tokio::test]
    async fn mcp_startup_failure_is_a_notice_and_does_not_block_bash_or_good_servers() -> Result<()>
    {
        let temp = TempDir::new()?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let script = write_fake_mcp_script(temp.path())?;
        let config = write_mcp_config(
            temp.path(),
            &json!({
                "bad": {
                    "command": "/definitely/not/a/real/mcp-server",
                    "args": []
                },
                "good": {
                    "command": "python3",
                    "args": [script.display().to_string()],
                    "env": {"FAKE_TOOLS": "echo"}
                }
            }),
        )?;
        let info = SessionInfo {
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
        let (events, mut rx) = mpsc::unbounded_channel();
        let (mut agent, _) = test_agent_settings(&transcript, 0)?;
        enable_mcp(&mut agent, config);
        let mut session_prefix = None;
        let mut is_new = true;
        let prefix = ensure_session_prefix(
            &mut session_prefix,
            &mut is_new,
            &info,
            &transcript,
            &agent,
            &events,
            Id::op(),
        )
        .await
        .ok_or_else(|| anyhow::anyhow!("prefix should build"))?;
        let names: Vec<&str> = prefix.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, vec!["Bash", "mcp__good__echo"]);
        let mut noticed = false;
        let mut reports = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            match msg.event {
                Evt::Info(text)
                    if text.to_string().contains("bad")
                        && text.to_string().contains("failed to start") =>
                {
                    noticed = true;
                }
                Evt::ExtensionRefreshed(refreshed) => reports = refreshed.mcp_servers,
                _ => {}
            }
        }
        assert!(noticed);
        assert!(
            reports
                .iter()
                .any(|server| server.name == "bad" && server.tools.is_empty())
        );
        assert!(
            reports
                .iter()
                .any(|server| server.name == "good" && server.tools.len() == 1)
        );

        let model = McpToolModel {
            requests: Mutex::new(Vec::new()),
            calls: vec![(
                "call-bash".into(),
                "Bash".into(),
                json!({"command": "echo ok"}),
            )],
        };
        let context = TurnContext {
            client: &model,
            info: &info,
            transcript: &transcript,
            prefix,
            model_catalog: None,
            settings: &agent,
            events: &events,
            store: None,
        };
        let steps = run_turn(
            &context,
            &mut Meter::default(),
            "run bash".into(),
            Id::op(),
            &empty_pending(),
        )
        .await?;
        assert_eq!(steps, 2);
        let messages = transcript.load()?;
        assert!(messages.iter().any(|message| {
            message.content.parts().iter().any(|part| {
                matches!(part, ContentPart::ToolResult(result) if result.tool_use_id == "call-bash" && !result.is_error && result.content.as_text().contains("ok"))
            })
        }));
        shutdown_mcp(&agent).await;
        Ok(())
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
        let mut transcript = Transcript::new(1024 * 1024, 0)?;
        let (events, _rx) = mpsc::unbounded_channel();
        let logger = SessionLogger::new();
        start_session(
            &mut info,
            &mut transcript,
            Some(&store),
            &logger,
            &events,
            Id::op(),
        );
        let expected_log = store.log_path(&info.session_id)?;
        assert!(expected_log.is_file());
        assert!(fs::read_to_string(&expected_log)?.contains("Started session"));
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
            effort: Some(Effort::High),
            title: Some("Saved title".into()),
        })?;
        store.append_messages(&saved_id, &[Message::user_text("saved prompt".into())])?;
        let mut info = SessionInfo {
            cwd: PathBuf::from("/active/cwd"),
            ..SessionInfo::default()
        };
        info.provider.id = "active-provider".into();
        info.model.id = "active-model".into();
        info.model.effort = Some(Effort::Low);
        let mut transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let (events, _rx) = mpsc::unbounded_channel();
        let logger = SessionLogger::new();
        let resumed = resume_session(
            saved_id,
            &mut info,
            &mut transcript,
            Some(&store),
            &logger,
            &events,
            Id::op(),
        );
        assert!(matches!(resumed, ResumeOutcome::Writable(_)));
        assert_eq!(info.session_id, saved_id);
        assert_eq!(info.title.as_deref(), Some("Saved title"));
        assert_eq!(info.provider.id, "active-provider");
        assert_eq!(info.model.id, "saved-model");
        assert_eq!(info.model.effort, Some(Effort::High));
        assert_eq!(info.cwd, PathBuf::from("/active/cwd"));
        assert_eq!(transcript.load()?[0].content.as_text(), "saved prompt");
        Ok(())
    }

    #[test]
    fn resume_while_session_locked_opens_read_only_then_recovers() -> Result<()> {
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
            git_branch: None,
            provider: "saved-provider".into(),
            model: "saved-model".into(),
            effort: Some(Effort::High),
            title: Some("Saved title".into()),
        })?;
        store.append_messages(&saved_id, &[Message::user_text("saved prompt".into())])?;
        let held_lock = store.try_lock_session(&saved_id)?.context("held lock")?;

        let mut info = SessionInfo::default();
        info.model.id = "active-model".into();
        let mut transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let temp_transcript_path = transcript.path();
        let (events, mut rx) = mpsc::unbounded_channel();
        let logger = SessionLogger::new();
        let outcome = resume_session(
            saved_id,
            &mut info,
            &mut transcript,
            Some(&store),
            &logger,
            &events,
            Id::op(),
        );
        assert!(matches!(outcome, ResumeOutcome::ReadOnly));
        assert_eq!(info.session_id, saved_id);
        assert_eq!(info.title.as_deref(), Some("Saved title"));
        assert_eq!(info.model.id, "saved-model");
        assert_eq!(info.model.effort, Some(Effort::High));
        assert_eq!(transcript.path(), temp_transcript_path);
        let mut saw_start = false;
        let mut saw_read_only = false;
        while let Ok(msg) = rx.try_recv() {
            match msg.event {
                Evt::SessionStart(start) if start.session_id == saved_id => saw_start = true,
                Evt::Info(text) if text.to_string().contains("read-only") => saw_read_only = true,
                _ => {}
            }
        }
        assert!(saw_start);
        assert!(saw_read_only);
        drop(held_lock);

        let outcome = resume_session(
            saved_id,
            &mut info,
            &mut transcript,
            Some(&store),
            &logger,
            &events,
            Id::op(),
        );
        assert!(matches!(outcome, ResumeOutcome::Writable(_)));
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

    #[tokio::test]
    async fn model_edit_emits_info_notice_with_message_counts() -> Result<()> {
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[
            Message::user_text("old 1".into()),
            Message::model("old 2".into()),
        ])?;
        let replacement = Message::user_text("short version".into());
        let json = serde_json::to_string(&[&replacement])?;
        let client = FakeModel {
            command: format!("printf '%s' '{json}' > \"$FREEHAND_TRANSCRIPT\""),
            requests: Mutex::default(),
        };
        let (events, mut rx) = mpsc::unbounded_channel();
        let (settings, prefix) = test_agent_settings(&transcript, 0)?;
        let info = SessionInfo {
            session_id: Id::ses(),
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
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

        let mut notices = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Evt::Info(text) = msg.event {
                notices.push(text.to_string());
            }
        }
        assert!(
            notices
                .iter()
                .any(|notice| notice == "Model edited the transcript (3 -> 1 message)."),
            "expected transcript edit info notice, got: {notices:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn unchanged_transcript_does_not_emit_edit_notice() -> Result<()> {
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let client = FakeModel {
            command: "true".into(),
            requests: Mutex::default(),
        };
        let (events, mut rx) = mpsc::unbounded_channel();
        let (settings, prefix) = test_agent_settings(&transcript, 0)?;
        let info = SessionInfo {
            session_id: Id::ses(),
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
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

        let mut notices = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Evt::Info(text) = msg.event {
                notices.push(text.to_string());
            }
        }
        assert!(
            !notices
                .iter()
                .any(|notice| notice.starts_with("Model edited the transcript")),
            "unexpected transcript edit info notice: {notices:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn storage_failure_on_model_edit_does_not_emit_edit_notice() -> Result<()> {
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
        let replacement = Message::user_text("short version".into());
        let json = serde_json::to_string(&[&replacement])?;
        let client = FakeModel {
            command: format!("printf '%s' '{json}' > \"$FREEHAND_TRANSCRIPT\""),
            requests: Mutex::default(),
        };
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

        let mut notices = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Evt::Info(text) = msg.event {
                notices.push(text.to_string());
            }
        }
        assert!(
            !notices
                .iter()
                .any(|notice| notice.starts_with("Model edited the transcript")),
            "unexpected transcript edit info notice after failed save: {notices:?}"
        );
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

    #[test]
    fn bound_transcript_lives_in_persistent_directory() -> Result<()> {
        let temp = TempDir::new()?;
        let dir = temp.path().join("transcripts").join("ses_test");
        let mut transcript = Transcript::new(1024 * 1024, 1)?;
        transcript.bind(dir.clone())?;
        transcript.save(&[Message::user_text("keep me".into())])?;
        assert!(dir.join("transcript.json").is_file());
        assert!(dir.join("recent.json").is_file());

        let mut reopened = Transcript::new(1024 * 1024, 1)?;
        reopened.bind(dir)?;
        let loaded = reopened.load()?;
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
    async fn update_session_persists_model_and_effort_for_resume() -> Result<()> {
        use crate::session_store::SessionStoreConfig;

        let temp = TempDir::new()?;
        let store = SessionStore::open(SessionStoreConfig {
            dir: Some(temp.path().to_path_buf()),
            max_sessions: None,
            transcript_limit_bytes: 1024 * 1024,
        })?;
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
            model: "old-model".into(),
            effort: None,
            title: None,
        })?;
        let client = FakeModel {
            command: String::new(),
            requests: Mutex::default(),
        };
        let (events, _rx) = mpsc::unbounded_channel();
        let mut info = info;
        update_session(
            SessionUpdate {
                model: Some(ante_protocol_shape::ModelSpec {
                    id: "new-model".into(),
                    context_limit: Some(64_000),
                    effort: Some(Effort::High),
                    ..Default::default()
                }),
                ..Default::default()
            },
            &client,
            None,
            Some(&store),
            true,
            &mut info,
            &events,
            Id::op(),
        )
        .await;
        let loaded = store.load_transcript(&info.session_id)?;
        assert_eq!(loaded.meta.model, "new-model");
        assert_eq!(loaded.meta.effort, Some(Effort::High));
        Ok(())
    }

    #[tokio::test]
    async fn rename_during_running_turn_updates_store_without_waiting() -> Result<()> {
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
            title: Some("initial".into()),
        })?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let client = FakeModel {
            command: "sleep 0.2".into(),
            requests: Mutex::default(),
        };
        let (events, mut rx) = mpsc::unbounded_channel();
        let (ops_tx, mut ops_rx) = mpsc::channel(8);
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
        let rename_id = Id::op();
        ops_tx
            .send(OpMsg {
                id: rename_id,
                op: Op::UpdateSession(SessionUpdate {
                    title: Some("renamed mid turn".into()),
                    ..Default::default()
                }),
            })
            .await?;

        let mut deferred = VecDeque::new();
        let mut updated_title = TitleUpdate::Unchanged;
        let leftover = handle_user_turn_with_deferred(
            &context,
            &mut Meter::default(),
            "task".into(),
            Id::op(),
            &mut ops_rx,
            &mut deferred,
            &mut updated_title,
        )
        .await;
        assert!(leftover.is_some());
        assert_eq!(
            updated_title,
            TitleUpdate::Set(Some("renamed mid turn".into()))
        );
        assert_eq!(
            store.load_transcript(&info.session_id)?.title.as_deref(),
            Some("renamed mid turn")
        );

        let mut saw_updated = false;
        let mut saw_wait = false;
        while let Ok(msg) = rx.try_recv() {
            match msg.event {
                Evt::SessionUpdated(updated)
                    if msg.parent == Some(rename_id)
                        && updated.title.as_deref() == Some("renamed mid turn") =>
                {
                    saw_updated = true;
                }
                Evt::Info(text) if text.to_string() == "Wait for the running turn." => {
                    saw_wait = true;
                }
                _ => {}
            }
        }
        assert!(saw_updated, "expected SessionUpdated event during turn");
        assert!(
            !saw_wait,
            "rename should not emit Wait for the running turn"
        );
        Ok(())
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

    #[tokio::test]
    async fn prefix_is_built_lazily_and_summary_emits_only_on_first_input_of_new_session()
    -> Result<()> {
        let mut transcript = Transcript::new(1024 * 1024, 2)?;
        let mut info = SessionInfo {
            cwd: PathBuf::from("."),
            ..SessionInfo::default()
        };
        let (agent, _) = test_agent_settings(&transcript, 2)?;

        // start_session does not emit a prefix summary.
        let (events, mut rx) = mpsc::unbounded_channel();
        let logger = SessionLogger::new();
        start_session(&mut info, &mut transcript, None, &logger, &events, Id::op());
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
            .await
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
            .await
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
            .await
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
            .await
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

    #[test]
    fn output_offload_helpers_sanitize_ids_and_keep_utf8_previews_safe() {
        assert_eq!(sanitize_tool_use_id("call/big id"), "call_big_id");
        assert_eq!(sanitize_tool_use_id(""), "tool");
        let text = format!("{}middle{}", "é".repeat(80), "终".repeat(80));
        let stub = format_output_stub(Path::new("/tmp/outputs/0001-x.txt"), &text, 15);
        assert!(stub.contains("full output file: /tmp/outputs/0001-x.txt"));
        assert!(stub.contains(&format!("{} bytes, 1 lines", text.len())));
        assert!(stub.contains("rg, sed, head, or tail"));
        assert!(stub.contains("--- head ---"));
        assert!(stub.contains("--- tail ---"));
        assert!(stub.contains('é'));
        assert!(stub.contains('终'));
        let tiny = format_output_stub(Path::new("/tmp/x.txt"), "abc", 1);
        assert!(!tiny.contains("--- head ---"));
        assert!(tiny.contains("--- tail ---"));
    }

    #[test]
    fn resumed_outputs_continue_after_highest_existing_prefix() -> Result<()> {
        let session = TempDir::new()?;
        let outputs = session.path().join("outputs");
        fs::create_dir_all(&outputs)?;
        fs::write(outputs.join("0003-old.txt"), b"old")?;
        fs::write(outputs.join("0012-keep.txt"), b"keep")?;
        fs::write(outputs.join("notes.txt"), b"ignore")?;
        let mut transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.bind(session.path().to_path_buf())?;
        let path = transcript.write_tool_output("new", "fresh")?;
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("0013-new.txt")
        );
        assert_eq!(fs::read(outputs.join("0012-keep.txt"))?, b"keep");
        Ok(())
    }

    #[tokio::test]
    async fn large_tool_outputs_are_offloaded_with_matching_tui_stub() -> Result<()> {
        let dir = TempDir::new()?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let (events, mut rx) = mpsc::unbounded_channel();
        let (mut settings, _prefix) = test_agent_settings(&transcript, 0)?;
        settings.bash_output_bytes = 1_048_576;
        settings.context.offload_output_bytes = 256;
        settings.context.offload_preview_bytes = 64;
        let call = ToolUse::new(
            "call/big",
            "Bash",
            json!({"command": "printf 'start-'; head -c 500 /dev/zero | tr '\\0' x; printf '%s\\n' '-end'"}),
        );
        let reply = Message::new(
            Role::Model,
            Content::Parts(vec![ContentPart::ToolUse(call)]),
        );
        let (results, ran_tool) = run_tool_calls(
            &reply,
            &transcript,
            dir.path(),
            Id::ses(),
            Id::op(),
            &events,
            &settings,
        )
        .await;
        assert!(ran_tool);
        let Some(ContentPart::ToolResult(result)) = results.first() else {
            bail!("missing tool result");
        };
        assert!(!result.is_error);
        let output = result.content.as_text();
        assert!(output.contains("full output file: "));
        assert!(output.contains("bytes, 2 lines"));
        assert!(output.contains("rg, sed, head, or tail"));
        assert!(output.contains("start-"));
        assert!(output.contains("-end"));
        assert!(!output.contains(&"x".repeat(500)));
        let path = output
            .lines()
            .find_map(|line| line.strip_prefix("full output file: "))
            .context("stub file path")?;
        let path = PathBuf::from(path);
        assert!(path.is_absolute());
        assert!(path.starts_with(transcript.outputs_dir()));
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("0001-call_big.txt")
        );
        let saved = fs::read_to_string(&path)?;
        assert!(saved.starts_with("stdout:\nstart-"));
        assert!(saved.contains("-end\n"));
        let end = rx
            .try_recv()
            .into_iter()
            .chain(std::iter::from_fn(|| rx.try_recv().ok()))
            .find_map(|msg| match msg.event {
                Evt::ToolEnd(end) => Some(end),
                _ => None,
            })
            .context("missing ToolEnd event")?;
        assert_eq!(end.result_json, json!(output));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(transcript.outputs_dir())?.permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        }
        Ok(())
    }

    #[tokio::test]
    async fn disabled_and_small_outputs_stay_inline_without_outputs_dir() -> Result<()> {
        let dir = TempDir::new()?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let (events, _rx) = mpsc::unbounded_channel();
        let (mut settings, _prefix) = test_agent_settings(&transcript, 0)?;
        settings.bash_output_bytes = 1_048_576;

        settings.context.offload_output_bytes = 1024;
        let small = ToolUse::new("small", "Bash", json!({"command": "printf small"}));
        let reply = Message::new(
            Role::Model,
            Content::Parts(vec![ContentPart::ToolUse(small)]),
        );
        let (results, _) = run_tool_calls(
            &reply,
            &transcript,
            dir.path(),
            Id::ses(),
            Id::op(),
            &events,
            &settings,
        )
        .await;
        let Some(ContentPart::ToolResult(result)) = results.first() else {
            bail!("missing tool result");
        };
        let small_text = result.content.as_text();
        assert!(small_text.contains("small"));
        assert!(!small_text.contains("full output file"));
        assert!(!transcript.outputs_dir().exists());

        settings.context.offload_output_bytes = 0;
        let large = ToolUse::new(
            "large",
            "Bash",
            json!({"command": "head -c 2000 /dev/zero | tr '\\0' q"}),
        );
        let reply = Message::new(
            Role::Model,
            Content::Parts(vec![ContentPart::ToolUse(large)]),
        );
        let (results, _) = run_tool_calls(
            &reply,
            &transcript,
            dir.path(),
            Id::ses(),
            Id::op(),
            &events,
            &settings,
        )
        .await;
        let Some(ContentPart::ToolResult(result)) = results.first() else {
            bail!("missing tool result");
        };
        let large_text = result.content.as_text();
        assert!(large_text.contains(&"q".repeat(2000)));
        assert!(!large_text.contains("full output file"));
        assert!(!transcript.outputs_dir().exists());
        Ok(())
    }

    #[tokio::test]
    async fn failed_large_bash_output_keeps_error_prefix_and_write_errors_fall_back_inline()
    -> Result<()> {
        let dir = TempDir::new()?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let (events, _rx) = mpsc::unbounded_channel();
        let (mut settings, _prefix) = test_agent_settings(&transcript, 0)?;
        settings.bash_output_bytes = 1_048_576;
        settings.context.offload_output_bytes = 256;
        settings.context.offload_preview_bytes = 64;
        let call = ToolUse::new(
            "fail/big",
            "Bash",
            json!({"command": "head -c 400 /dev/zero | tr '\\0' e; exit 7"}),
        );
        let reply = Message::new(
            Role::Model,
            Content::Parts(vec![ContentPart::ToolUse(call)]),
        );
        let (results, _) = run_tool_calls(
            &reply,
            &transcript,
            dir.path(),
            Id::ses(),
            Id::op(),
            &events,
            &settings,
        )
        .await;
        let Some(ContentPart::ToolResult(result)) = results.first() else {
            bail!("missing tool result");
        };
        assert!(result.is_error);
        let output = result.content.as_text();
        assert!(output.starts_with("Bash exited with Some(7): "));
        assert!(output.contains("full output file: "));
        let path = output
            .lines()
            .find_map(|line| line.strip_prefix("full output file: "))
            .context("stub file path")?;
        let saved = fs::read_to_string(path)?;
        assert!(!saved.starts_with("Bash exited with"));
        assert!(saved.starts_with("stdout:\n"));

        // A file where the outputs directory belongs forces a write failure.
        if transcript.outputs_dir().exists() {
            fs::remove_dir_all(transcript.outputs_dir())?;
        }
        fs::write(transcript.outputs_dir(), b"not a dir")?;
        let call = ToolUse::new(
            "fallback",
            "Bash",
            json!({"command": "head -c 400 /dev/zero | tr '\\0' f"}),
        );
        let reply = Message::new(
            Role::Model,
            Content::Parts(vec![ContentPart::ToolUse(call)]),
        );
        let (results, _) = run_tool_calls(
            &reply,
            &transcript,
            dir.path(),
            Id::ses(),
            Id::op(),
            &events,
            &settings,
        )
        .await;
        let Some(ContentPart::ToolResult(result)) = results.first() else {
            bail!("missing tool result");
        };
        let output = result.content.as_text();
        assert!(!output.contains("full output file"));
        assert!(output.contains(&"f".repeat(400)));
        Ok(())
    }

    #[tokio::test]
    async fn bash_receives_outputs_directory_in_environment() -> Result<()> {
        let dir = TempDir::new()?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let (events, _rx) = mpsc::unbounded_channel();
        let (settings, _prefix) = test_agent_settings(&transcript, 0)?;
        let call = ToolUse::new(
            "env-check",
            "Bash",
            json!({"command": "printf '%s' \"$FREEHAND_OUTPUTS\""}),
        );
        let output = bash(
            &call,
            &transcript,
            dir.path(),
            Id::ses(),
            Id::op(),
            &events,
            &settings,
        )
        .await?;
        assert_eq!(
            output,
            format!("stdout:\n{}", transcript.outputs_dir().display())
        );
        Ok(())
    }

    #[tokio::test]
    async fn large_mcp_result_is_offloaded() -> Result<()> {
        let temp = TempDir::new()?;
        let transcript = Transcript::new(1024 * 1024, 0)?;
        transcript.save(&[])?;
        let script = write_fake_mcp_script(temp.path())?;
        let config = write_mcp_config(
            temp.path(),
            &json!({
                "fake": {
                    "command": "python3",
                    "args": [script.display().to_string()]
                }
            }),
        )?;
        let info = SessionInfo {
            cwd: temp.path().to_path_buf(),
            ..SessionInfo::default()
        };
        let (events, _rx) = mpsc::unbounded_channel();
        let (mut settings, _) = test_agent_settings(&transcript, 0)?;
        settings.context.offload_output_bytes = 80;
        settings.context.offload_preview_bytes = 32;
        enable_mcp(&mut settings, config);
        let mut session_prefix = None;
        let mut is_new = true;
        ensure_session_prefix(
            &mut session_prefix,
            &mut is_new,
            &info,
            &transcript,
            &settings,
            &events,
            Id::op(),
        )
        .await
        .context("prefix with MCP should build")?;
        let call = ToolUse::new(
            "mcp-big",
            "mcp__fake__echo",
            json!({"text": "z".repeat(300)}),
        );
        let reply = Message::new(
            Role::Model,
            Content::Parts(vec![ContentPart::ToolUse(call)]),
        );
        let (results, _) = run_tool_calls(
            &reply,
            &transcript,
            temp.path(),
            Id::ses(),
            Id::op(),
            &events,
            &settings,
        )
        .await;
        let Some(ContentPart::ToolResult(result)) = results.first() else {
            bail!("missing MCP result");
        };
        assert!(!result.is_error);
        let output = result.content.as_text();
        assert!(output.contains("full output file: "));
        assert!(output.contains("0001-mcp-big.txt"));
        assert!(output.contains("rg, sed, head, or tail"));
        shutdown_mcp(&settings).await;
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
        let output = bash(
            &call,
            &transcript,
            dir.path(),
            Id::ses(),
            Id::op(),
            &events,
            &settings,
        )
        .await?;
        assert!(output.contains(&dir.path().display().to_string()));
        assert!(output.starts_with("stdout:\n"));
        assert!(output.contains("stderr:\nerr"));

        settings.bash_output_bytes = 32;
        let call = ToolUse::new(
            "c2",
            "Bash",
            json!({"command": "head -c 100 /dev/zero | tr '\\0' a; head -c 100 /dev/zero | tr '\\0' b >&2"}),
        );
        let output = bash(
            &call,
            &transcript,
            dir.path(),
            Id::ses(),
            Id::op(),
            &events,
            &settings,
        )
        .await?;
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
