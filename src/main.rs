//! pi-acpinator — an ACP agent that drives `pi --mode rpc`.

mod acp;
mod pi;
mod temp;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[cfg(feature = "mcp-passthrough")]
use agent_client_protocol::schema::v1::McpCapabilities;
use agent_client_protocol::schema::v1::{
    AgentCapabilities, CancelNotification, ContentBlock, ContentChunk, CurrentModeUpdate,
    InitializeRequest, InitializeResponse, LoadSessionRequest, LoadSessionResponse, McpServer,
    NewSessionRequest, NewSessionResponse, PermissionOption, PermissionOptionId,
    PermissionOptionKind, PromptCapabilities, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, SessionConfigOption, SessionId,
    SessionMode, SessionModeId, SessionModeState, SessionNotification, SessionUpdate,
    SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
    SetSessionModeResponse, StopReason, ToolCall, ToolCallId, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind,
};
use agent_client_protocol::{Agent, Client, ConnectionTo, Stdio};
use tokio::sync::Mutex;

use crate::acp::translate;
use crate::pi::client::{PiClient, PiIncoming};
use crate::pi::events::{
    Command, Event, ExtensionUiRequest, ExtensionUiResponse, Image, ImageKind, Incoming,
};
use crate::temp::TempFile;

const PI_STATE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_PERMISSION_TIMEOUT: Duration = Duration::from_secs(300);

const MODEL_CONFIG_ID: &str = "model";

/// Every level pi accepts; a session advertises the subset its model supports.
const THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApprovalMode {
    Off,
    Mutating,
    All,
}

impl ApprovalMode {
    fn from_env() -> Self {
        match std::env::var("PI_ACPINATOR_APPROVAL")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "off" => Self::Off,
            "all" => Self::All,
            _ => Self::Mutating,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Mutating => "mutating",
            Self::All => "all",
        }
    }
}

#[derive(Clone)]
struct Config {
    approval: ApprovalMode,
    gate_path: Option<Arc<str>>,
}

struct Session {
    pi: Arc<PiClient>,
    incoming: Mutex<PiIncoming>,
    turn_lock: Mutex<()>,
    cwd: PathBuf,
    aborted: AtomicBool,
    #[cfg(feature = "mcp-passthrough")]
    _mcp_config: Option<TempFile>,
    #[cfg(feature = "mcp-passthrough")]
    mcp_key: Option<u64>,
}

#[derive(Clone)]
struct State {
    sessions: Arc<Mutex<HashMap<SessionId, Arc<Session>>>>,
    config: Config,
}

impl State {
    async fn session(&self, session_id: &SessionId) -> Option<Arc<Session>> {
        self.sessions.lock().await.get(session_id).cloned()
    }

    async fn insert_session(&self, session_id: SessionId, session: Arc<Session>) {
        self.sessions.lock().await.insert(session_id, session);
    }

    async fn remove_session_if_same(&self, session_id: &SessionId, session: &Arc<Session>) {
        let mut sessions = self.sessions.lock().await;
        if sessions
            .get(session_id)
            .is_some_and(|current| Arc::ptr_eq(current, session))
        {
            sessions.remove(session_id);
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();

    let approval = ApprovalMode::from_env();
    let gate = if approval == ApprovalMode::Off {
        None
    } else {
        Some(TempFile::write(
            "-gate.ts",
            include_str!("../assets/permission-gate.ts"),
        )?)
    };
    let config = Config {
        approval,
        gate_path: gate
            .as_ref()
            .map(|g| Arc::from(g.path().to_string_lossy().as_ref())),
    };

    let state = State {
        sessions: Arc::new(Mutex::new(HashMap::new())),
        config,
    };

    let serve = Agent
        .builder()
        .name("pi-acpinator")
        .on_receive_request(
            async move |req: InitializeRequest, responder, _conn| {
                responder.respond(
                    InitializeResponse::new(req.protocol_version)
                        .agent_capabilities(agent_capabilities()),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |req: NewSessionRequest, responder, _conn: ConnectionTo<Client>| {
                    match start_session(&state, req.cwd, req.mcp_servers).await {
                        Ok((session_id, setup)) => responder.respond(
                            NewSessionResponse::new(session_id)
                                .modes(Some(setup.modes))
                                .config_options(Some(setup.config_options)),
                        ),
                        Err(err) => responder.respond_with_error(
                            agent_client_protocol::util::internal_error(err.to_string()),
                        ),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |req: LoadSessionRequest, responder, conn: ConnectionTo<Client>| {
                    match load_session(&state, &req, &conn).await {
                        Ok(setup) => responder.respond(
                            LoadSessionResponse::new()
                                .modes(Some(setup.modes))
                                .config_options(Some(setup.config_options)),
                        ),
                        Err(err) => responder.respond_with_error(
                            agent_client_protocol::util::internal_error(err.to_string()),
                        ),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |req: PromptRequest, responder, conn: ConnectionTo<Client>| {
                    let session = state.session(&req.session_id).await;
                    let Some(session) = session else {
                        return responder.respond_with_error(
                            agent_client_protocol::util::internal_error(format!(
                                "unknown session: {}",
                                req.session_id.0
                            )),
                        );
                    };
                    let task_conn = conn.clone();
                    let cleanup_state = state.clone();
                    let cleanup_session = session.clone();
                    let session_id = req.session_id.clone();
                    conn.spawn(async move {
                        let result = run_prompt(session, req, task_conn).await;
                        let remove_session = match &result {
                            Ok(run) => !run.session_alive,
                            Err(_) => true,
                        };
                        if remove_session {
                            cleanup_state
                                .remove_session_if_same(&session_id, &cleanup_session)
                                .await;
                        }
                        let _ = match result {
                            Ok(PromptRun {
                                outcome: Ok(stop_reason),
                                ..
                            }) => responder.respond(PromptResponse::new(stop_reason)),
                            Ok(PromptRun {
                                outcome: Err(message),
                                ..
                            }) => responder.respond_with_error(
                                agent_client_protocol::util::internal_error(message),
                            ),
                            Err(err) => responder.respond_with_error(
                                agent_client_protocol::util::internal_error(err.to_string()),
                            ),
                        };
                        Ok(())
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let state = state.clone();
                async move |note: CancelNotification, _conn: ConnectionTo<Client>| {
                    if let Some(session) = state.session(&note.session_id).await {
                        session.aborted.store(true, Ordering::SeqCst);
                        let _ = session.pi.send(Command::Abort { id: None }).await;
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |req: SetSessionModeRequest, responder, _conn: ConnectionTo<Client>| {
                    match set_session_mode(&state, &req).await {
                        Ok(()) => responder.respond(SetSessionModeResponse::new()),
                        Err(err) => responder.respond_with_error(
                            agent_client_protocol::util::internal_error(err.to_string()),
                        ),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |req: SetSessionConfigOptionRequest,
                            responder,
                            conn: ConnectionTo<Client>| {
                    match set_config_option(&state, &req, &conn).await {
                        Ok(options) => {
                            responder.respond(SetSessionConfigOptionResponse::new(options))
                        }
                        Err(err) => responder.respond_with_error(
                            agent_client_protocol::util::internal_error(err.to_string()),
                        ),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_to(Stdio::new());

    // Serve until the client disconnects or terminates us; a signal has to unwind
    // normally so the temp files (MCP configs hold client secrets) are unlinked
    // — sessions first, then the gate extension they were spawned with.
    tokio::select! {
        result = serve => result.map_err(|err| anyhow::anyhow!("{err}"))?,
        _ = terminated() => {}
    }
    Ok(())
}

async fn terminated() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(terminate) => terminate,
            Err(err) => {
                tracing::warn!(%err, "cannot watch SIGTERM");
                return std::future::pending().await;
            }
        };
        tokio::select! {
            _ = terminate.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

/// Modes + config options advertised to the client for a session.
struct SessionSetup {
    modes: SessionModeState,
    config_options: Vec<SessionConfigOption>,
}

fn agent_capabilities() -> AgentCapabilities {
    let capabilities = AgentCapabilities::new()
        .load_session(true)
        .prompt_capabilities(PromptCapabilities::new().image(true));
    #[cfg(feature = "mcp-passthrough")]
    let capabilities = capabilities.mcp_capabilities(McpCapabilities::new().http(true).sse(true));
    capabilities
}

struct SpawnedPi {
    pi: PiClient,
    incoming: PiIncoming,
    setup: SessionSetup,
    #[cfg(feature = "mcp-passthrough")]
    mcp_config: Option<TempFile>,
    #[cfg(feature = "mcp-passthrough")]
    mcp_key: Option<u64>,
}

/// pi's own rule for a session id, which it turns into a session file name:
/// alphanumeric, `.`, `-`, `_`, starting and ending alphanumeric.
fn is_valid_session_id(id: &str) -> bool {
    let alphanumeric = |c: char| c.is_ascii_alphanumeric();
    id.starts_with(alphanumeric)
        && id.ends_with(alphanumeric)
        && id
            .chars()
            .all(|c| alphanumeric(c) || matches!(c, '.' | '-' | '_'))
}

/// Spawn `pi --mode rpc` bound to `session_id`, run the handshake, and build the
/// modes + config options. Shared by session/new and session/load.
async fn spawn_pi(
    config: &Config,
    cwd: &Path,
    session_id: &str,
    mcp_servers: &[McpServer],
) -> anyhow::Result<SpawnedPi> {
    if !is_valid_session_id(session_id) {
        anyhow::bail!("invalid session id: {session_id}");
    }
    #[cfg(feature = "mcp-passthrough")]
    let mcp_config = crate::acp::mcp::prepare(mcp_servers)?;
    #[cfg(not(feature = "mcp-passthrough"))]
    reject_mcp_servers(mcp_servers)?;

    let mut args = vec![
        "--mode".to_string(),
        "rpc".to_string(),
        "--session-id".to_string(),
        session_id.to_string(),
    ];
    #[cfg(feature = "mcp-passthrough")]
    if let Some(path) = mcp_config.path() {
        args.push("--mcp-config".to_string());
        args.push(path.to_string_lossy().into_owned());
    }
    let mut env = Vec::new();
    if let Some(gate_path) = &config.gate_path {
        args.push("--extension".to_string());
        args.push(gate_path.to_string());
        env.push((
            "PI_ACP_APPROVAL_MODE".to_string(),
            config.approval.as_str().to_string(),
        ));
    }

    let program = std::env::var("PI_ACPINATOR_PI_BIN").unwrap_or_else(|_| "pi".to_string());
    let (pi, incoming) = PiClient::spawn(&program, &args, cwd, &env).await?;

    if config.gate_path.is_some() {
        let id = pi.next_id();
        let loaded = pi
            .request(
                Command::GetCommands {
                    id: Some(id.clone()),
                },
                &id,
                PI_STATE_TIMEOUT,
            )
            .await?
            .data
            .map(|d| d.to_string().contains("acp-permission-gate"))
            .unwrap_or(false);
        if !loaded {
            anyhow::bail!("permission gate extension failed to load");
        }
    }

    let setup = session_setup(&pi).await?;
    #[cfg(feature = "mcp-passthrough")]
    let (mcp_config, mcp_key) = mcp_config.into_parts();
    Ok(SpawnedPi {
        pi,
        incoming,
        setup,
        #[cfg(feature = "mcp-passthrough")]
        mcp_config,
        #[cfg(feature = "mcp-passthrough")]
        mcp_key,
    })
}

#[cfg(not(feature = "mcp-passthrough"))]
fn reject_mcp_servers(mcp_servers: &[McpServer]) -> anyhow::Result<()> {
    if mcp_servers.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("this pi-acpinator binary was built without MCP passthrough")
    }
}

/// Read pi's current thinking level + models and build the advertised modes and
/// config options. Also serves as a liveness check.
async fn session_setup(pi: &PiClient) -> anyhow::Result<SessionSetup> {
    let id = pi.next_id();
    let state = pi
        .request(
            Command::GetState {
                id: Some(id.clone()),
            },
            &id,
            PI_STATE_TIMEOUT,
        )
        .await?
        .data
        .unwrap_or(serde_json::Value::Null);
    let current_level = state
        .get("thinkingLevel")
        .and_then(|v| v.as_str())
        .unwrap_or("medium")
        .to_string();

    let id = pi.next_id();
    let models = pi
        .request(
            Command::GetAvailableModels {
                id: Some(id.clone()),
            },
            &id,
            PI_STATE_TIMEOUT,
        )
        .await?
        .data
        .and_then(|d| d.get("models").and_then(|m| m.as_array().cloned()))
        .unwrap_or_default();

    // Advisory: a pi that can't answer just gets every level advertised, and a
    // failure here must not condemn an otherwise healthy session.
    let id = pi.next_id();
    let levels = pi
        .request(
            Command::GetAvailableThinkingLevels {
                id: Some(id.clone()),
            },
            &id,
            PI_STATE_TIMEOUT,
        )
        .await
        .ok()
        .and_then(|response| response.data)
        .and_then(|d| d.get("levels").and_then(|l| l.as_array().cloned()))
        .unwrap_or_default();

    let modes = thinking_modes(&current_level, &levels);
    // pi's level is outside what we advertise: move pi instead of lying to the client.
    let clamped = modes.current_mode_id.0.as_ref();
    if clamped != current_level {
        let id = pi.next_id();
        let _ = pi
            .request(
                Command::SetThinkingLevel {
                    id: Some(id.clone()),
                    level: clamped.to_string(),
                },
                &id,
                PI_STATE_TIMEOUT,
            )
            .await;
    }

    Ok(SessionSetup {
        modes,
        config_options: vec![model_config_option(
            &models,
            translate::current_model_value(&state),
        )],
    })
}

/// Spawn `pi --mode rpc` for a new ACP session and register it.
async fn start_session(
    state: &State,
    cwd: PathBuf,
    mcp_servers: Vec<McpServer>,
) -> anyhow::Result<(SessionId, SessionSetup)> {
    let session_id = uuid::Uuid::new_v4().to_string();
    let spawned = spawn_pi(&state.config, &cwd, &session_id, &mcp_servers).await?;
    let session_id = SessionId::new(session_id);
    state
        .insert_session(
            session_id.clone(),
            Arc::new(Session {
                pi: Arc::new(spawned.pi),
                incoming: Mutex::new(spawned.incoming),
                turn_lock: Mutex::new(()),
                cwd: cwd.clone(),
                aborted: AtomicBool::new(false),
                #[cfg(feature = "mcp-passthrough")]
                _mcp_config: spawned.mcp_config,
                #[cfg(feature = "mcp-passthrough")]
                mcp_key: spawned.mcp_key,
            }),
        )
        .await;
    Ok((session_id, spawned.setup))
}

async fn spawn_loaded_session(
    state: &State,
    req: &LoadSessionRequest,
) -> anyhow::Result<(Arc<Session>, SessionSetup)> {
    let spawned = spawn_pi(
        &state.config,
        &req.cwd,
        req.session_id.0.as_ref(),
        &req.mcp_servers,
    )
    .await?;
    let session = Arc::new(Session {
        pi: Arc::new(spawned.pi),
        incoming: Mutex::new(spawned.incoming),
        turn_lock: Mutex::new(()),
        cwd: req.cwd.clone(),
        aborted: AtomicBool::new(false),
        #[cfg(feature = "mcp-passthrough")]
        _mcp_config: spawned.mcp_config,
        #[cfg(feature = "mcp-passthrough")]
        mcp_key: spawned.mcp_key,
    });
    state
        .insert_session(req.session_id.clone(), session.clone())
        .await;
    Ok((session, spawned.setup))
}

/// Resume a persisted pi session, replay its history to the client, and register
/// it. Reuses an already-live session instead of spawning a second pi on the
/// same session file.
async fn load_session(
    state: &State,
    req: &LoadSessionRequest,
    conn: &ConnectionTo<Client>,
) -> anyhow::Result<SessionSetup> {
    #[cfg(feature = "mcp-passthrough")]
    let requested_mcp_key = crate::acp::mcp::config_key(&req.mcp_servers)?;
    #[cfg(not(feature = "mcp-passthrough"))]
    reject_mcp_servers(&req.mcp_servers)?;

    let existing = state.session(&req.session_id).await;
    #[cfg(feature = "mcp-passthrough")]
    let existing = match existing {
        Some(session) if session.mcp_key.as_ref() != requested_mcp_key.as_ref() => {
            state
                .remove_session_if_same(&req.session_id, &session)
                .await;
            None
        }
        other => other,
    };
    let (session, setup) = match existing {
        Some(session) => match session_setup(&session.pi).await {
            Ok(setup) => (session, setup),
            Err(_) => {
                state
                    .remove_session_if_same(&req.session_id, &session)
                    .await;
                spawn_loaded_session(state, req).await?
            }
        },
        None => spawn_loaded_session(state, req).await?,
    };

    let id = session.pi.next_id();
    let messages = match session
        .pi
        .request(
            Command::GetMessages {
                id: Some(id.clone()),
            },
            &id,
            PI_STATE_TIMEOUT,
        )
        .await
    {
        Ok(response) => response,
        Err(err) => {
            state
                .remove_session_if_same(&req.session_id, &session)
                .await;
            return Err(err);
        }
    }
    .data
    .and_then(|d| d.get("messages").and_then(|m| m.as_array().cloned()))
    .unwrap_or_default();
    for update in translate::history_updates(&messages, &req.cwd) {
        let _ = conn.send_notification(SessionNotification::new(req.session_id.clone(), update));
    }
    Ok(setup)
}

async fn set_session_mode(state: &State, req: &SetSessionModeRequest) -> anyhow::Result<()> {
    let level = req.mode_id.0.to_string();
    if !THINKING_LEVELS.contains(&level.as_str()) {
        anyhow::bail!("unknown thinking level: {level}");
    }
    let session = state
        .session(&req.session_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("unknown session: {}", req.session_id.0))?;

    let id = session.pi.next_id();
    let response = match session
        .pi
        .request(
            Command::SetThinkingLevel {
                id: Some(id.clone()),
                level: level.clone(),
            },
            &id,
            PI_STATE_TIMEOUT,
        )
        .await
    {
        Ok(response) => response,
        Err(err) => {
            state
                .remove_session_if_same(&req.session_id, &session)
                .await;
            return Err(err);
        }
    };
    if !response.success {
        anyhow::bail!(
            "pi rejected thinking level {level}: {}",
            response
                .error
                .unwrap_or_else(|| "unknown error".to_string())
        );
    }
    Ok(())
}

/// Apply a `session/set_config_option` (currently: the model selector). Awaits
/// pi's confirmation so an invalid model / missing key surfaces as an error,
/// then returns the refreshed config options.
async fn set_config_option(
    state: &State,
    req: &SetSessionConfigOptionRequest,
    conn: &ConnectionTo<Client>,
) -> anyhow::Result<Vec<SessionConfigOption>> {
    if req.config_id.0.as_ref() != MODEL_CONFIG_ID {
        anyhow::bail!("unknown config option: {}", req.config_id.0);
    }
    let value = req
        .value
        .as_value_id()
        .map(|v| v.0.to_string())
        .ok_or_else(|| anyhow::anyhow!("model config expects a value id"))?;
    let (provider, model_id) = translate::split_model_value(&value)
        .ok_or_else(|| anyhow::anyhow!("invalid model value: {value}"))?;
    let session = state
        .session(&req.session_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("unknown session: {}", req.session_id.0))?;

    let id = session.pi.next_id();
    let resp = match session
        .pi
        .request(
            Command::SetModel {
                id: Some(id.clone()),
                provider,
                model_id,
            },
            &id,
            PI_STATE_TIMEOUT,
        )
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            state
                .remove_session_if_same(&req.session_id, &session)
                .await;
            return Err(err);
        }
    };
    if !resp.success {
        anyhow::bail!(
            "pi rejected model {value}: {}",
            resp.error.unwrap_or_else(|| "no API key?".to_string())
        );
    }
    match session_setup(&session.pi).await {
        Ok(setup) => {
            // A new model clamps pi's thinking level, so re-sync the client's mode.
            let _ = conn.send_notification(SessionNotification::new(
                req.session_id.clone(),
                SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(
                    setup.modes.current_mode_id,
                )),
            ));
            Ok(setup.config_options)
        }
        Err(err) => {
            state
                .remove_session_if_same(&req.session_id, &session)
                .await;
            Err(err)
        }
    }
}

/// Build the model selector config option from pi's available models.
fn model_config_option(
    models: &[serde_json::Value],
    current: Option<String>,
) -> SessionConfigOption {
    let current = current.unwrap_or_default();
    SessionConfigOption::select(
        MODEL_CONFIG_ID,
        "Model",
        current,
        translate::model_options(models),
    )
    .description(Some("The model pi uses for this session".to_string()))
}

/// Advertise the thinking levels the session's model supports as ACP session
/// modes, falling back to every level pi knows if it reports none.
fn thinking_modes(current: &str, available: &[serde_json::Value]) -> SessionModeState {
    let levels: Vec<&str> = available
        .iter()
        .filter_map(|level| level.as_str())
        .filter(|level| THINKING_LEVELS.contains(level))
        .collect();
    let levels = if levels.is_empty() {
        THINKING_LEVELS.to_vec()
    } else {
        levels
    };
    let modes = levels
        .iter()
        .map(|level| {
            let name = format!("{}{}", level[..1].to_uppercase(), &level[1..]);
            SessionMode::new(SessionModeId::new(*level), name)
                .description(Some(format!("Thinking level: {level}")))
        })
        .collect();
    let current = if levels.contains(&current) {
        current
    } else {
        levels[0]
    };
    SessionModeState::new(SessionModeId::new(current), modes)
}

struct PromptRun {
    /// `Err` fails the ACP request; the session itself may still be usable.
    outcome: Result<StopReason, String>,
    session_alive: bool,
}

/// Forward a prompt to pi and stream its output back as ACP session updates,
/// bridging permission requests, until pi's turn ends.
async fn run_prompt(
    session: Arc<Session>,
    req: PromptRequest,
    conn: ConnectionTo<Client>,
) -> anyhow::Result<PromptRun> {
    let _turn = session.turn_lock.lock().await;
    let session_id = req.session_id.clone();
    session.aborted.store(false, Ordering::SeqCst);
    let id = session.pi.next_id();
    // Tracked, not fire-and-forget: pi answers a rejected prompt (bad model, no
    // API key, …) with a response and no events, which would hang the turn.
    let mut accepted = Some(
        session
            .pi
            .dispatch(
                Command::Prompt {
                    id: Some(id.clone()),
                    message: prompt_text(&req.prompt),
                    images: prompt_images(&req.prompt),
                    streaming_behavior: None,
                },
                &id,
            )
            .await?,
    );

    let mut incoming = session.incoming.lock().await;
    let mut coalescer = Coalescer::default();
    while let Some(first) = incoming.recv().await {

        // Drain the burst already queued, coalescing contiguous text/thought
        // deltas into one chunk without adding latency.
        let mut item = Some(first);
        while let Some(current) = item.take() {
            match current {
                Incoming::Event(event) => {
                    if let Some((stream, delta)) = stream_delta(&event) {
                        if let Some(update) = coalescer.push(stream, delta) {
                            let _ = conn.send_notification(SessionNotification::new(
                                session_id.clone(),
                                update,
                            ));
                        }
                    } else {
                        flush(&mut coalescer, &conn, &session_id);
                        for update in tool_updates(&event, &session.cwd) {
                            let _ = conn.send_notification(SessionNotification::new(
                                session_id.clone(),
                                update,
                            ));
                        }
                        // `agent_settled`, not `agent_end`: pi keeps going after a
                        // run for retries, compaction and queued messages.
                        if event.kind == "agent_settled" {
                            return Ok(PromptRun {
                                outcome: Ok(if session.aborted.load(Ordering::SeqCst) {
                                    StopReason::Cancelled
                                } else {
                                    StopReason::EndTurn
                                }),
                                session_alive: true,
                            });
                        }
                    }
                }
                Incoming::ExtensionUiRequest(ui) => {
                    flush(&mut coalescer, &conn, &session_id);
                    let response = handle_ui_request(&conn, &session_id, &ui).await;
                    let _ = session.pi.respond_ui(response).await;
                }
                _ => {}
            }
            item = incoming.try_recv().ok();
        }
        flush(&mut coalescer, &conn, &session_id);
    }
    // pi closed its stream before settling: surface a failure instead of a false
    // EndTurn (unless we asked it to abort).
    flush(&mut coalescer, &conn, &session_id);
    if session.aborted.load(Ordering::SeqCst) {
        return Ok(PromptRun {
            outcome: Ok(StopReason::Cancelled),
            session_alive: false,
        });
    }
    anyhow::bail!("pi ended the stream before completing the turn")
}

/// Coalesces contiguous assistant text / thought deltas into single chunks.
#[derive(Default)]
struct Coalescer {
    kind: Option<Stream>,
    buf: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stream {
    Message,
    Thought,
}

impl Coalescer {
    /// Buffer a delta; if it switches stream kind, return the flush of the
    /// previous kind so callers can emit it first.
    fn push(&mut self, kind: Stream, delta: &str) -> Option<SessionUpdate> {
        let flushed = if self.kind.is_some() && self.kind != Some(kind) {
            self.take()
        } else {
            None
        };
        self.kind = Some(kind);
        self.buf.push_str(delta);
        flushed
    }

    fn take(&mut self) -> Option<SessionUpdate> {
        let kind = self.kind.take()?;
        if self.buf.is_empty() {
            return None;
        }
        let text = std::mem::take(&mut self.buf);
        let chunk = ContentChunk::new(translate::text_block(&text));
        Some(match kind {
            Stream::Message => SessionUpdate::AgentMessageChunk(chunk),
            Stream::Thought => SessionUpdate::AgentThoughtChunk(chunk),
        })
    }
}

fn flush(coalescer: &mut Coalescer, conn: &ConnectionTo<Client>, session_id: &SessionId) {
    if let Some(update) = coalescer.take() {
        let _ = conn.send_notification(SessionNotification::new(session_id.clone(), update));
    }
}

fn stream_delta(event: &Event) -> Option<(Stream, &str)> {
    if let Some(delta) = event.text_delta() {
        Some((Stream::Message, delta))
    } else {
        event.thinking_delta().map(|delta| (Stream::Thought, delta))
    }
}

/// Translate a pi extension-UI request into an ACP permission decision (or
/// cancel unsupported dialogs so pi never hangs waiting on us).
async fn handle_ui_request(
    conn: &ConnectionTo<Client>,
    session_id: &SessionId,
    ui: &ExtensionUiRequest,
) -> ExtensionUiResponse {
    if ui.method != "confirm" {
        return ExtensionUiResponse {
            id: ui.id.clone(),
            confirmed: None,
            value: None,
            cancelled: Some(true),
        };
    }
    ExtensionUiResponse {
        id: ui.id.clone(),
        confirmed: Some(request_permission(conn, session_id, ui).await),
        value: None,
        cancelled: None,
    }
}

fn permission_timeout() -> Duration {
    std::env::var("PI_ACPINATOR_PERMISSION_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_PERMISSION_TIMEOUT)
}

/// Ask the ACP client to approve a tool via `session/request_permission`.
async fn request_permission(
    conn: &ConnectionTo<Client>,
    session_id: &SessionId,
    ui: &ExtensionUiRequest,
) -> bool {
    let title = ui
        .title
        .clone()
        .unwrap_or_else(|| "Allow tool?".to_string());
    // The gate puts the tool + its command/path in `message`; surface it so the
    // user approves what actually runs, not just a tool name. An empty content
    // list would *clear* the client's content, so stay unset without a message.
    let content = ui
        .message
        .clone()
        .map(|message| translate::tool_content(&serde_json::Value::String(message)))
        .filter(|content| !content.is_empty());
    let tool_call = ToolCallUpdate::new(
        ToolCallId::new(ui.id.as_str()),
        ToolCallUpdateFields::new().title(title).content(content),
    );
    let options = vec![
        PermissionOption::new(
            PermissionOptionId::new("allow"),
            "Allow",
            PermissionOptionKind::AllowOnce,
        ),
        PermissionOption::new(
            PermissionOptionId::new("reject"),
            "Reject",
            PermissionOptionKind::RejectOnce,
        ),
    ];
    let request = RequestPermissionRequest::new(session_id.clone(), tool_call, options);
    match tokio::time::timeout(
        permission_timeout(),
        conn.send_request(request).block_task(),
    )
    .await
    {
        Ok(Ok(response)) => matches!(
            response.outcome,
            RequestPermissionOutcome::Selected(sel) if sel.option_id.0.starts_with("allow")
        ),
        Ok(Err(err)) => {
            tracing::debug!(%err, "permission request failed");
            false
        }
        Err(_) => {
            tracing::debug!("permission request timed out");
            false
        }
    }
}

/// Translate a pi tool-execution event into ACP tool-call updates.
fn tool_updates(event: &Event, cwd: &Path) -> Vec<SessionUpdate> {
    let Some(id) = event.tool_call_id.as_deref() else {
        return Vec::new();
    };
    let call_id = ToolCallId::new(id);
    let name = event.tool_name.as_deref().unwrap_or("tool");
    match event.kind.as_str() {
        "tool_execution_start" => {
            let content: Vec<_> = translate::edit_diff(name, event.args.as_ref(), cwd)
                .into_iter()
                .collect();
            vec![SessionUpdate::ToolCall(
                ToolCall::new(
                    call_id,
                    translate::tool_call_title(name, event.args.as_ref()),
                )
                .kind(translate::tool_kind(name))
                .status(ToolCallStatus::InProgress)
                .raw_input(event.args.clone().unwrap_or(serde_json::Value::Null))
                .locations(translate::tool_locations(event.args.as_ref(), cwd))
                .content(content),
            )]
        }
        "tool_execution_update" => {
            let content = event
                .result
                .as_ref()
                .map(translate::tool_content)
                .unwrap_or_default();
            vec![SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                call_id,
                ToolCallUpdateFields::new()
                    .status(ToolCallStatus::InProgress)
                    .content(content),
            ))]
        }
        "tool_execution_end" => {
            let is_error = event.is_error.unwrap_or(false);
            let status = if is_error {
                ToolCallStatus::Failed
            } else {
                ToolCallStatus::Completed
            };
            let mut fields = ToolCallUpdateFields::new().status(status);
            // For a successful edit, keep the diff emitted at start; otherwise
            // attach the tool's text result (or error).
            if is_error || !matches!(translate::tool_kind(name), ToolKind::Edit) {
                let content = event
                    .result
                    .as_ref()
                    .map(translate::tool_content)
                    .unwrap_or_default();
                fields = fields.content(content);
            }
            vec![SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                call_id, fields,
            ))]
        }
        _ => Vec::new(),
    }
}

/// Concatenate the text content blocks of an ACP prompt into a plain message.
fn prompt_text(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        // Resource links are part of the ACP baseline (`@file` mentions in Zed):
        // hand pi the path so it can read the file instead of dropping the mention.
        let text = match block {
            ContentBlock::Text(text) => text.text.clone(),
            ContentBlock::ResourceLink(link) => {
                link.uri.strip_prefix("file://").unwrap_or(&link.uri).into()
            }
            _ => continue,
        };
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&text);
    }
    out
}

/// Forward image content blocks of an ACP prompt to pi.
fn prompt_images(blocks: &[ContentBlock]) -> Vec<Image> {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image(image) => Some(Image {
                kind: ImageKind::Image,
                data: image.data.clone(),
                mime_type: image.mime_type.clone(),
            }),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(update: &SessionUpdate) -> (&'static str, String) {
        match update {
            SessionUpdate::AgentMessageChunk(c) => ("msg", chunk_text(c)),
            SessionUpdate::AgentThoughtChunk(c) => ("thought", chunk_text(c)),
            _ => ("other", String::new()),
        }
    }

    fn chunk_text(chunk: &ContentChunk) -> String {
        match &chunk.content {
            ContentBlock::Text(t) => t.text.clone(),
            _ => String::new(),
        }
    }

    fn fake_session() -> Arc<Session> {
        let (client_w, _pi_r) = tokio::io::duplex(64);
        let (_pi_w, client_r) = tokio::io::duplex(64);
        let (pi, incoming) = PiClient::from_io(client_w, client_r);
        Arc::new(Session {
            pi: Arc::new(pi),
            incoming: Mutex::new(incoming),
            turn_lock: Mutex::new(()),
            cwd: PathBuf::from("/tmp"),
            aborted: AtomicBool::new(false),
            #[cfg(feature = "mcp-passthrough")]
            _mcp_config: None,
            #[cfg(feature = "mcp-passthrough")]
            mcp_key: None,
        })
    }

    #[tokio::test]
    async fn removes_only_the_session_that_failed() {
        let state = State {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            config: Config {
                approval: ApprovalMode::Off,
                gate_path: None,
            },
        };
        let id = SessionId::new("same-id");
        let stale = fake_session();
        let replacement = fake_session();
        state.insert_session(id.clone(), stale.clone()).await;
        state.insert_session(id.clone(), replacement.clone()).await;

        state.remove_session_if_same(&id, &stale).await;
        let current = state.session(&id).await.expect("replacement remains");
        assert!(Arc::ptr_eq(&current, &replacement));

        state.remove_session_if_same(&id, &replacement).await;
        assert!(state.session(&id).await.is_none());
    }

    #[test]
    fn coalesces_same_kind_and_flushes_on_switch() {
        let mut c = Coalescer::default();
        assert!(c.push(Stream::Message, "he").is_none());
        assert!(c.push(Stream::Message, "llo").is_none());
        // switching to thought flushes the buffered message
        let flushed = c.push(Stream::Thought, "hmm").expect("flush on switch");
        assert_eq!(text_of(&flushed), ("msg", "hello".to_string()));
        // remaining thought comes out on take
        let rest = c.take().expect("thought");
        assert_eq!(text_of(&rest), ("thought", "hmm".to_string()));
        assert!(c.take().is_none());
    }

    #[test]
    fn coalesces_a_pure_burst_into_one_chunk() {
        let mut c = Coalescer::default();
        for part in ["a", "b", "c", "d"] {
            assert!(c.push(Stream::Message, part).is_none());
        }
        let joined = c.take().expect("one chunk");
        assert_eq!(text_of(&joined), ("msg", "abcd".to_string()));
        assert!(c.take().is_none());
    }

    #[test]
    fn rejects_session_ids_pi_would_refuse() {
        assert!(is_valid_session_id(&uuid::Uuid::new_v4().to_string()));
        assert!(is_valid_session_id("a"));
        assert!(is_valid_session_id("my.session_1-x"));
        for bad in [
            "",
            "../escape",
            "a/b",
            ".hidden",
            "trailing-",
            "_leading",
            "sp ace",
        ] {
            assert!(!is_valid_session_id(bad), "{bad} must be rejected");
        }
    }

    #[test]
    fn advertises_only_supported_thinking_levels() {
        let modes = thinking_modes(
            "xhigh",
            &[
                serde_json::json!("off"),
                serde_json::json!("medium"),
                serde_json::json!("nonsense"),
            ],
        );
        let ids: Vec<&str> = modes
            .available_modes
            .iter()
            .map(|mode| mode.id.0.as_ref())
            .collect();
        assert_eq!(ids, ["off", "medium"]);
        // pi's current level is unsupported by this model: fall back to the first
        assert_eq!(modes.current_mode_id.0.as_ref(), "off");

        // a pi that reports nothing gets every level pi knows
        let all = thinking_modes("high", &[]);
        assert_eq!(all.available_modes.len(), THINKING_LEVELS.len());
        assert_eq!(all.current_mode_id.0.as_ref(), "high");
    }

    #[test]
    fn extracts_prompt_images_text_and_resource_links() {
        use agent_client_protocol::schema::v1::{ImageContent, ResourceLink, TextContent};
        let blocks = vec![
            ContentBlock::Text(TextContent::new("hi")),
            ContentBlock::Image(ImageContent::new("BASE64DATA", "image/png")),
            ContentBlock::ResourceLink(ResourceLink::new("main.rs", "file:///w/src/main.rs")),
        ];
        let images = prompt_images(&blocks);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].data, "BASE64DATA");
        assert_eq!(images[0].mime_type, "image/png");
        assert_eq!(prompt_text(&blocks), "hi\n/w/src/main.rs");
    }
}
