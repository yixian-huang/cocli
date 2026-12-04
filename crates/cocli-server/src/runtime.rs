use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant as StdInstant};

use async_trait::async_trait;
use cocli_agent::context::{classify_context_pressure, default_backstop_pct, ContextPressureTier};
use cocli_agent::fork_reason::{classify_fork_reason, ForkKind};
use cocli_agent::prompt::{
    build_local_system_prompt, compose_session_bootstrap_prompt, LocalPromptConfig,
    LOCAL_INITIALIZATION_PROMPT,
};
use cocli_agent::recovery::{ProbeResult, RecoveryStore};
use cocli_agent::state::Idle;
use cocli_agent::watchdog::{WatchdogStore, AUTO_RETRY_MAX};
use cocli_agent::{AgentActor, AgentMetrics, StartCfg};
use cocli_api::{
    LiveEvent, LiveEventSink, McpApplyJournalSink, ReplyOptions, RuntimeBridgeTokenProvider,
    RuntimeError, RuntimeForkResult, RuntimeHistoryEvent, RuntimeHistorySink, RuntimeInfo,
    RuntimeKnowledgeProvider, RuntimeKnowledgeSnapshot, RuntimeMetricsSnapshot,
    RuntimeRecoveryProbeResult, RuntimeRecoveryStatus, RuntimeService, RuntimeSessionStatus,
    RuntimeSkill, RuntimeSkillCompatibility, RuntimeSkillFileContent, RuntimeSkillFileEntry,
};
use cocli_driver_chatrs::ChatrsDriver;
use cocli_driver_claude::ClaudeDriver;
use cocli_driver_codex::CodexDriver;
use cocli_driver_core::session::{
    evaluate_session_lifecycle, render_handoff_prompt, HandoffMode, HandoffTurn, RotationReason,
    RuntimeConfigDigest, RuntimeConfigFingerprintInput, SessionErrorClass, SessionHandoff,
    SessionHealthSnapshot, SessionLifecycleDecision, SessionLifecycleEvent, SessionPolicy,
};
use cocli_driver_core::types::{PlatformActionTransport, TurnStatus};
use cocli_driver_core::{Driver, DriverEvent};
use cocli_driver_cursor::CursorDriver;
use cocli_driver_gemini::GeminiDriver;
use cocli_driver_grok::GrokDriver;
use cocli_driver_kimi::KimiDriver;
use cocli_driver_opencode::OpenCodeDriver;
use cocli_protocol::types::DeliveryMessage;
use cocli_protocol::AgentDeliverMsg;
use cocli_runtime_pool::{
    initial_oss_runtime_specs, RuntimeCapabilities, RuntimeCatalog, RuntimeCatalogEntry,
    RuntimeProbe, RuntimeRegistry, SystemRuntimeProbe,
};
use cocli_store::{
    Agent, AgentSessionBinding, Message, MessageRole, SessionBindingStatus, SkillLibraryFile,
    Store, UpsertSessionBinding, WorkDispatchFilter,
};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex, RwLock};
use tokio::time::Instant;
use uuid::Uuid;

/// Default idle limit for one task turn: long builds and test runs can stay
/// silent for minutes between tool events.
pub const DEFAULT_TURN_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Default hard ceiling for one task turn.
pub const DEFAULT_TURN_MAX_DURATION: Duration = Duration::from_secs(2 * 60 * 60);

/// Default interval between background idle-session reaper scans.
pub const DEFAULT_IDLE_REAPER_INTERVAL: Duration = Duration::from_secs(30);

/// Inputs used to discover and run local CLI runtimes.
#[derive(Clone, Debug)]
pub struct LocalRuntimeConfig {
    /// Parent directory for per-agent runtime workspaces.
    pub workspace_root: PathBuf,
    /// Loopback URL passed to the optional MCP bridge.
    pub server_url: String,
    /// Local bridge capability token.
    pub auth_token: String,
    /// Maximum time allowed for runtime startup and its initialization turn.
    pub turn_timeout: Duration,
    /// A task turn is aborted after this long without any runtime event.
    pub turn_idle_timeout: Duration,
    /// Hard ceiling for one task turn, however active it stays.
    pub turn_max_duration: Duration,
    /// Interval between background idle-session hibernation/rotation scans.
    pub idle_reaper_interval: Duration,
    /// Retry delays for the five watchdog restart attempts.
    pub watchdog_backoff: [Duration; 5],
    /// Retry delays for quota/rate-limit recovery probes.
    pub recovery_backoff: [Duration; 5],
}

impl LocalRuntimeConfig {
    /// Creates a local runtime configuration with default startup and turn limits.
    pub fn new(workspace_root: PathBuf, server_url: String) -> Self {
        Self {
            workspace_root,
            server_url,
            auth_token: String::new(),
            turn_timeout: Duration::from_secs(120),
            turn_idle_timeout: DEFAULT_TURN_IDLE_TIMEOUT,
            turn_max_duration: DEFAULT_TURN_MAX_DURATION,
            idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
            watchdog_backoff: [
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(5),
                Duration::from_secs(10),
                Duration::from_secs(30),
            ],
            recovery_backoff: [
                Duration::from_secs(5 * 60),
                Duration::from_secs(10 * 60),
                Duration::from_secs(30 * 60),
                Duration::from_secs(60 * 60),
                Duration::from_secs(120 * 60),
            ],
        }
    }
}

/// Runtime service backed by the shared registry and `AgentActor` lifecycle.
pub struct LocalRuntimeService {
    registry: Arc<RuntimeRegistry>,
    catalog: Vec<RuntimeInfo>,
    config: LocalRuntimeConfig,
    sessions: Mutex<HashMap<Uuid, LocalSessionHandle>>,
    session_locks: Mutex<HashMap<Uuid, Arc<Mutex<()>>>>,
    pending_handoffs: Mutex<HashMap<(Uuid, String), RotationReason>>,
    metrics: Arc<AgentMetrics>,
    recovery: Arc<Mutex<RecoveryStore>>,
    session_store: OnceLock<Store>,
    history_sink: OnceLock<Arc<dyn RuntimeHistorySink>>,
    knowledge_provider: OnceLock<Arc<dyn RuntimeKnowledgeProvider>>,
    bridge_token_provider: OnceLock<Arc<dyn RuntimeBridgeTokenProvider>>,
    live_event_sink: OnceLock<Arc<dyn LiveEventSink>>,
    idle_reaper_started: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    idle_policy_override: std::sync::Mutex<Option<(Option<u64>, Option<u64>)>>,
}

#[derive(Clone)]
struct LocalSessionHandle {
    command_tx: mpsc::Sender<LocalSessionCommand>,
    status: Arc<RwLock<RuntimeSessionStatus>>,
    started_at: Arc<RwLock<Instant>>,
    scope_key: String,
}

enum LocalSessionCommand {
    Reply {
        delivery: AgentDeliverMsg,
        /// Signalled once the runtime has taken the message into a turn.
        accepted: Option<oneshot::Sender<()>>,
        reply: oneshot::Sender<Result<String, RuntimeError>>,
    },
    Cancel {
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Steer {
        input: String,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Fork {
        reply: oneshot::Sender<Result<String, RuntimeError>>,
    },
    Stop {
        end_reason: String,
        park_on_stop: bool,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    HibernateIfIdle {
        idle_for: Duration,
        retire_reason: Option<RotationReason>,
        reply: oneshot::Sender<bool>,
    },
}

struct ActiveReply {
    reply: Option<oneshot::Sender<Result<String, RuntimeError>>>,
    text: String,
    last_error: Option<String>,
    /// Hard ceiling for the turn; `None` once the timeout has fired.
    deadline: Option<Instant>,
    last_activity: Instant,
    started_at: chrono::DateTime<chrono::Utc>,
    channel_id: Uuid,
    source_message_id: Option<Uuid>,
    entries: Vec<serde_json::Value>,
}

impl ActiveReply {
    /// When the turn times out: the earlier of its hard ceiling and the idle
    /// limit counted from the last runtime event.
    fn timeout_at(&self, idle: Duration) -> Option<Instant> {
        self.deadline.map(|max| max.min(self.last_activity + idle))
    }
}

/// Records runtime activity for the active turn and passes the event through.
fn note_turn_activity(
    active: &mut Option<ActiveReply>,
    event: Option<DriverEvent>,
) -> Option<DriverEvent> {
    if event.is_some() {
        if let Some(turn) = active.as_mut() {
            turn.last_activity = Instant::now();
        }
    }
    event
}

struct LocalSessionContext {
    status: Arc<RwLock<RuntimeSessionStatus>>,
    started_at: Arc<RwLock<Instant>>,
    registry: Arc<RuntimeRegistry>,
    config: LocalRuntimeConfig,
    agent: Agent,
    metrics: Arc<AgentMetrics>,
    recovery: Arc<Mutex<RecoveryStore>>,
    history_sink: Option<Arc<dyn RuntimeHistorySink>>,
    knowledge_provider: Option<Arc<dyn RuntimeKnowledgeProvider>>,
    bridge_token_provider: Option<Arc<dyn RuntimeBridgeTokenProvider>>,
    live_event_sink: Option<Arc<dyn LiveEventSink>>,
    session_store: Option<Store>,
    scope_key: String,
    scope_tag: Option<String>,
    config_digest: String,
}

#[derive(Default)]
struct SessionTotals {
    turn_count: i64,
    input_tokens: i64,
    output_tokens: i64,
    cost_usd: f64,
    context_window: i64,
}

struct QuotaRecovery {
    expected_at: Option<StdInstant>,
}

struct RuntimeRestartContext<'a> {
    registry: &'a Arc<RuntimeRegistry>,
    config: &'a LocalRuntimeConfig,
    agent: &'a Agent,
    metrics: &'a AgentMetrics,
    knowledge_provider: Option<&'a Arc<dyn RuntimeKnowledgeProvider>>,
    bridge_token_provider: Option<&'a Arc<dyn RuntimeBridgeTokenProvider>>,
}

impl LocalRuntimeService {
    /// Discovers the OSS runtime matrix from `PATH`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeSetupError`] when the current executable path cannot
    /// be inspected while resolving the optional bridge binary.
    pub fn discover(config: LocalRuntimeConfig) -> Result<Self, RuntimeSetupError> {
        let probe = SystemRuntimeProbe::from_environment();
        let bridge = resolve_bridge(&probe)?;
        let specs = initial_oss_runtime_specs();
        let mut registry = RuntimeRegistry::new();

        for spec in &specs {
            let Some(binary) = probe.resolve_binary(&spec.command) else {
                continue;
            };
            if let Some(driver) = create_driver(&spec.name, binary, bridge.clone()) {
                registry.register(driver);
            }
        }

        let catalog = registry.discover(&specs, &probe);
        Ok(Self::from_catalog(registry, catalog, config))
    }

    fn from_catalog(
        registry: RuntimeRegistry,
        catalog: RuntimeCatalog,
        config: LocalRuntimeConfig,
    ) -> Self {
        Self {
            registry: Arc::new(registry),
            catalog: catalog.runtimes.iter().map(runtime_info).collect(),
            config,
            sessions: Mutex::new(HashMap::new()),
            session_locks: Mutex::new(HashMap::new()),
            pending_handoffs: Mutex::new(HashMap::new()),
            metrics: Arc::new(AgentMetrics::default()),
            recovery: Arc::new(Mutex::new(RecoveryStore::new())),
            session_store: OnceLock::new(),
            history_sink: OnceLock::new(),
            knowledge_provider: OnceLock::new(),
            bridge_token_provider: OnceLock::new(),
            live_event_sink: OnceLock::new(),
            idle_reaper_started: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            idle_policy_override: std::sync::Mutex::new(None),
        }
    }

    fn effective_policy_for_agent(
        &self,
        agent: &Agent,
        scope_tag: Option<&str>,
    ) -> SessionPolicy {
        #[cfg(test)]
        {
            let mut policy = policy_for_agent(agent, scope_tag);
            if let Some((hibernate_ms, rotate_ms)) = *self
                .idle_policy_override
                .lock()
                .expect("idle_policy_override")
            {
                policy.idle_hibernate_after_ms = hibernate_ms;
                policy.max_idle_before_rotate_ms = rotate_ms;
            }
            policy
        }
        #[cfg(not(test))]
        {
            policy_for_agent(agent, scope_tag)
        }
    }

    #[cfg(test)]
    fn set_idle_policy_override(
        &self,
        idle_hibernate_after_ms: Option<u64>,
        max_idle_before_rotate_ms: Option<u64>,
    ) {
        *self
            .idle_policy_override
            .lock()
            .expect("idle_policy_override") =
            Some((idle_hibernate_after_ms, max_idle_before_rotate_ms));
    }

    /// Scans live in-memory sessions and hibernates or retires idle sessions
    /// according to their `SessionPolicy` without interrupting active turns.
    pub async fn reap_idle_sessions_once(&self) {
        let Some(store) = self.session_store.get().cloned() else {
            return;
        };
        let entries: Vec<(Uuid, LocalSessionHandle)> = {
            let sessions = self.sessions.lock().await;
            sessions
                .iter()
                .map(|(agent_id, handle)| (*agent_id, handle.clone()))
                .collect()
        };
        for (agent_id, handle) in entries {
            let start_lock = self.session_lock(agent_id).await;
            let Ok(_guard) = start_lock.try_lock() else {
                continue;
            };
            let still_registered = {
                let sessions = self.sessions.lock().await;
                sessions
                    .get(&agent_id)
                    .is_some_and(|current| current.command_tx.same_channel(&handle.command_tx))
            };
            if !still_registered {
                continue;
            }
            if handle.command_tx.is_closed() {
                let mut sessions = self.sessions.lock().await;
                if sessions
                    .get(&agent_id)
                    .is_some_and(|current| current.command_tx.same_channel(&handle.command_tx))
                {
                    sessions.remove(&agent_id);
                }
                continue;
            }
            {
                let status = handle.status.read().await;
                if !status.running || status.active_turn || status.recovering {
                    continue;
                }
            }
            let Ok(Some(agent)) = store.get_agent(agent_id).await else {
                continue;
            };
            let binding = match store.get_session_binding(agent_id, &handle.scope_key).await {
                Ok(binding) => binding,
                Err(error) => {
                    tracing::warn!(
                        %agent_id,
                        scope_key = %handle.scope_key,
                        %error,
                        "idle reaper failed to load session binding"
                    );
                    continue;
                }
            };
            let scope_tag = binding
                .as_ref()
                .and_then(|b| b.last_scope_tag.clone())
                .or_else(|| {
                    handle
                        .scope_key
                        .strip_prefix("work:")
                        .filter(|tag| *tag != "default")
                        .map(str::to_owned)
                });
            let policy = self.effective_policy_for_agent(&agent, scope_tag.as_deref());
            let config_digest = agent_config_digest(&self.config, &agent);
            let snapshot = build_health_snapshot(
                binding.as_ref(),
                &config_digest,
                scope_tag.as_deref(),
                chrono::Utc::now(),
            );
            let decision = evaluate_session_lifecycle(
                &snapshot,
                &policy,
                SessionLifecycleEvent::IdleTick,
            );
            let (idle_for, retire_reason) = match decision {
                SessionLifecycleDecision::KeepLive => continue,
                SessionLifecycleDecision::HibernateProcess => (
                    Duration::from_millis(policy.idle_hibernate_after_ms.unwrap_or(0)),
                    None,
                ),
                SessionLifecycleDecision::RotateFresh { reason } => (Duration::ZERO, Some(reason)),
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            if handle
                .command_tx
                .send(LocalSessionCommand::HibernateIfIdle {
                    idle_for,
                    retire_reason,
                    reply: reply_tx,
                })
                .await
                .is_err()
            {
                let mut sessions = self.sessions.lock().await;
                if sessions
                    .get(&agent_id)
                    .is_some_and(|current| current.command_tx.same_channel(&handle.command_tx))
                {
                    sessions.remove(&agent_id);
                }
                continue;
            }
            let reaped = matches!(
                tokio::time::timeout(Duration::from_secs(10), reply_rx).await,
                Ok(Ok(true))
            );
            if reaped {
                let mut sessions = self.sessions.lock().await;
                if sessions
                    .get(&agent_id)
                    .is_some_and(|current| current.command_tx.same_channel(&handle.command_tx))
                {
                    sessions.remove(&agent_id);
                }
            }
        }
    }

    /// Spawns a background task that calls [`Self::reap_idle_sessions_once`]
    /// on `interval`, stopping automatically once the service is dropped.
    pub fn spawn_idle_reaper(self: &Arc<Self>, interval: Duration) -> tokio::task::JoinHandle<()> {
        let interval = interval.max(Duration::from_millis(10));
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let Some(service) = weak.upgrade() else {
                    break;
                };
                service.reap_idle_sessions_once().await;
            }
        })
    }

    async fn spawn_session(
        &self,
        agent: &Agent,
        scope_key: &str,
        scope_tag: Option<&str>,
        config_digest: &str,
        resume_session: Option<&str>,
        preserve_binding: Option<&AgentSessionBinding>,
    ) -> Result<LocalSessionHandle, RuntimeError> {
        let knowledge_provider = self.knowledge_provider.get().cloned();
        let bridge_token_provider = self.bridge_token_provider.get().cloned();
        let live_event_sink = self.live_event_sink.get().cloned();
        let session_store = self.session_store.get().cloned();
        let running = start_running_actor(
            &self.registry,
            &self.config,
            agent,
            resume_session,
            knowledge_provider.as_ref(),
            bridge_token_provider.as_ref(),
        )
        .await?;
        let status = Arc::new(RwLock::new(runtime_status_for_running(agent, &running)));
        let started_at = Arc::new(RwLock::new(Instant::now()));
        let (command_tx, command_rx) = mpsc::channel(16);
        let status_for_task = Arc::clone(&status);
        let started_at_for_task = Arc::clone(&started_at);
        let config = self.config.clone();
        let registry = Arc::clone(&self.registry);
        let agent = agent.clone();
        let metrics = Arc::clone(&self.metrics);
        let recovery = Arc::clone(&self.recovery);
        let history_sink = self.history_sink.get().cloned();
        if let Err(error) = record_session_start(&history_sink, &agent, &running).await {
            if let Err(stop_error) = running.stop(true).await {
                tracing::error!(
                    agent_id = %agent.id,
                    %stop_error,
                    "failed to reap runtime after durable session-start failure"
                );
            }
            return Err(error);
        }
        if let Some(store) = session_store.as_ref() {
            let active_session_row_id = store
                .current_agent_session(agent.id)
                .await
                .ok()
                .flatten()
                .filter(|row| row.launch_id.as_deref() == Some(running.state.launch_id.as_str()))
                .map(|row| row.id);
            let cli_session_id = if !running.state.session_id.is_empty() {
                Some(running.state.session_id.clone())
            } else {
                resume_session.map(str::to_owned)
            };
            let (turn_count, last_context_pct, consecutive_failures) = match preserve_binding {
                Some(existing) if resume_session.is_some() => (
                    existing.turn_count,
                    existing.last_context_pct,
                    existing.consecutive_failures,
                ),
                _ => (0, None, 0),
            };
            if let Err(error) = store
                .upsert_session_binding(UpsertSessionBinding {
                    agent_id: agent.id,
                    scope_key: scope_key.to_owned(),
                    active_session_row_id,
                    cli_session_id,
                    config_digest: Some(config_digest.to_owned()),
                    last_scope_tag: scope_tag.map(str::to_owned),
                    status: SessionBindingStatus::Active,
                    turn_count,
                    last_context_pct,
                    consecutive_failures,
                    tainted: false,
                    pending_rotate_reason: None,
                })
                .await
            {
                tracing::warn!(agent_id = %agent.id, %error, "failed to persist active session binding");
            }
        }
        let agent_id = agent.id;
        metrics.inc_local_session_started();
        metrics.inc_local_active_sessions();
        let cleanup_status = Arc::clone(&status_for_task);
        let cleanup_metrics = Arc::clone(&metrics);
        let scope_key_owned = scope_key.to_owned();
        let scope_tag_owned = scope_tag.map(str::to_owned);
        let config_digest_owned = config_digest.to_owned();
        tokio::spawn(async move {
            let result = run_local_session(
                running,
                command_rx,
                LocalSessionContext {
                    status: status_for_task,
                    started_at: started_at_for_task,
                    registry,
                    config,
                    agent,
                    metrics,
                    recovery,
                    history_sink,
                    knowledge_provider,
                    bridge_token_provider,
                    live_event_sink,
                    session_store,
                    scope_key: scope_key_owned,
                    scope_tag: scope_tag_owned,
                    config_digest: config_digest_owned,
                },
            )
            .await;
            if let Err(error) = result {
                tracing::error!(%agent_id, %error, "local runtime session stopped after durable history failure");
            }
            let mut state = cleanup_status.write().await;
            if state.active_turn {
                cleanup_metrics.dec_local_active_turns();
            }
            cleanup_metrics.inc_local_session_stopped();
            cleanup_metrics.dec_local_active_sessions();
            state.running = false;
            state.recovering = false;
            state.active_turn = false;
        });
        Ok(LocalSessionHandle {
            command_tx,
            status,
            started_at,
            scope_key: scope_key.to_owned(),
        })
    }

    async fn session_lock(&self, agent_id: Uuid) -> Arc<Mutex<()>> {
        let mut locks = self.session_locks.lock().await;
        Arc::clone(
            locks
                .entry(agent_id)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    async fn stop_locked_with_reason(
        &self,
        agent_id: Uuid,
        end_reason: &str,
        park_on_stop: bool,
    ) -> Result<(), RuntimeError> {
        let Some(handle) = self.sessions.lock().await.get(&agent_id).cloned() else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        if handle
            .command_tx
            .send(LocalSessionCommand::Stop {
                end_reason: end_reason.to_owned(),
                park_on_stop,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            self.live_session(agent_id).await;
            return Err(RuntimeError::NotFound(
                "agent runtime session exited".to_owned(),
            ));
        }
        let result = match tokio::time::timeout(stop_reply_timeout(), reply_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(RuntimeError::NotFound(
                "agent runtime stop reply channel closed".to_owned(),
            )),
            Err(_) => Err(RuntimeError::Delivery(
                "agent runtime stop timed out".to_owned(),
            )),
        };
        if result.is_ok() {
            let mut sessions = self.sessions.lock().await;
            if sessions
                .get(&agent_id)
                .is_some_and(|registered| registered.command_tx.same_channel(&handle.command_tx))
            {
                sessions.remove(&agent_id);
            }
        }
        result
    }

    async fn session_handle_for_delivery(
        &self,
        agent: &Agent,
        options: &ReplyOptions,
    ) -> Result<(LocalSessionHandle, Option<RotationReason>), RuntimeError> {
        let start_lock = self.session_lock(agent.id).await;
        let _guard = start_lock.lock().await;

        let (scope_key, scope_tag) = scope_key_and_tag(agent, options);
        let policy = self.effective_policy_for_agent(agent, scope_tag.as_deref());
        let config_digest = agent_config_digest(&self.config, agent);

        let mut live_handle = self.live_session(agent.id).await;
        if let Some(handle) = live_handle.as_ref() {
            if handle.scope_key != scope_key {
                let old_scope = handle.scope_key.clone();
                self.stop_locked_with_reason(agent.id, "idle_hibernate", true)
                    .await?;
                if let Some(store) = self.session_store.get() {
                    let _ = store.park_session_binding(agent.id, &old_scope).await;
                }
                live_handle = None;
            }
        }

        let Some(store) = self.session_store.get().cloned() else {
            let pending_reason = self
                .pending_handoffs
                .lock()
                .await
                .remove(&(agent.id, scope_key.clone()));
            if options.force_fresh {
                if live_handle.is_some() {
                    self.stop_locked_with_reason(
                        agent.id,
                        RotationReason::ExplicitFresh.as_str(),
                        false,
                    )
                    .await?;
                }
                let handle = self
                    .spawn_session(
                        agent,
                        &scope_key,
                        scope_tag.as_deref(),
                        &config_digest,
                        None,
                        None,
                    )
                    .await?;
                self.sessions.lock().await.insert(agent.id, handle.clone());
                let handoff_reason = if !agent.is_worker {
                    Some(RotationReason::ExplicitFresh)
                } else {
                    None
                };
                return Ok((handle, handoff_reason));
            }
            if let Some(handle) = live_handle {
                self.refresh_runtime_knowledge(agent).await?;
                self.metrics.inc_local_session_reused();
                return Ok((handle, pending_reason));
            }
            let handle = self
                .spawn_session(
                    agent,
                    &scope_key,
                    scope_tag.as_deref(),
                    &config_digest,
                    None,
                    None,
                )
                .await?;
            self.sessions.lock().await.insert(agent.id, handle.clone());
            return Ok((handle, pending_reason));
        };

        let binding = store
            .get_session_binding(agent.id, &scope_key)
            .await
            .map_err(|error| RuntimeError::Delivery(format!("load session binding: {error}")))?;

        let snapshot = build_health_snapshot(
            binding.as_ref(),
            &config_digest,
            scope_tag.as_deref(),
            chrono::Utc::now(),
        );
        let mut decision = evaluate_session_lifecycle(
            &snapshot,
            &policy,
            SessionLifecycleEvent::BeforeDeliver {
                force_fresh: options.force_fresh,
            },
        );
        if matches!(decision, SessionLifecycleDecision::KeepLive) && !options.force_fresh {
            if let Some(pending) = binding
                .as_ref()
                .filter(|b| b.status != SessionBindingStatus::Retired)
                .and_then(|b| b.pending_rotate_reason.as_deref())
                .and_then(parse_rotation_reason)
            {
                decision = SessionLifecycleDecision::RotateFresh { reason: pending };
            }
        }

        if let SessionLifecycleDecision::RotateFresh { reason } = decision {
            if live_handle.is_some() {
                self.stop_locked_with_reason(agent.id, reason.as_str(), false)
                    .await?;
            }
            let _ = store
                .retire_session_binding(agent.id, &scope_key, reason.as_str())
                .await
                .map_err(|error| {
                    RuntimeError::Delivery(format!("retire session binding: {error}"))
                })?;
            let _ = self
                .pending_handoffs
                .lock()
                .await
                .remove(&(agent.id, scope_key.clone()));
            let handle = self
                .spawn_session(
                    agent,
                    &scope_key,
                    scope_tag.as_deref(),
                    &config_digest,
                    None,
                    None,
                )
                .await?;
            self.sessions.lock().await.insert(agent.id, handle.clone());
            let handoff_reason = if eligible_for_handoff(agent, scope_tag.as_deref(), reason) {
                Some(reason)
            } else {
                None
            };
            return Ok((handle, handoff_reason));
        }

        let pending_reason = self
            .pending_handoffs
            .lock()
            .await
            .remove(&(agent.id, scope_key.clone()));

        if let Some(handle) = live_handle {
            self.refresh_runtime_knowledge(agent).await?;
            self.metrics.inc_local_session_reused();
            return Ok((handle, pending_reason));
        }

        let driver_supports_resume = self
            .registry
            .get(&agent.runtime)
            .map(|driver| driver.supports_cross_turn_resume())
            .unwrap_or(true);

        let resume_candidate = binding
            .as_ref()
            .filter(|b| b.status == SessionBindingStatus::Parked)
            .and_then(|b| b.cli_session_id.as_deref())
            .map(str::trim)
            .filter(|sid| !sid.is_empty() && driver_supports_resume)
            .map(str::to_owned);

        if let Some(resume_id) = resume_candidate {
            match self
                .spawn_session(
                    agent,
                    &scope_key,
                    scope_tag.as_deref(),
                    &config_digest,
                    Some(&resume_id),
                    binding.as_ref(),
                )
                .await
            {
                Ok(handle) => {
                    self.sessions.lock().await.insert(agent.id, handle.clone());
                    return Ok((handle, pending_reason));
                }
                Err(error)
                    if is_resume_fallback_error(
                        self.registry.get(&agent.runtime).as_deref(),
                        &error.to_string(),
                    ) =>
                {
                    tracing::warn!(
                        agent_id = %agent.id,
                        scope_key = %scope_key,
                        resume_session = %resume_id,
                        %error,
                        "resume rejected; falling back once to fresh session with handoff"
                    );
                    let _ = store
                        .retire_session_binding(
                            agent.id,
                            &scope_key,
                            RotationReason::ResumeRejected.as_str(),
                        )
                        .await;
                    let handle = self
                        .spawn_session(
                            agent,
                            &scope_key,
                            scope_tag.as_deref(),
                            &config_digest,
                            None,
                            None,
                        )
                        .await?;
                    self.sessions.lock().await.insert(agent.id, handle.clone());
                    let handoff_reason = if eligible_for_handoff(
                        agent,
                        scope_tag.as_deref(),
                        RotationReason::ResumeRejected,
                    ) {
                        Some(RotationReason::ResumeRejected)
                    } else {
                        None
                    };
                    return Ok((handle, handoff_reason));
                }
                Err(error) => return Err(error),
            }
        }

        let retired_reason = binding
            .as_ref()
            .filter(|b| b.status == SessionBindingStatus::Retired)
            .and_then(|b| b.pending_rotate_reason.as_deref())
            .and_then(parse_rotation_reason)
            .filter(|reason| eligible_for_handoff(agent, scope_tag.as_deref(), *reason));

        let handle = self
            .spawn_session(
                agent,
                &scope_key,
                scope_tag.as_deref(),
                &config_digest,
                None,
                None,
            )
            .await?;
        self.sessions.lock().await.insert(agent.id, handle.clone());
        Ok((handle, pending_reason.or(retired_reason)))
    }

    async fn live_session(&self, agent_id: Uuid) -> Option<LocalSessionHandle> {
        let handle = self.sessions.lock().await.get(&agent_id).cloned()?;
        let status = handle.status.read().await;
        if !handle.command_tx.is_closed() && (status.running || status.recovering) {
            drop(status);
            return Some(handle);
        }
        drop(status);
        self.sessions.lock().await.remove(&agent_id);
        None
    }

    async fn existing_session(&self, agent_id: Uuid) -> Result<LocalSessionHandle, RuntimeError> {
        self.live_session(agent_id)
            .await
            .ok_or_else(|| RuntimeError::NotFound("agent runtime is not started".to_owned()))
    }

    async fn snapshot(handle: &LocalSessionHandle) -> RuntimeSessionStatus {
        let mut status = handle.status.read().await.clone();
        status.session_age_seconds = handle.started_at.read().await.elapsed().as_secs();
        status
    }

    async fn build_handoff_context(
        &self,
        agent: &Agent,
        options: &ReplyOptions,
        reason: RotationReason,
        current_message_id: Uuid,
    ) -> Vec<DeliveryMessage> {
        let Some(store) = self.session_store.get() else {
            return Vec::new();
        };
        let transport = self
            .registry
            .get(&agent.runtime)
            .map(|driver| driver.platform_action_transport())
            .unwrap_or(PlatformActionTransport::Mcp);
        let scope_tag = options
            .scope_tag
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());

        let (handoff, max_chars) = if !agent.is_worker {
            let working_state = store
                .get_working_state(agent.id)
                .await
                .ok()
                .flatten()
                .map(|ws| {
                    let mut lines = vec![ws.summary.trim().to_owned()];
                    if let Some(ch) = ws
                        .channel_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        lines.push(format!("Channel: {ch}"));
                    }
                    if let Some(num) = ws.task_number {
                        lines.push(format!("Task: #{num}"));
                    }
                    if let Some(hint) = ws
                        .next_step_hint
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        lines.push(format!("Next step: {hint}"));
                    }
                    lines.join("\n")
                });

            let is_default_assistant = store
                .assistant_agent_id()
                .await
                .ok()
                .flatten()
                .is_some_and(|id| id == agent.id);
            let active_dispatches = if is_default_assistant {
                store
                    .list_work_dispatches(WorkDispatchFilter {
                        assistant_agent_id: Some(agent.id),
                        status: None,
                        dir: None,
                        limit: 3,
                    })
                    .await
                    .ok()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|dispatch| {
                        format!(
                            "[{}] {} @ {}: {}",
                            dispatch.status.as_str(),
                            dispatch.runtime,
                            dispatch.dir,
                            truncate_preview(&dispatch.brief, 120)
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let mut turns = store
                .list_message_page(agent.channel_id, 9, None, None)
                .await
                .ok()
                .unwrap_or_default();
            turns.retain(|msg| msg.id != current_message_id);
            if turns.len() > 8 {
                turns = turns.split_off(turns.len() - 8);
            }
            let recent_turns = turns
                .into_iter()
                .map(|msg| {
                    let sender = match msg.role {
                        MessageRole::User => "user".to_owned(),
                        MessageRole::Assistant => {
                            if msg.agent_id == Some(agent.id) {
                                agent.name.clone()
                            } else if let Some(id) = msg.agent_id {
                                format!("agent:{id}")
                            } else {
                                "assistant".to_owned()
                            }
                        }
                    };
                    HandoffTurn {
                        sender,
                        text: msg.content,
                    }
                })
                .collect();

            let memory_md_path = self
                .config
                .workspace_root
                .join(agent.id.to_string())
                .join("MEMORY.md");
            let file_hint = tokio::fs::read_to_string(&memory_md_path)
                .await
                .ok()
                .map(|raw| raw.trim().to_owned())
                .filter(|raw| !raw.is_empty());
            let memory_hint = if file_hint.is_some() {
                file_hint
            } else if let Some(provider) = self.knowledge_provider.get() {
                provider
                    .snapshot(agent)
                    .await
                    .ok()
                    .map(|snap| snap.agent_index.trim().to_owned())
                    .filter(|idx| !idx.is_empty())
            } else {
                None
            };

            (
                SessionHandoff {
                    mode: HandoffMode::ConversationResume,
                    reason,
                    working_state,
                    active_dispatches,
                    recent_turns,
                    memory_hint,
                },
                6_000,
            )
        } else {
            let Some(source) = scope_tag else {
                return Vec::new();
            };
            let dispatches = store
                .list_recent_worker_dispatches_for_source(agent.id, source, 2)
                .await
                .ok()
                .unwrap_or_default();
            if dispatches.is_empty() {
                return Vec::new();
            }
            let active_dispatches = dispatches
                .into_iter()
                .map(|dispatch| {
                    let outcome = dispatch
                        .result_summary
                        .as_deref()
                        .or(dispatch.error_detail.as_deref())
                        .unwrap_or("(no summary)");
                    format!(
                        "[{}] {} -> {}",
                        dispatch.status.as_str(),
                        truncate_preview(&dispatch.brief, 100),
                        truncate_preview(outcome, 160)
                    )
                })
                .collect();
            (
                SessionHandoff {
                    mode: HandoffMode::WorkRecap,
                    reason,
                    working_state: None,
                    active_dispatches,
                    recent_turns: Vec::new(),
                    memory_hint: None,
                },
                2_000,
            )
        };

        let rendered = render_handoff_prompt(&handoff, transport, max_chars);
        if rendered.trim().is_empty() {
            return Vec::new();
        }
        vec![DeliveryMessage {
            channel_id: agent.channel_id,
            channel_name: "system".to_owned(),
            sender_name: "session_handoff".to_owned(),
            sender_type: "system".to_owned(),
            content: rendered,
            ..Default::default()
        }]
    }

    async fn run_reply(
        &self,
        agent: &Agent,
        message: &Message,
        accepted: Option<oneshot::Sender<()>>,
        options: ReplyOptions,
    ) -> Result<String, RuntimeError> {
        let (handle, handoff_reason) = self.session_handle_for_delivery(agent, &options).await?;
        let context = match handoff_reason {
            Some(reason) => {
                self.build_handoff_context(agent, &options, reason, message.id)
                    .await
            }
            None => Vec::new(),
        };
        let (sender_type, sender_name) = match message.role {
            cocli_store::MessageRole::User => ("user".to_owned(), "user".to_owned()),
            cocli_store::MessageRole::Assistant => {
                let name = message
                    .agent_id
                    .map(|id| format!("worker:{id}"))
                    .unwrap_or_else(|| "worker".to_owned());
                ("agent".to_owned(), name)
            }
        };
        let delivery = AgentDeliverMsg {
            agent_id: agent.id.to_string(),
            message: DeliveryMessage {
                channel_id: message.channel_id,
                sender_name,
                sender_type,
                content: message.content.clone(),
                channel_name: "local".to_owned(),
                channel_type: "channel".to_owned(),
                seq: message.seq,
                message_id: message.id.to_string(),
                timestamp: message.created_at.to_rfc3339(),
                ..Default::default()
            },
            context,
            ..Default::default()
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        handle
            .command_tx
            .send(LocalSessionCommand::Reply {
                delivery,
                accepted,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::NotFound("agent runtime session exited".to_owned()))?;
        reply_rx
            .await
            .map_err(|_| RuntimeError::NotFound("agent runtime reply channel closed".to_owned()))?
    }

    async fn refresh_runtime_knowledge(&self, agent: &Agent) -> Result<(), RuntimeError> {
        let Some(provider) = self.knowledge_provider.get() else {
            return Ok(());
        };
        let snapshot = provider.snapshot(agent).await?;
        materialize_runtime_knowledge(&self.config, agent, &snapshot).await
    }
}

#[async_trait]
impl RuntimeService for LocalRuntimeService {
    fn set_history_sink(&self, sink: Arc<dyn RuntimeHistorySink>) {
        let _ = self.history_sink.set(sink);
    }

    fn set_knowledge_provider(&self, provider: Arc<dyn RuntimeKnowledgeProvider>) {
        let _ = self.knowledge_provider.set(provider);
    }

    fn set_bridge_token_provider(&self, provider: Arc<dyn RuntimeBridgeTokenProvider>) {
        let _ = self.bridge_token_provider.set(provider);
    }

    fn set_live_event_sink(&self, sink: Arc<dyn LiveEventSink>) {
        let _ = self.live_event_sink.set(sink);
    }

    fn set_session_store(&self, store: Store) {
        let _ = self.session_store.set(store);
    }

    fn start_idle_reaper(self: Arc<Self>) {
        if !self
            .idle_reaper_started
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            drop(self.spawn_idle_reaper(self.config.idle_reaper_interval));
        }
    }

    async fn list(&self) -> Vec<RuntimeInfo> {
        self.catalog.clone()
    }

    async fn reply(&self, agent: &Agent, message: &Message) -> Result<String, RuntimeError> {
        self.run_reply(agent, message, None, ReplyOptions::default())
            .await
    }

    async fn reply_tracked(
        &self,
        agent: &Agent,
        message: &Message,
        accepted: oneshot::Sender<()>,
    ) -> Result<String, RuntimeError> {
        self.run_reply(agent, message, Some(accepted), ReplyOptions::default())
            .await
    }

    async fn reply_with_options(
        &self,
        agent: &Agent,
        message: &Message,
        options: ReplyOptions,
    ) -> Result<String, RuntimeError> {
        self.run_reply(agent, message, None, options).await
    }

    async fn reply_tracked_with_options(
        &self,
        agent: &Agent,
        message: &Message,
        accepted: oneshot::Sender<()>,
        options: ReplyOptions,
    ) -> Result<String, RuntimeError> {
        self.run_reply(agent, message, Some(accepted), options)
            .await
    }

    async fn start(&self, agent: &Agent) -> Result<RuntimeSessionStatus, RuntimeError> {
        let (handle, handoff_reason) = self
            .session_handle_for_delivery(agent, &ReplyOptions::default())
            .await?;
        if let Some(reason) = handoff_reason {
            let (scope_key, _) = scope_key_and_tag(agent, &ReplyOptions::default());
            self.pending_handoffs
                .lock()
                .await
                .insert((agent.id, scope_key), reason);
        }
        Ok(Self::snapshot(&handle).await)
    }

    async fn stop(&self, agent_id: Uuid) -> Result<(), RuntimeError> {
        let stop_lock = self.session_lock(agent_id).await;
        let _guard = stop_lock.lock().await;
        self.stop_locked_with_reason(agent_id, "manual_stop", true)
            .await
    }

    async fn cancel(&self, agent_id: Uuid) -> Result<(), RuntimeError> {
        let handle = self.existing_session(agent_id).await?;
        let (reply_tx, reply_rx) = oneshot::channel();
        handle
            .command_tx
            .send(LocalSessionCommand::Cancel { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::NotFound("agent runtime session exited".to_owned()))?;
        reply_rx
            .await
            .map_err(|_| RuntimeError::NotFound("turn cancel reply channel closed".to_owned()))?
    }

    async fn steer(&self, agent_id: Uuid, input: &str) -> Result<(), RuntimeError> {
        let handle = self.existing_session(agent_id).await?;
        let (reply_tx, reply_rx) = oneshot::channel();
        handle
            .command_tx
            .send(LocalSessionCommand::Steer {
                input: input.to_owned(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::NotFound("agent runtime session exited".to_owned()))?;
        reply_rx
            .await
            .map_err(|_| RuntimeError::NotFound("turn steer reply channel closed".to_owned()))?
    }

    async fn fork(&self, agent: &Agent, reason: &str) -> Result<RuntimeForkResult, RuntimeError> {
        let fork_kind = classify_fork_reason(reason);
        let (scope_key, scope_tag) = scope_key_and_tag(agent, &ReplyOptions::default());
        let config_digest = agent_config_digest(&self.config, agent);

        if fork_kind == ForkKind::Manual {
            let (handle, _) = self
                .session_handle_for_delivery(agent, &ReplyOptions::default())
                .await?;
            let status = Self::snapshot(&handle).await;
            if status.active_turn {
                return Err(RuntimeError::Busy(
                    "cannot fork while a turn is active".to_owned(),
                ));
            }
            if status.supports_thread_fork {
                let (reply_tx, reply_rx) = oneshot::channel();
                handle
                    .command_tx
                    .send(LocalSessionCommand::Fork { reply: reply_tx })
                    .await
                    .map_err(|_| {
                        RuntimeError::NotFound("agent runtime session exited".to_owned())
                    })?;
                let fork_id = reply_rx.await.map_err(|_| {
                    RuntimeError::NotFound("thread fork reply channel closed".to_owned())
                })??;
                if let Some(store) = self.session_store.get() {
                    let active_session_row_id = store
                        .current_agent_session(agent.id)
                        .await
                        .ok()
                        .flatten()
                        .map(|row| row.id);
                    let _ = store
                        .upsert_session_binding(UpsertSessionBinding {
                            agent_id: agent.id,
                            scope_key,
                            active_session_row_id,
                            cli_session_id: Some(fork_id.clone()),
                            config_digest: Some(config_digest),
                            last_scope_tag: scope_tag,
                            status: SessionBindingStatus::Active,
                            turn_count: 0,
                            last_context_pct: None,
                            consecutive_failures: 0,
                            tainted: false,
                            pending_rotate_reason: None,
                        })
                        .await;
                }
                return Ok(RuntimeForkResult {
                    fork_id,
                    native: true,
                });
            }
        }

        let start_lock = self.session_lock(agent.id).await;
        let _guard = start_lock.lock().await;
        if let Some(handle) = self.live_session(agent.id).await {
            let status = Self::snapshot(&handle).await;
            if status.active_turn {
                return Err(RuntimeError::Busy(
                    "cannot fork while a turn is active".to_owned(),
                ));
            }
            self.stop_locked_with_reason(
                agent.id,
                RotationReason::ExplicitReset.as_str(),
                false,
            )
            .await?;
        }
        if let Some(store) = self.session_store.get() {
            let _ = store
                .retire_session_binding(
                    agent.id,
                    &scope_key,
                    RotationReason::ExplicitReset.as_str(),
                )
                .await;
        }
        tracing::info!(
            agent_id = %agent.id,
            ?fork_kind,
            "restarting local runtime with fresh context for thread fork"
        );
        let restarted = self
            .spawn_session(
                agent,
                &scope_key,
                scope_tag.as_deref(),
                &config_digest,
                None,
                None,
            )
            .await?;
        self.sessions
            .lock()
            .await
            .insert(agent.id, restarted.clone());
        if !agent.is_worker {
            self.pending_handoffs
                .lock()
                .await
                .insert((agent.id, scope_key), RotationReason::ExplicitReset);
        }
        let restarted_status = Self::snapshot(&restarted).await;
        Ok(RuntimeForkResult {
            fork_id: if restarted_status.session_id.is_empty() {
                Uuid::new_v4().to_string()
            } else {
                restarted_status.session_id
            },
            native: false,
        })
    }

    async fn status(&self, agent: &Agent) -> Result<RuntimeSessionStatus, RuntimeError> {
        let Some(handle) = self.live_session(agent.id).await else {
            let mut status = inactive_session_status(agent);
            if let Some(recovery) = self.recovery.lock().await.status(&agent.id.to_string()) {
                status.recovery = Some(RuntimeRecoveryStatus {
                    provider: recovery.provider,
                    reason: recovery.stop_reason,
                    expected_recovery_at_ms: 0,
                });
            }
            return Ok(status);
        };
        Ok(Self::snapshot(&handle).await)
    }

    async fn metrics(&self) -> RuntimeMetricsSnapshot {
        let snapshot = self.metrics.snapshot();
        RuntimeMetricsSnapshot {
            counters: snapshot.counters,
            gauges: snapshot.gauges,
        }
    }

    async fn check_clis(&self, force: bool) -> Result<Vec<cocli_api::CliCheckEntry>, RuntimeError> {
        let data_root = self
            .config
            .workspace_root
            .parent()
            .unwrap_or(&self.config.workspace_root);
        let mut opts = crate::cli_check::CliCheckOptions::new(data_root.join("cli-check.json"));
        opts.force = force;
        let mut runtimes = Vec::new();
        for name in crate::cli_check::CLI_CHECK_RUNTIMES {
            if let Some(info) = self.catalog.iter().find(|entry| entry.name == name) {
                runtimes.push(name.to_owned());
                if let Some(binary) = info.binary.as_deref() {
                    opts.binaries.insert(name.to_owned(), PathBuf::from(binary));
                }
            }
        }
        if runtimes.is_empty() {
            return Ok(Vec::new());
        }
        opts.runtimes = runtimes;
        Ok(crate::cli_check::run_cli_checks(opts).await)
    }

    async fn inspect_mcp(&self) -> Result<cocli_driver_core::McpInventory, RuntimeError> {
        Ok(crate::mcp::inspect(&self.catalog, &self.config).await)
    }

    async fn inspect_mcp_capabilities(
        &self,
    ) -> Result<cocli_driver_core::McpCapabilitySnapshot, RuntimeError> {
        Ok(crate::mcp::capabilities(&self.catalog, &self.config).await)
    }

    async fn preflight_mcp(
        &self,
        plan: &cocli_driver_core::McpPlan,
    ) -> Result<cocli_driver_core::McpPreflightReport, RuntimeError> {
        Ok(crate::mcp::preflight(&self.catalog, &self.config, plan).await)
    }

    async fn apply_mcp(
        &self,
        request: cocli_driver_core::McpApplyExecutionRequest,
        journal: Arc<dyn McpApplyJournalSink>,
    ) -> Result<cocli_driver_core::McpApplyExecutionResult, RuntimeError> {
        Ok(crate::mcp::apply(&self.catalog, &self.config, request, journal.as_ref()).await)
    }

    async fn rollback_mcp(
        &self,
        request: cocli_driver_core::McpRollbackExecutionRequest,
    ) -> Result<cocli_driver_core::McpRollbackExecutionResult, RuntimeError> {
        Ok(crate::mcp::rollback(&self.catalog, &self.config, request).await)
    }

    fn skill_compatibility(&self, runtime: &str) -> RuntimeSkillCompatibility {
        crate::skills::compatibility(&self.registry, runtime)
    }

    async fn list_skills(&self, agent: &Agent) -> Result<Vec<RuntimeSkill>, RuntimeError> {
        crate::skills::list(&self.registry, &self.config, agent).await
    }

    async fn inspect_skills(
        &self,
        agent: &Agent,
    ) -> Result<cocli_api::RuntimeSkillInspection, RuntimeError> {
        crate::skills::inspect(&self.registry, &self.config, agent).await
    }

    async fn inspect_machine_skills(
        &self,
        runtime: &str,
    ) -> Result<cocli_api::RuntimeSkillInspection, RuntimeError> {
        crate::skills::inspect_machine(&self.registry, &self.config, runtime).await
    }

    async fn governance_skill_target(
        &self,
        agent: &Agent,
        skill_name: &str,
    ) -> Result<cocli_api::GovernanceSkillTarget, RuntimeError> {
        crate::skills::governance_target(&self.registry, &self.config, agent, skill_name)
    }

    async fn governance_scope_capabilities(
        &self,
        runtime: &str,
        scope: &str,
        scope_root: Option<&Path>,
    ) -> Result<Vec<cocli_api::GovernanceScopeCapability>, RuntimeError> {
        crate::skills::governance_scope_capabilities(
            &self.registry,
            &self.config,
            runtime,
            scope,
            scope_root,
        )
    }

    async fn governance_skill_target_in_scope(
        &self,
        runtime: &str,
        scope: &str,
        scope_root: Option<&Path>,
        skill_name: &str,
    ) -> Result<cocli_api::GovernanceSkillTarget, RuntimeError> {
        crate::skills::governance_target_in_scope(
            &self.registry,
            &self.config,
            runtime,
            scope,
            scope_root,
            skill_name,
        )
    }

    async fn governance_managed_artifact_root(&self) -> Result<PathBuf, RuntimeError> {
        let data_root = self.config.workspace_root.parent().ok_or_else(|| {
            RuntimeError::Unsupported("cocli data root is unavailable".to_owned())
        })?;
        Ok(data_root.join("managed-skills/v1/artifacts"))
    }

    async fn install_skill(
        &self,
        agent: &Agent,
        skill_name: &str,
        files: &[SkillLibraryFile],
    ) -> Result<String, RuntimeError> {
        let install_path =
            crate::skills::install(&self.registry, &self.config, agent, skill_name, files).await?;
        self.stop(agent.id).await?;
        Ok(install_path)
    }

    async fn uninstall_skill(&self, agent: &Agent, install_path: &str) -> Result<(), RuntimeError> {
        crate::skills::uninstall(&self.registry, &self.config, agent, install_path).await?;
        self.stop(agent.id).await
    }

    async fn list_skill_files(
        &self,
        agent: &Agent,
        install_path: &str,
    ) -> Result<Vec<RuntimeSkillFileEntry>, RuntimeError> {
        crate::skills::list_files(&self.registry, &self.config, agent, install_path).await
    }

    async fn read_skill_file(
        &self,
        agent: &Agent,
        install_path: &str,
        relative_path: &str,
    ) -> Result<RuntimeSkillFileContent, RuntimeError> {
        crate::skills::read_file(
            &self.registry,
            &self.config,
            agent,
            install_path,
            relative_path,
        )
        .await
    }

    async fn probe_recovery(
        &self,
        agent: &Agent,
    ) -> Result<RuntimeRecoveryProbeResult, RuntimeError> {
        let agent_id = agent.id.to_string();
        if !self.recovery.lock().await.contains(&agent_id) {
            return Ok(RuntimeRecoveryProbeResult {
                result: ProbeResult::NoState.as_wire().to_owned(),
                detail: String::new(),
            });
        }

        self.metrics.inc_recovery_probe_scheduled();
        self.stop(agent.id).await?;
        match self
            .session_handle_for_delivery(agent, &ReplyOptions::default())
            .await
        {
            Ok(_) => {
                let mut recovery = self.recovery.lock().await;
                recovery.clear(&agent_id);
                self.metrics.inc_recovery_probe_recovered();
                self.metrics.set_recovery_tracked_agents(recovery.len());
                Ok(RuntimeRecoveryProbeResult {
                    result: ProbeResult::Recovered.as_wire().to_owned(),
                    detail: "local runtime restarted successfully".to_owned(),
                })
            }
            Err(error) => {
                let mut recovery = self.recovery.lock().await;
                recovery.complete_probe(&agent_id, StdInstant::now(), ProbeResult::Error);
                self.metrics.inc_recovery_probe_error();
                self.metrics.set_recovery_tracked_agents(recovery.len());
                Ok(RuntimeRecoveryProbeResult {
                    result: ProbeResult::Error.as_wire().to_owned(),
                    detail: error.to_string(),
                })
            }
        }
    }
}

const MEMORY_MANIFEST_PATH: &str = "memory/.cocli-memory-manifest.json";
const MAX_PROMPT_MEMORY_INDEX_CHARS: usize = 16 * 1024;

fn stop_reply_timeout() -> Duration {
    if cfg!(test) {
        Duration::from_millis(100)
    } else {
        Duration::from_secs(5)
    }
}

async fn materialize_runtime_knowledge(
    config: &LocalRuntimeConfig,
    agent: &Agent,
    snapshot: &RuntimeKnowledgeSnapshot,
) -> Result<(), RuntimeError> {
    let workspace_dir = config.workspace_root.join(agent.id.to_string());
    tokio::fs::create_dir_all(&workspace_dir)
        .await
        .map_err(|error| runtime_knowledge_io_error("create workspace", &error))?;

    let previous_paths = read_memory_manifest(&workspace_dir).await;
    let mut current_paths = BTreeSet::new();
    for file in &snapshot.files {
        if !current_paths.insert(file.relative_path.clone()) {
            return Err(RuntimeError::Delivery(format!(
                "duplicate runtime knowledge path: {}",
                file.relative_path
            )));
        }
        let target = managed_workspace_path(&workspace_dir, &file.relative_path)
            .map_err(|error| runtime_knowledge_io_error("resolve memory mirror path", &error))?;
        atomic_write_file(&target, file.content.as_bytes(), true)
            .await
            .map_err(|error| runtime_knowledge_io_error("write memory mirror", &error))?;
    }

    for stale in previous_paths.difference(&current_paths) {
        let target = match managed_workspace_path(&workspace_dir, stale) {
            Ok(target) => target,
            Err(error) => {
                tracing::warn!(path = stale, %error, "ignored invalid stale memory mirror path");
                continue;
            }
        };
        match tokio::fs::remove_file(&target).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(
                    path = %target.display(),
                    %error,
                    "failed to remove stale memory mirror file"
                );
            }
        }
    }

    let manifest_path = managed_workspace_path(&workspace_dir, MEMORY_MANIFEST_PATH)
        .map_err(|error| runtime_knowledge_io_error("resolve memory manifest", &error))?;
    let managed: Vec<&str> = current_paths.iter().map(String::as_str).collect();
    let manifest = serde_json::to_vec_pretty(&managed).map_err(|error| {
        RuntimeError::Delivery(format!(
            "failed to serialize runtime memory manifest: {error}"
        ))
    })?;
    atomic_write_file(&manifest_path, &manifest, false)
        .await
        .map_err(|error| runtime_knowledge_io_error("write memory manifest", &error))?;
    Ok(())
}

async fn read_memory_manifest(workspace_dir: &Path) -> BTreeSet<String> {
    let path = match managed_workspace_path(workspace_dir, MEMORY_MANIFEST_PATH) {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(%error, "failed to resolve runtime memory manifest");
            return BTreeSet::new();
        }
    };
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return BTreeSet::new(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "failed to read runtime memory manifest");
            return BTreeSet::new();
        }
    };
    match serde_json::from_slice::<Vec<String>>(&bytes) {
        Ok(paths) => paths.into_iter().collect(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "ignored invalid runtime memory manifest");
            BTreeSet::new()
        }
    }
}

fn managed_workspace_path(workspace_dir: &Path, relative_path: &str) -> io::Result<PathBuf> {
    let relative = Path::new(relative_path);
    if relative.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "absolute runtime knowledge path is not allowed",
        ));
    }
    let mut components = relative.components();
    if components.next() != Some(Component::Normal("memory".as_ref())) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "runtime knowledge path must be inside memory/",
        ));
    }
    if components.any(|component| !matches!(component, Component::Normal(_))) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "runtime knowledge path contains unsafe components",
        ));
    }
    let file_name = relative.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "runtime knowledge path must name a file",
        )
    })?;
    let parent = relative.parent().unwrap_or(Path::new(""));
    let parent_relative = parent.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "runtime knowledge path must be valid UTF-8",
        )
    })?;
    let resolved_parent = cocli_agent::workspace::resolve_within(workspace_dir, parent_relative)?;
    Ok(resolved_parent.join(file_name))
}

async fn atomic_write_file(path: &Path, content: &[u8], read_only: bool) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "runtime knowledge file has no parent",
        )
    })?;
    tokio::fs::create_dir_all(parent).await?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("memory");
    let temporary = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));
    tokio::fs::write(&temporary, content).await?;
    set_runtime_file_permissions(&temporary, read_only).await?;
    if let Err(error) = tokio::fs::rename(&temporary, path).await {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(error);
    }
    Ok(())
}

#[cfg(unix)]
async fn set_runtime_file_permissions(path: &Path, read_only: bool) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mode = if read_only { 0o400 } else { 0o600 };
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).await
}

#[cfg(not(unix))]
async fn set_runtime_file_permissions(path: &Path, read_only: bool) -> io::Result<()> {
    let mut permissions = tokio::fs::metadata(path).await?.permissions();
    permissions.set_readonly(read_only);
    tokio::fs::set_permissions(path, permissions).await
}

fn runtime_knowledge_io_error(action: &str, error: &io::Error) -> RuntimeError {
    RuntimeError::Delivery(format!("{action}: {error}"))
}

fn truncate_memory_index(index: &str) -> String {
    let mut chars = index.chars();
    let truncated: String = chars.by_ref().take(MAX_PROMPT_MEMORY_INDEX_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}\n\n<!-- index truncated for runtime prompt -->")
    } else {
        truncated
    }
}

async fn start_running_actor(
    registry: &Arc<RuntimeRegistry>,
    config: &LocalRuntimeConfig,
    agent: &Agent,
    resume_session: Option<&str>,
    knowledge_provider: Option<&Arc<dyn RuntimeKnowledgeProvider>>,
    bridge_token_provider: Option<&Arc<dyn RuntimeBridgeTokenProvider>>,
) -> Result<AgentActor<cocli_agent::state::Running>, RuntimeError> {
    let (_command_tx, command_rx) = mpsc::channel(4);
    let (outbound_tx, _outbound_rx) = mpsc::channel(16);
    let (state_tx, _state_rx) = mpsc::channel(4);
    let (obs_tx, _obs_rx) = broadcast::channel(16);
    let actor = AgentActor::<Idle> {
        id: agent.id.to_string(),
        mailbox: command_rx,
        outbound: outbound_tx,
        state_tx,
        obs_tx,
        state: Idle,
    };
    let workspace_dir = config.workspace_root.join(agent.id.to_string());
    let knowledge = match knowledge_provider {
        Some(provider) => {
            let knowledge = provider.snapshot(agent).await?;
            materialize_runtime_knowledge(config, agent, &knowledge).await?;
            knowledge
        }
        None => RuntimeKnowledgeSnapshot::default(),
    };
    let current_date = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let model = agent.model.as_deref().unwrap_or_default();
    let system_prompt = build_local_system_prompt(&LocalPromptConfig {
        agent_id: &agent.id.to_string(),
        agent_name: &agent.name,
        instructions: agent.instructions.as_deref().unwrap_or_default(),
        runtime: &agent.runtime,
        model,
        workspace_dir: &workspace_dir,
        current_date: &current_date,
        agent_memory_index: &truncate_memory_index(&knowledge.agent_index),
        channel_memory_index: &truncate_memory_index(&knowledge.channel_index),
    });
    let initial_prompt =
        compose_session_bootstrap_prompt(&system_prompt, LOCAL_INITIALIZATION_PROMPT);
    let auth_token = match bridge_token_provider {
        Some(provider) => provider.token(agent.id).await?,
        None => config.auth_token.clone(),
    };
    let permission_mode =
        cocli_driver_core::PermissionMode::parse(&agent.permission_mode).unwrap_or_default();
    let start = actor.start(StartCfg {
        registry: Arc::clone(registry),
        runtime_name: agent.runtime.clone(),
        workspace_root: config.workspace_root.clone(),
        work_dir: agent.work_dir.as_deref().map(PathBuf::from),
        permission_mode,
        server_url: config.server_url.clone(),
        auth_token,
        channel_id: Uuid::nil(),
        channel_name: String::new(),
        model: model.to_owned(),
        launch_id: Uuid::new_v4().to_string(),
        resume_session: resume_session.map(str::to_owned),
        system_prompt,
        initial_prompt,
        env_vars: HashMap::new(),
    });
    let mut running = tokio::time::timeout(config.turn_timeout, start)
        .await
        .map_err(|_| RuntimeError::Delivery("runtime startup timed out".to_owned()))?
        .map_err(|error| RuntimeError::Delivery(error.to_string()))?;

    if let Err(error) = wait_for_turn(&mut running, config.turn_timeout, false).await {
        let _stopping = running.stop(true).await;
        return Err(error);
    }
    Ok(running)
}

fn runtime_status_for_running(
    agent: &Agent,
    running: &AgentActor<cocli_agent::state::Running>,
) -> RuntimeSessionStatus {
    let driver = &running.state.driver;
    RuntimeSessionStatus {
        agent_id: agent.id,
        session_id: running.state.session_id.clone(),
        runtime: agent.runtime.clone(),
        model: agent.model.clone(),
        running: true,
        recovering: false,
        active_turn: false,
        supports_turn_cancel: driver.supports_turn_cancel(),
        supports_turn_steer: driver.supports_turn_steer(),
        supports_thread_fork: driver.supports_thread_fork(),
        input_tokens: 0,
        context_window_tokens: driver.context_window_tokens().unwrap_or_default() as u64,
        context_util_pct: 0.0,
        tier: ContextPressureTier::Healthy.as_str().to_owned(),
        fork_suggested: false,
        session_age_seconds: 0,
        recovery: None,
    }
}

async fn restart_with_watchdog(
    context: RuntimeRestartContext<'_>,
    commands: &mut mpsc::Receiver<LocalSessionCommand>,
) -> Option<AgentActor<cocli_agent::state::Running>> {
    let RuntimeRestartContext {
        registry,
        config,
        agent,
        metrics,
        knowledge_provider,
        bridge_token_provider,
    } = context;
    let agent_id = agent.id.to_string();
    let mut watchdog = WatchdogStore::new();
    watchdog.register_down(&agent_id, &agent.name);

    loop {
        let event = watchdog.plan_restart(&agent_id, &agent.name)?;
        if event.action == "max_retries_exceeded" {
            metrics.inc_local_watchdog_exhausted();
            tracing::error!(
                agent_id = %agent.id,
                attempts = event.attempt,
                "local runtime watchdog exhausted restart attempts"
            );
            return None;
        }

        let retry_index = event
            .attempt
            .saturating_sub(AUTO_RETRY_MAX + 1)
            .min(config.watchdog_backoff.len() as i32 - 1) as usize;
        let delay = config.watchdog_backoff[retry_index];
        tracing::warn!(
            agent_id = %agent.id,
            attempt = event.attempt,
            delay_ms = delay.as_millis(),
            "local runtime exited; watchdog scheduled restart"
        );

        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            command = commands.recv() => {
                if reject_command_during_recovery(command) {
                    return None;
                }
                continue;
            }
        }

        match start_running_actor(
            registry,
            config,
            agent,
            None,
            knowledge_provider,
            bridge_token_provider,
        )
        .await
        {
            Ok(running) => {
                metrics.inc_local_watchdog_restart();
                metrics.inc_local_session_started();
                let _ = watchdog.mark_recovered(&agent_id);
                tracing::info!(
                    agent_id = %agent.id,
                    attempt = event.attempt,
                    "local runtime watchdog restart succeeded"
                );
                return Some(running);
            }
            Err(error) => {
                metrics.inc_local_watchdog_failure();
                let _ = watchdog.mark_restart_failed(&agent_id, error.to_string());
                tracing::warn!(
                    agent_id = %agent.id,
                    attempt = event.attempt,
                    %error,
                    "local runtime watchdog restart failed"
                );
            }
        }
    }
}

async fn recover_from_quota(
    context: RuntimeRestartContext<'_>,
    commands: &mut mpsc::Receiver<LocalSessionCommand>,
    recovery: &Mutex<RecoveryStore>,
    expected_at: Option<StdInstant>,
) -> Option<AgentActor<cocli_agent::state::Running>> {
    let RuntimeRestartContext {
        registry,
        config,
        agent,
        metrics,
        knowledge_provider,
        bridge_token_provider,
    } = context;
    let agent_id = agent.id.to_string();
    let mut delay = expected_at
        .map(|expected| expected.saturating_duration_since(StdInstant::now()))
        .unwrap_or(config.recovery_backoff[0]);

    for attempt in 0..config.recovery_backoff.len() {
        tracing::warn!(
            agent_id = %agent.id,
            attempt = attempt + 1,
            delay_ms = delay.as_millis(),
            "quota recovery probe scheduled"
        );
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            command = commands.recv() => {
                if reject_command_during_recovery(command) {
                    return None;
                }
                continue;
            }
        }

        let due = recovery.lock().await.due_probes(StdInstant::now());
        if !due.iter().any(|probe| probe.agent_id == agent_id) {
            delay = config.recovery_backoff[(attempt + 1).min(config.recovery_backoff.len() - 1)];
            continue;
        }

        metrics.inc_recovery_probe_scheduled();
        match start_running_actor(
            registry,
            config,
            agent,
            None,
            knowledge_provider,
            bridge_token_provider,
        )
        .await
        {
            Ok(running) => {
                let mut recovery = recovery.lock().await;
                recovery.complete_probe(&agent_id, StdInstant::now(), ProbeResult::Recovered);
                metrics.inc_recovery_probe_recovered();
                metrics.set_recovery_tracked_agents(recovery.len());
                metrics.inc_local_session_started();
                tracing::info!(
                    agent_id = %agent.id,
                    attempt = attempt + 1,
                    "quota recovery probe succeeded"
                );
                return Some(running);
            }
            Err(error) => {
                let mut recovery = recovery.lock().await;
                recovery.complete_probe(&agent_id, StdInstant::now(), ProbeResult::Error);
                metrics.inc_recovery_probe_error();
                metrics.set_recovery_tracked_agents(recovery.len());
                tracing::warn!(
                    agent_id = %agent.id,
                    attempt = attempt + 1,
                    %error,
                    "quota recovery probe failed"
                );
                delay =
                    config.recovery_backoff[(attempt + 1).min(config.recovery_backoff.len() - 1)];
            }
        }
    }
    None
}

fn reject_command_during_recovery(command: Option<LocalSessionCommand>) -> bool {
    match command {
        Some(LocalSessionCommand::Reply { reply, .. }) => {
            let _ = reply.send(Err(RuntimeError::Busy(
                "agent runtime is recovering".to_owned(),
            )));
            false
        }
        Some(LocalSessionCommand::Cancel { reply })
        | Some(LocalSessionCommand::Steer { reply, .. }) => {
            let _ = reply.send(Err(RuntimeError::NotFound(
                "agent runtime is recovering".to_owned(),
            )));
            false
        }
        Some(LocalSessionCommand::Fork { reply }) => {
            let _ = reply.send(Err(RuntimeError::Busy(
                "agent runtime is recovering".to_owned(),
            )));
            false
        }
        Some(LocalSessionCommand::Stop { reply, .. }) => {
            let _ = reply.send(Ok(()));
            true
        }
        Some(LocalSessionCommand::HibernateIfIdle { reply, .. }) => {
            let _ = reply.send(false);
            false
        }
        None => true,
    }
}

fn rate_limit_is_limited(status: &str, overage_status: Option<&str>) -> bool {
    status.trim().eq_ignore_ascii_case("limited")
        || status.trim().eq_ignore_ascii_case("rejected")
        || overage_status.is_some_and(|value| value.trim().eq_ignore_ascii_case("limited"))
}

fn terminal_stop_reason(provider: &str) -> String {
    match provider.trim().to_lowercase().as_str() {
        "gemini" => "gemini_quota_terminal".to_owned(),
        "claude" => "claude_quota_terminal".to_owned(),
        "codex" => "codex_quota_terminal".to_owned(),
        other if !other.is_empty() => format!("terminal_driver_error:{other}"),
        _ => "terminal_driver_error".to_owned(),
    }
}

fn expected_recovery_time(resets_at: i64) -> (i64, Option<StdInstant>) {
    if resets_at <= 0 {
        return (0, None);
    }
    let expected_ms = resets_at.saturating_mul(1_000);
    let now_ms = chrono::Utc::now().timestamp_millis();
    let expected_at = if expected_ms <= now_ms {
        StdInstant::now()
    } else {
        StdInstant::now() + Duration::from_millis((expected_ms - now_ms) as u64)
    };
    (expected_ms, Some(expected_at))
}

async fn record_history(
    sink: &Option<Arc<dyn RuntimeHistorySink>>,
    event: RuntimeHistoryEvent,
) -> Result<(), RuntimeError> {
    let Some(sink) = sink else {
        return Ok(());
    };
    sink.record(event)
        .await
        .map_err(|error| RuntimeError::Delivery(format!("persist local runtime history: {error}")))
}

async fn record_session_start(
    sink: &Option<Arc<dyn RuntimeHistorySink>>,
    agent: &Agent,
    running: &AgentActor<cocli_agent::state::Running>,
) -> Result<(), RuntimeError> {
    record_history(
        sink,
        RuntimeHistoryEvent::SessionStarted {
            agent_id: agent.id,
            channel_id: None,
            session_id: running.state.session_id.clone(),
            launch_id: running.state.launch_id.clone(),
            started_at: chrono::Utc::now(),
        },
    )
    .await
}

async fn record_session_end(
    sink: &Option<Arc<dyn RuntimeHistorySink>>,
    agent: &Agent,
    running: &AgentActor<cocli_agent::state::Running>,
    totals: &SessionTotals,
    end_reason: &str,
) -> Result<(), RuntimeError> {
    record_history(
        sink,
        RuntimeHistoryEvent::SessionEnded {
            agent_id: agent.id,
            launch_id: running.state.launch_id.clone(),
            end_reason: end_reason.to_owned(),
            turn_count: totals.turn_count,
            input_tokens: totals.input_tokens,
            output_tokens: totals.output_tokens,
            cost_usd: totals.cost_usd,
            context_window: totals.context_window,
            ended_at: chrono::Utc::now(),
        },
    )
    .await
}

fn trajectory_entry(kind: &str, fields: serde_json::Value) -> serde_json::Value {
    let mut entry = serde_json::Map::new();
    entry.insert(
        "kind".to_owned(),
        serde_json::Value::String(kind.to_owned()),
    );
    entry.insert(
        "ts".to_owned(),
        serde_json::Value::Number(chrono::Utc::now().timestamp_millis().into()),
    );
    if let serde_json::Value::Object(fields) = fields {
        entry.extend(fields);
    }
    serde_json::Value::Object(entry)
}

fn tool_call_entry(id: String, name: String, input: serde_json::Value) -> serde_json::Value {
    let mut input = match input {
        serde_json::Value::Object(input) => input,
        other => {
            let mut input = serde_json::Map::new();
            input.insert("arguments".to_owned(), other);
            input
        }
    };
    input.insert("name".to_owned(), serde_json::Value::String(name));
    trajectory_entry(
        "tool_call",
        serde_json::json!({"id": id, "input": serde_json::Value::Object(input)}),
    )
}

async fn record_aborted_turn(
    sink: &Option<Arc<dyn RuntimeHistorySink>>,
    agent: &Agent,
    running: &AgentActor<cocli_agent::state::Running>,
    totals: &mut SessionTotals,
    turn: &mut ActiveReply,
    reason: &str,
) -> Result<(), RuntimeError> {
    totals.turn_count = totals.turn_count.saturating_add(1);
    turn.entries.push(trajectory_entry(
        "error",
        serde_json::json!({"text": reason}),
    ));
    record_history(
        sink,
        RuntimeHistoryEvent::TurnCompleted {
            agent_id: agent.id,
            channel_id: turn.channel_id,
            source_message_id: turn.source_message_id,
            session_id: running.state.session_id.clone(),
            launch_id: running.state.launch_id.clone(),
            turn_number: totals.turn_count,
            started_at: turn.started_at,
            ended_at: chrono::Utc::now(),
            input_tokens: 0,
            output_tokens: 0,
            cost_usd: 0.0,
            context_window: totals.context_window,
            entries: serde_json::Value::Array(turn.entries.clone()),
        },
    )
    .await
}

async fn emit_live_event(sink: &Option<Arc<dyn LiveEventSink>>, event: LiveEvent) {
    if let Some(sink) = sink {
        sink.emit(event).await;
    }
}

async fn run_local_session(
    mut running: AgentActor<cocli_agent::state::Running>,
    mut commands: mpsc::Receiver<LocalSessionCommand>,
    context: LocalSessionContext,
) -> Result<(), RuntimeError> {
    let LocalSessionContext {
        status,
        started_at,
        registry,
        config,
        agent,
        metrics,
        recovery,
        history_sink,
        knowledge_provider,
        bridge_token_provider,
        live_event_sink,
        session_store,
        scope_key,
        scope_tag,
        config_digest,
    } = context;
    let turn_idle_timeout = config.turn_idle_timeout;
    let turn_max_duration = config.turn_max_duration;
    let mut active: Option<ActiveReply> = None;
    let mut event_rx_live = true;
    let mut quota_recovery: Option<QuotaRecovery> = None;
    let mut totals = SessionTotals::default();
    let mut last_activity_at = Instant::now();
    macro_rules! persist_history {
        ($operation:expr) => {
            match $operation.await {
                Ok(value) => value,
                Err(error) => {
                    if let Some(turn) = active.as_mut() {
                        if let Some(reply) = turn.reply.take() {
                            let _ = reply.send(Err(RuntimeError::Delivery(error.to_string())));
                        }
                    }
                    if let Err(stop_error) = running.stop(true).await {
                        tracing::error!(
                            agent_id = %agent.id,
                            %stop_error,
                            "failed to reap runtime after durable history failure"
                        );
                    }
                    return Err(error);
                }
            }
        };
    }
    loop {
        let deadline = active
            .as_ref()
            .and_then(|turn| turn.timeout_at(turn_idle_timeout))
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(365 * 24 * 60 * 60));
        let deadline_live = active.as_ref().and_then(|turn| turn.deadline).is_some();

        tokio::select! {
            command = commands.recv() => match command {
                Some(LocalSessionCommand::Reply { delivery, accepted, reply }) => {
                    if active.is_some() {
                        let _ = reply.send(Err(RuntimeError::Busy(
                            "agent already has an active turn".to_owned(),
                        )));
                        continue;
                    }
                    let channel_id = delivery.message.channel_id;
                    let source_message_id =
                        Uuid::parse_str(&delivery.message.message_id).ok();
                    let input_text = delivery.message.content.clone();
                    match running.deliver(delivery).await {
                        Ok(()) => {
                            if running.state.respawn_ctx.is_some() {
                                event_rx_live = true;
                            }
                            metrics.inc_local_turn_started();
                            metrics.inc_local_active_turns();
                            if let Some(accepted) = accepted {
                                let _ = accepted.send(());
                            }
                            let now = Instant::now();
                            last_activity_at = now;
                            active = Some(ActiveReply {
                                reply: Some(reply),
                                text: String::new(),
                                last_error: None,
                                deadline: Some(now + turn_max_duration),
                                last_activity: now,
                                started_at: chrono::Utc::now(),
                                channel_id,
                                source_message_id,
                                entries: vec![trajectory_entry(
                                    "input",
                                    serde_json::json!({"text": input_text}),
                                )],
                            });
                            status.write().await.active_turn = true;
                            emit_live_event(
                                &live_event_sink,
                                LiveEvent::new(
                                    "turn_started",
                                    Some(channel_id),
                                    Some(agent.id),
                                    source_message_id,
                                    serde_json::json!({
                                        "runtime": agent.runtime.clone(),
                                        "model": agent.model.clone(),
                                    }),
                                ),
                            )
                            .await;
                        }
                        Err(error) => {
                            let _ = reply.send(Err(RuntimeError::Delivery(error)));
                        }
                    }
                }
                Some(LocalSessionCommand::Cancel { reply }) => {
                    let result = if active.is_none() {
                        Err(RuntimeError::NotFound("agent has no active turn".to_owned()))
                    } else {
                        running.turn_cancel().await.map_err(RuntimeError::Delivery)
                    };
                    if result.is_ok() {
                        last_activity_at = Instant::now();
                    }
                    let _ = reply.send(result);
                }
                Some(LocalSessionCommand::Steer { input, reply }) => {
                    let result = if active.is_none() {
                        Err(RuntimeError::NotFound("agent has no active turn".to_owned()))
                    } else {
                        running.turn_steer(&input).await.map_err(|error| {
                            if running.state.driver.supports_turn_steer() {
                                RuntimeError::Delivery(error)
                            } else {
                                RuntimeError::Unsupported(error)
                            }
                        })
                    };
                    if result.is_ok() {
                        last_activity_at = Instant::now();
                    }
                    let _ = reply.send(result);
                }
                Some(LocalSessionCommand::Fork { reply }) => {
                    let result = if active.is_some() {
                        Err(RuntimeError::Busy(
                            "cannot fork while a turn is active".to_owned(),
                        ))
                    } else {
                        running.thread_fork().await.map_err(|error| {
                            if running.state.driver.supports_thread_fork() {
                                RuntimeError::Delivery(error)
                            } else {
                                RuntimeError::Unsupported(error)
                            }
                        })
                    };
                    if let Ok(session_id) = &result {
                        persist_history!(record_session_end(
                            &history_sink,
                            &agent,
                            &running,
                            &totals,
                            "context_reset",
                        ));
                        running.state.session_id.clone_from(session_id);
                        running.state.launch_id = Uuid::new_v4().to_string();
                        running.state.turn_count = 0;
                        totals = SessionTotals::default();
                        persist_history!(record_session_start(&history_sink, &agent, &running));
                        status.write().await.session_id.clone_from(session_id);
                        last_activity_at = Instant::now();
                    }
                    let _ = reply.send(result);
                }
                Some(LocalSessionCommand::Stop {
                    end_reason,
                    park_on_stop,
                    reply,
                }) => {
                    let had_active_turn = active.is_some();
                    if let Some(turn) = active.as_mut() {
                        persist_history!(record_aborted_turn(
                            &history_sink,
                            &agent,
                            &running,
                            &mut totals,
                            turn,
                            "agent runtime stopped during active turn",
                        ));
                        if let Some(reply) = turn.reply.take() {
                            let _ = reply.send(Err(RuntimeError::Delivery(
                                "agent runtime stopped during active turn".to_owned(),
                            )));
                        }
                        metrics.inc_local_turn_cancelled();
                    }
                    if let Some(store) = session_store.as_ref() {
                        if had_active_turn {
                            record_binding_turn_outcome(
                                store,
                                &agent,
                                &scope_key,
                                scope_tag.as_deref(),
                                &config_digest,
                                true,
                                None,
                            )
                            .await;
                        } else if park_on_stop {
                            let _ = store.park_session_binding(agent.id, &scope_key).await;
                        }
                    }
                    persist_history!(record_session_end(
                        &history_sink,
                        &agent,
                        &running,
                        &totals,
                        &end_reason,
                    ));
                    running.stop(true).await.map_err(RuntimeError::Delivery)?;
                    if had_active_turn {
                        active.take();
                        metrics.dec_local_active_turns();
                    }
                    let mut state = status.write().await;
                    state.running = false;
                    state.active_turn = false;
                    let _ = reply.send(Ok(()));
                    break;
                }
                Some(LocalSessionCommand::HibernateIfIdle {
                    idle_for,
                    retire_reason,
                    reply,
                }) => {
                    if active.is_some()
                        || quota_recovery.is_some()
                        || last_activity_at.elapsed() < idle_for
                    {
                        let _ = reply.send(false);
                        continue;
                    }
                    let end_reason = retire_reason.map_or("idle_hibernate", RotationReason::as_str);
                    if let Some(store) = session_store.as_ref() {
                        if let Some(reason) = retire_reason {
                            let _ = store
                                .retire_session_binding(agent.id, &scope_key, reason.as_str())
                                .await;
                        } else {
                            let _ = store.park_session_binding(agent.id, &scope_key).await;
                        }
                    }
                    persist_history!(record_session_end(
                        &history_sink,
                        &agent,
                        &running,
                        &totals,
                        end_reason,
                    ));
                    let stop_result = running.stop(false).await;
                    let _ = cocli_pidfile::remove_agent_pidfile(&agent.id.to_string());
                    {
                        let mut state = status.write().await;
                        state.running = false;
                        state.active_turn = false;
                    }
                    let _ = reply.send(true);
                    stop_result.map_err(RuntimeError::Delivery)?;
                    break;
                }
                None => {
                    let had_active_turn = active.is_some();
                    if let Some(turn) = active.as_mut() {
                        persist_history!(record_aborted_turn(
                            &history_sink,
                            &agent,
                            &running,
                            &mut totals,
                            turn,
                            "runtime command channel closed during active turn",
                        ));
                    }
                    if let Some(store) = session_store.as_ref() {
                        if had_active_turn {
                            record_binding_turn_outcome(
                                store,
                                &agent,
                                &scope_key,
                                scope_tag.as_deref(),
                                &config_digest,
                                true,
                                None,
                            )
                            .await;
                        } else {
                            let _ = store.park_session_binding(agent.id, &scope_key).await;
                        }
                    }
                    persist_history!(record_session_end(
                        &history_sink,
                        &agent,
                        &running,
                        &totals,
                        "shutdown",
                    ));
                    running.stop(true).await.map_err(RuntimeError::Delivery)?;
                    if had_active_turn {
                        active.take();
                        metrics.dec_local_active_turns();
                    }
                    let mut state = status.write().await;
                    state.running = false;
                    state.active_turn = false;
                    break;
                }
            },
            event = running.state.event_rx.recv(), if event_rx_live => {
                if event.is_some() {
                    last_activity_at = Instant::now();
                }
                match note_turn_activity(&mut active, event) {
                Some(DriverEvent::SessionStarted { session_id }) => {
                    running.state.session_id.clone_from(&session_id);
                    status.write().await.session_id = session_id.clone();
                    if let Some(store) = session_store.as_ref() {
                        if !session_id.is_empty() {
                            let _ = store
                                .update_session_binding_identity(
                                    agent.id,
                                    &scope_key,
                                    Some(&session_id),
                                    None,
                                )
                                .await;
                        }
                    }
                }
                Some(DriverEvent::ThinkingDelta { text }) => {
                    if let Some(turn) = active.as_mut() {
                        let live_text = text.clone();
                        turn.entries.push(trajectory_entry(
                            "thinking",
                            serde_json::json!({"text": text}),
                        ));
                        emit_live_event(
                            &live_event_sink,
                            LiveEvent::new(
                                "thinking_delta",
                                Some(turn.channel_id),
                                Some(agent.id),
                                turn.source_message_id,
                                serde_json::json!({ "text": live_text }),
                            ),
                        )
                        .await;
                    }
                }
                Some(DriverEvent::TextDelta { text }) => {
                    if let Some(turn) = active.as_mut() {
                        turn.text.push_str(&text);
                        let live_text = text.clone();
                        turn.entries.push(trajectory_entry(
                            "text",
                            serde_json::json!({"text": text}),
                        ));
                        emit_live_event(
                            &live_event_sink,
                            LiveEvent::new(
                                "text_delta",
                                Some(turn.channel_id),
                                Some(agent.id),
                                turn.source_message_id,
                                serde_json::json!({ "text": live_text }),
                            ),
                        )
                        .await;
                    }
                }
                Some(DriverEvent::Error { message, .. }) => {
                    if let Some(turn) = active.as_mut() {
                        turn.last_error = Some(message.clone());
                        turn.entries.push(trajectory_entry(
                            "error",
                            serde_json::json!({"text": message.clone()}),
                        ));
                        emit_live_event(
                            &live_event_sink,
                            LiveEvent::new(
                                "turn_error",
                                Some(turn.channel_id),
                                Some(agent.id),
                                turn.source_message_id,
                                serde_json::json!({ "message": message }),
                            ),
                        )
                        .await;
                    }
                }
                Some(DriverEvent::ToolCall { id, name, input }) => {
                    let tool_name = name.clone();
                    if let Some(turn) = active.as_mut() {
                        let live_id = id.clone();
                        let live_name = name.clone();
                        turn.entries.push(tool_call_entry(id, name, input));
                        emit_live_event(
                            &live_event_sink,
                            LiveEvent::new(
                                "tool_started",
                                Some(turn.channel_id),
                                Some(agent.id),
                                turn.source_message_id,
                                serde_json::json!({
                                    "id": live_id,
                                    "name": live_name,
                                }),
                            ),
                        )
                        .await;
                    }
                    persist_history!(record_history(
                        &history_sink,
                        RuntimeHistoryEvent::Activity {
                            agent_id: agent.id,
                            session_id: running.state.session_id.clone(),
                            launch_id: running.state.launch_id.clone(),
                            activity: "working".to_owned(),
                            detail: Some(tool_name.clone()),
                            trajectory: vec![tool_name],
                            created_at: chrono::Utc::now(),
                        },
                    ));
                }
                Some(DriverEvent::ToolResult { id, output, error })
                | Some(DriverEvent::ToolDone {
                    id,
                    result: output,
                    error,
                }) => {
                    if let Some(turn) = active.as_mut() {
                        let live_id = id.clone();
                        let live_error = error.clone();
                        turn.entries.push(trajectory_entry(
                            "tool_result",
                            serde_json::json!({
                                "id": id,
                                "result": output,
                                "error": error,
                            }),
                        ));
                        emit_live_event(
                            &live_event_sink,
                            LiveEvent::new(
                                "tool_finished",
                                Some(turn.channel_id),
                                Some(agent.id),
                                turn.source_message_id,
                                serde_json::json!({
                                    "id": live_id,
                                    "error": live_error,
                                }),
                            ),
                        )
                        .await;
                    }
                    persist_history!(record_history(
                        &history_sink,
                        RuntimeHistoryEvent::Activity {
                            agent_id: agent.id,
                            session_id: running.state.session_id.clone(),
                            launch_id: running.state.launch_id.clone(),
                            activity: "working".to_owned(),
                            detail: Some("tool_result".to_owned()),
                            trajectory: vec!["tool_result".to_owned()],
                            created_at: chrono::Utc::now(),
                        },
                    ));
                }
                Some(DriverEvent::RateLimit {
                    limit_type,
                    status: limit_status,
                    resets_at,
                    overage_status,
                    ..
                }) => {
                    if rate_limit_is_limited(&limit_status, overage_status.as_deref()) {
                        persist_history!(record_history(
                            &history_sink,
                            RuntimeHistoryEvent::Activity {
                                agent_id: agent.id,
                                session_id: running.state.session_id.clone(),
                                launch_id: running.state.launch_id.clone(),
                                activity: "rate_limit".to_owned(),
                                detail: Some(format!(
                                    "type={limit_type} status={limit_status}"
                                )),
                                trajectory: Vec::new(),
                                created_at: chrono::Utc::now(),
                            },
                        ));
                        let provider = running.state.driver.name().trim().to_owned();
                        let reason = terminal_stop_reason(&provider);
                        let (expected_recovery_at_ms, expected_at) =
                            expected_recovery_time(resets_at);
                        {
                            let mut recovery = recovery.lock().await;
                            recovery.register_with_expected_recovery_at(
                                agent.id.to_string(),
                                &provider,
                                &reason,
                                expected_at,
                            );
                            metrics.set_recovery_tracked_agents(recovery.len());
                        }
                        status.write().await.recovery = Some(RuntimeRecoveryStatus {
                            provider,
                            reason,
                            expected_recovery_at_ms,
                        });
                        quota_recovery = Some(QuotaRecovery { expected_at });
                        if let Some(turn) = active.as_mut() {
                            turn.last_error = Some(format!(
                                "rate limited: type={limit_type} status={limit_status}"
                            ));
                            emit_live_event(
                                &live_event_sink,
                                LiveEvent::new(
                                    "rate_limited",
                                    Some(turn.channel_id),
                                    Some(agent.id),
                                    turn.source_message_id,
                                    serde_json::json!({
                                        "limitType": limit_type,
                                        "status": limit_status,
                                    }),
                                ),
                            )
                            .await;
                        }
                    }
                }
                Some(DriverEvent::TurnEnd {
                    status: turn_status,
                    input_tokens,
                    output_tokens,
                    cost_usd,
                    cache_creation_tokens,
                    cache_read_tokens,
                    context_window_tokens,
                    ..
                }) => {
                    let effective_input_tokens = running.state.driver.context_occupancy_tokens(
                        input_tokens,
                        cache_creation_tokens,
                        cache_read_tokens,
                    );
                    let context_pct = update_context_status(
                        &status,
                        &running,
                        effective_input_tokens,
                        context_window_tokens,
                    )
                    .await;
                    match &turn_status {
                        TurnStatus::Failed => metrics.inc_local_turn_failed(),
                        TurnStatus::Cancelled => metrics.inc_local_turn_cancelled(),
                        TurnStatus::Completed | TurnStatus::MaxSteps | TurnStatus::Unknown(_) => {
                            metrics.inc_local_turn_completed();
                        }
                    }
                    if let Some(turn) = active.as_mut() {
                        let ended_at = chrono::Utc::now();
                        let context_window = if context_window_tokens > 0 {
                            context_window_tokens
                        } else {
                            running
                                .state
                                .driver
                                .context_window_tokens()
                                .unwrap_or_default() as u64
                        };
                        totals.turn_count = totals.turn_count.saturating_add(1);
                        totals.input_tokens = totals
                            .input_tokens
                            .saturating_add(input_tokens.min(i64::MAX as u64) as i64);
                        totals.output_tokens = totals
                            .output_tokens
                            .saturating_add(output_tokens.min(i64::MAX as u64) as i64);
                        totals.cost_usd += cost_usd;
                        totals.context_window = totals
                            .context_window
                            .max(context_window.min(i64::MAX as u64) as i64);
                        running.state.turn_count = running.state.turn_count.saturating_add(1);
                        turn.entries.push(trajectory_entry(
                            "status",
                            serde_json::json!({"text": format!("{turn_status:?}")}),
                        ));
                        persist_history!(record_history(
                            &history_sink,
                            RuntimeHistoryEvent::TurnCompleted {
                                agent_id: agent.id,
                                channel_id: turn.channel_id,
                                source_message_id: turn.source_message_id,
                                session_id: running.state.session_id.clone(),
                                launch_id: running.state.launch_id.clone(),
                                turn_number: totals.turn_count,
                                started_at: turn.started_at,
                                ended_at,
                                input_tokens: input_tokens.min(i64::MAX as u64) as i64,
                                output_tokens: output_tokens.min(i64::MAX as u64) as i64,
                                cost_usd,
                                context_window: context_window.min(i64::MAX as u64) as i64,
                                entries: serde_json::Value::Array(turn.entries.clone()),
                            },
                        ));
                        persist_history!(record_history(
                            &history_sink,
                            RuntimeHistoryEvent::Activity {
                                agent_id: agent.id,
                                session_id: running.state.session_id.clone(),
                                launch_id: running.state.launch_id.clone(),
                                activity: "online".to_owned(),
                                detail: Some(format!("turn {}", totals.turn_count)),
                                trajectory: Vec::new(),
                                created_at: ended_at,
                            },
                        ));
                        emit_live_event(
                            &live_event_sink,
                            LiveEvent::new(
                                "turn_finished",
                                Some(turn.channel_id),
                                Some(agent.id),
                                turn.source_message_id,
                                serde_json::json!({
                                    "status": format!("{turn_status:?}"),
                                    "inputTokens": input_tokens,
                                    "outputTokens": output_tokens,
                                    "costUsd": cost_usd,
                                }),
                            ),
                        )
                        .await;
                        if let Some(store) = session_store.as_ref() {
                            let failed =
                                matches!(turn_status, TurnStatus::Failed | TurnStatus::Cancelled);
                            record_binding_turn_outcome(
                                store,
                                &agent,
                                &scope_key,
                                scope_tag.as_deref(),
                                &config_digest,
                                failed,
                                context_pct,
                            )
                            .await;
                        }
                        let mut turn = active.take().expect("active turn remains after persistence");
                        if let Some(reply) = turn.reply.take() {
                            let result = completed_turn_result(
                                turn_status,
                                turn.text,
                                turn.last_error,
                            );
                            let _ = reply.send(result);
                        }
                    }
                    metrics.dec_local_active_turns();
                    status.write().await.active_turn = false;
                    last_activity_at = Instant::now();
                    if let Some(quota) = quota_recovery.take() {
                        persist_history!(record_session_end(
                            &history_sink,
                            &agent,
                            &running,
                            &totals,
                            "rate_limit",
                        ));
                        running.stop(true).await.map_err(RuntimeError::Delivery)?;
                        {
                            let mut state = status.write().await;
                            state.running = false;
                            state.recovering = true;
                        }
                        match recover_from_quota(
                            RuntimeRestartContext {
                                registry: &registry,
                                config: &config,
                                agent: &agent,
                                metrics: &metrics,
                                knowledge_provider: knowledge_provider.as_ref(),
                                bridge_token_provider: bridge_token_provider.as_ref(),
                            },
                            &mut commands,
                            &recovery,
                            quota.expected_at,
                        ).await {
                            Some(restarted) => {
                                running = restarted;
                                totals = SessionTotals::default();
                                persist_history!(record_session_start(
                                    &history_sink,
                                    &agent,
                                    &running,
                                ));
                                *status.write().await =
                                    runtime_status_for_running(&agent, &running);
                                *started_at.write().await = Instant::now();
                                last_activity_at = Instant::now();
                                event_rx_live = true;
                                continue;
                            }
                            None => break,
                        }
                    }
                }
                Some(DriverEvent::Write { data }) => {
                    if let Err(error) = running.write_driver_request(&data).await {
                        if let Some(turn) = active.as_mut() {
                            turn.last_error = Some(error);
                        }
                    }
                }
                Some(DriverEvent::CompactStarted) => {
                    persist_history!(record_history(
                        &history_sink,
                        RuntimeHistoryEvent::Activity {
                            agent_id: agent.id,
                            session_id: running.state.session_id.clone(),
                            launch_id: running.state.launch_id.clone(),
                            activity: "compact_started".to_owned(),
                            detail: None,
                            trajectory: Vec::new(),
                            created_at: chrono::Utc::now(),
                        },
                    ));
                }
                Some(DriverEvent::CompactFinished) => {
                    persist_history!(record_history(
                        &history_sink,
                        RuntimeHistoryEvent::Activity {
                            agent_id: agent.id,
                            session_id: running.state.session_id.clone(),
                            launch_id: running.state.launch_id.clone(),
                            activity: "compact_finished".to_owned(),
                            detail: None,
                            trajectory: Vec::new(),
                            created_at: chrono::Utc::now(),
                        },
                    ));
                }
                Some(_) => {}
                None => {
                    if let Some(quota) = quota_recovery.take() {
                        if let Some(turn) = active.as_mut() {
                            metrics.inc_local_turn_failed();
                            metrics.dec_local_active_turns();
                            let error = turn.last_error.clone().unwrap_or_else(|| {
                                "runtime exited while rate limited".to_owned()
                            });
                            persist_history!(record_aborted_turn(
                                &history_sink,
                                &agent,
                                &running,
                                &mut totals,
                                turn,
                                &error,
                            ));
                            if let Some(store) = session_store.as_ref() {
                                record_binding_turn_outcome(
                                    store,
                                    &agent,
                                    &scope_key,
                                    scope_tag.as_deref(),
                                    &config_digest,
                                    true,
                                    None,
                                )
                                .await;
                            }
                            let mut turn =
                                active.take().expect("active turn remains after persistence");
                            if let Some(reply) = turn.reply.take() {
                                let _ = reply.send(Err(RuntimeError::Delivery(error)));
                            }
                        }
                        persist_history!(record_session_end(
                            &history_sink,
                            &agent,
                            &running,
                            &totals,
                            "rate_limit",
                        ));
                        {
                            let mut state = status.write().await;
                            state.running = false;
                            state.recovering = true;
                            state.active_turn = false;
                        }
                        match recover_from_quota(
                            RuntimeRestartContext {
                                registry: &registry,
                                config: &config,
                                agent: &agent,
                                metrics: &metrics,
                                knowledge_provider: knowledge_provider.as_ref(),
                                bridge_token_provider: bridge_token_provider.as_ref(),
                            },
                            &mut commands,
                            &recovery,
                            quota.expected_at,
                        ).await {
                            Some(restarted) => {
                                running = restarted;
                                totals = SessionTotals::default();
                                persist_history!(record_session_start(
                                    &history_sink,
                                    &agent,
                                    &running,
                                ));
                                *status.write().await =
                                    runtime_status_for_running(&agent, &running);
                                *started_at.write().await = Instant::now();
                                last_activity_at = Instant::now();
                                event_rx_live = true;
                                continue;
                            }
                            None => break,
                        }
                    }
                    if running.state.respawn_ctx.is_some() {
                        event_rx_live = false;
                        continue;
                    }
                    if let Some(turn) = active.as_mut() {
                        metrics.inc_local_turn_failed();
                        metrics.dec_local_active_turns();
                        let error = turn
                            .last_error
                            .clone()
                            .unwrap_or_else(|| "runtime exited before completing the turn".to_owned());
                        persist_history!(record_aborted_turn(
                            &history_sink,
                            &agent,
                            &running,
                            &mut totals,
                            turn,
                            &error,
                        ));
                        if let Some(store) = session_store.as_ref() {
                            record_binding_turn_outcome(
                                store,
                                &agent,
                                &scope_key,
                                scope_tag.as_deref(),
                                &config_digest,
                                true,
                                None,
                            )
                            .await;
                        }
                        let mut turn =
                            active.take().expect("active turn remains after persistence");
                        if let Some(reply) = turn.reply.take() {
                            let _ = reply.send(Err(RuntimeError::Delivery(error)));
                        }
                    }
                    {
                        let mut state = status.write().await;
                        state.running = false;
                        state.recovering = true;
                        state.active_turn = false;
                    }
                    persist_history!(record_session_end(
                        &history_sink,
                        &agent,
                        &running,
                        &totals,
                        "error",
                    ));
                    match restart_with_watchdog(
                        RuntimeRestartContext {
                            registry: &registry,
                            config: &config,
                            agent: &agent,
                            metrics: &metrics,
                            knowledge_provider: knowledge_provider.as_ref(),
                            bridge_token_provider: bridge_token_provider.as_ref(),
                        },
                        &mut commands,
                    ).await {
                        Some(restarted) => {
                            running = restarted;
                            totals = SessionTotals::default();
                            persist_history!(record_session_start(
                                &history_sink,
                                &agent,
                                &running,
                            ));
                            *status.write().await = runtime_status_for_running(&agent, &running);
                            *started_at.write().await = Instant::now();
                            last_activity_at = Instant::now();
                            event_rx_live = true;
                            continue;
                        }
                        None => break,
                    }
                }
            }
            },
            _ = tokio::time::sleep_until(deadline), if deadline_live => {
                metrics.inc_local_turn_timed_out();
                let mut limit = format!(
                    "no runtime activity for {}s",
                    turn_idle_timeout.as_secs()
                );
                if let Some(turn) = active.as_mut() {
                    if turn.deadline.is_some_and(|max| max <= Instant::now()) {
                        limit = format!("exceeded {}s", turn_max_duration.as_secs());
                    }
                    turn.deadline = None;
                }
                let cancel_error = running.turn_cancel().await.err();
                if let Some(error) = &cancel_error {
                    tracing::warn!(
                        agent_id = %running.id,
                        %error,
                        "failed to request cancellation for timed-out turn"
                    );
                }
                let reason = if cancel_error.is_some() {
                    format!("runtime turn timed out ({limit}) and cancellation failed")
                } else {
                    format!("runtime turn timed out ({limit})")
                };
                let reason = reason.as_str();
                if let Some(turn) = active.as_mut() {
                    persist_history!(record_aborted_turn(
                        &history_sink,
                        &agent,
                        &running,
                        &mut totals,
                        turn,
                        reason,
                    ));
                }
                if let Some(store) = session_store.as_ref() {
                    record_binding_turn_outcome(
                        store,
                        &agent,
                        &scope_key,
                        scope_tag.as_deref(),
                        &config_digest,
                        true,
                        None,
                    )
                    .await;
                    let _ = store
                        .retire_session_binding(agent.id, &scope_key, RotationReason::Tainted.as_str())
                        .await;
                }
                persist_history!(record_session_end(
                    &history_sink,
                    &agent,
                    &running,
                    &totals,
                    "timeout",
                ));
                running.stop(true).await.map_err(RuntimeError::Delivery)?;
                if let Some(mut turn) = active.take() {
                    if let Some(reply) = turn.reply.take() {
                        let _ = reply.send(Err(RuntimeError::Delivery(reason.to_owned())));
                    }
                    metrics.dec_local_active_turns();
                }
                let mut state = status.write().await;
                state.running = false;
                state.active_turn = false;
                break;
            }
        }
    }
    Ok(())
}

async fn update_context_status(
    status: &RwLock<RuntimeSessionStatus>,
    running: &AgentActor<cocli_agent::state::Running>,
    effective_input_tokens: u64,
    event_context_window_tokens: u64,
) -> Option<u8> {
    let context_window_tokens = if event_context_window_tokens > 0 {
        event_context_window_tokens
    } else {
        running
            .state
            .driver
            .context_window_tokens()
            .unwrap_or_default() as u64
    };
    let window_i32 = context_window_tokens.min(i32::MAX as u64) as i32;
    let mut state = status.write().await;
    let previous_tier = match state.tier.as_str() {
        "warn" => ContextPressureTier::Warn,
        "crit" => ContextPressureTier::Crit,
        _ => ContextPressureTier::Healthy,
    };
    let pressure = classify_context_pressure(
        effective_input_tokens,
        window_i32,
        previous_tier,
        default_backstop_pct(window_i32),
    );
    state.input_tokens = effective_input_tokens;
    state.context_window_tokens = context_window_tokens;
    state.context_util_pct = pressure.util_pct;
    pressure.tier.as_str().clone_into(&mut state.tier);
    state.fork_suggested = pressure.fork_suggested;
    if context_window_tokens > 0 && effective_input_tokens > 0 {
        Some((pressure.util_pct * 100.0).round().clamp(0.0, 100.0) as u8)
    } else {
        None
    }
}

fn scope_key_and_tag(agent: &Agent, options: &ReplyOptions) -> (String, Option<String>) {
    if !agent.is_worker {
        return ("chat".to_owned(), None);
    }
    let tag = options
        .scope_tag
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let scope_key = match tag.as_deref() {
        Some(source) => format!("work:{source}"),
        None => "work:default".to_owned(),
    };
    (scope_key, tag)
}

fn policy_for_agent(agent: &Agent, scope_tag: Option<&str>) -> SessionPolicy {
    if agent.is_worker {
        SessionPolicy::work_slot_default(scope_tag.is_some())
    } else {
        SessionPolicy::conversation_default()
    }
}

fn agent_config_digest(config: &LocalRuntimeConfig, agent: &Agent) -> String {
    let default_dir = config.workspace_root.join(agent.id.to_string());
    let working_dir = agent
        .work_dir
        .as_deref()
        .unwrap_or_else(|| default_dir.to_str().unwrap_or_default());
    RuntimeConfigDigest::compute(&RuntimeConfigFingerprintInput {
        runtime: &agent.runtime,
        model: agent.model.as_deref().unwrap_or_default(),
        working_dir,
        permission_mode: &agent.permission_mode,
        mcp_hash: "",
        prompt_fingerprint: agent.instructions.as_deref().unwrap_or_default(),
    })
    .into_inner()
}

fn build_health_snapshot(
    binding: Option<&AgentSessionBinding>,
    current_config_digest: &str,
    current_scope_tag: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> SessionHealthSnapshot {
    let now_ms = now.timestamp_millis().max(0) as u64;
    let Some(binding) = binding else {
        return SessionHealthSnapshot {
            current_config_digest: current_config_digest.to_owned(),
            host_matches: true,
            current_scope_tag: current_scope_tag.map(str::to_owned),
            now_ms,
            ..SessionHealthSnapshot::default()
        };
    };
    let cli_session_id = if binding.status == SessionBindingStatus::Retired {
        None
    } else {
        binding.cli_session_id.clone()
    };
    SessionHealthSnapshot {
        cli_session_id,
        config_digest: binding.config_digest.clone(),
        current_config_digest: current_config_digest.to_owned(),
        host_matches: true,
        last_scope_tag: binding.last_scope_tag.clone(),
        current_scope_tag: current_scope_tag.map(str::to_owned),
        turn_count: binding.turn_count,
        last_context_pct: binding.last_context_pct,
        consecutive_failures: binding.consecutive_failures,
        tainted: binding.tainted,
        created_at_ms: binding.created_at.timestamp_millis().max(0) as u64,
        last_active_at_ms: binding.last_active_at.timestamp_millis().max(0) as u64,
        now_ms,
    }
}

fn parse_rotation_reason(raw: &str) -> Option<RotationReason> {
    match raw.trim() {
        "scope_switched" => Some(RotationReason::ScopeSwitched),
        "explicit_fresh" => Some(RotationReason::ExplicitFresh),
        "context_pressure" => Some(RotationReason::ContextPressure),
        "turn_limit_reached" => Some(RotationReason::TurnLimitReached),
        "idle_expired" => Some(RotationReason::IdleExpired),
        "session_age_expired" => Some(RotationReason::SessionAgeExpired),
        "config_drift" => Some(RotationReason::ConfigDrift),
        "consecutive_failures" => Some(RotationReason::ConsecutiveFailures),
        "tainted" => Some(RotationReason::Tainted),
        "host_migrated" => Some(RotationReason::HostMigrated),
        "resume_rejected" => Some(RotationReason::ResumeRejected),
        "explicit_reset" => Some(RotationReason::ExplicitReset),
        _ => None,
    }
}

fn eligible_for_handoff(agent: &Agent, scope_tag: Option<&str>, reason: RotationReason) -> bool {
    if !agent.is_worker {
        return true;
    }
    scope_tag.is_some()
        && !matches!(
            reason,
            RotationReason::ExplicitFresh | RotationReason::ScopeSwitched
        )
}

fn is_resume_fallback_error(driver: Option<&dyn Driver>, message: &str) -> bool {
    if let Some(driver) = driver {
        match driver.classify_session_error(message) {
            Some(SessionErrorClass::InvalidOrExpiredSession) => return true,
            Some(
                SessionErrorClass::IncompatibleModelOrAgent | SessionErrorClass::RateLimitOrQuota,
            ) => return false,
            _ => {}
        }
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("runtime exited before emitting session_id")
        || lower.contains("runtime exited before completing the turn")
        || lower.contains("runtime turn ended: failed")
        || lower.contains("write pre-session initial prompt")
        || lower.contains("write initial prompt")
        || lower.contains("broken pipe")
        || lower.contains("session_id timeout")
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_owned();
    }
    let take = max_chars.saturating_sub(3);
    let mut out: String = trimmed.chars().take(take).collect();
    out.push_str("...");
    out
}

async fn record_binding_turn_outcome(
    store: &Store,
    agent: &Agent,
    scope_key: &str,
    scope_tag: Option<&str>,
    config_digest: &str,
    failed: bool,
    context_pct: Option<u8>,
) {
    let policy = policy_for_agent(agent, scope_tag);
    let binding = store.get_session_binding(agent.id, scope_key).await.ok().flatten();
    let mut snapshot =
        build_health_snapshot(binding.as_ref(), config_digest, scope_tag, chrono::Utc::now());
    snapshot.turn_count = snapshot.turn_count.saturating_add(1);
    let decision = evaluate_session_lifecycle(
        &snapshot,
        &policy,
        SessionLifecycleEvent::TurnFinished {
            failed,
            context_pct,
        },
    );
    let pending_reason = match decision {
        SessionLifecycleDecision::RotateFresh { reason } => Some(reason.as_str()),
        _ => None,
    };
    if let Err(error) = store
        .mark_session_binding_turn_outcome(
            agent.id,
            scope_key,
            failed,
            context_pct,
            pending_reason,
        )
        .await
    {
        tracing::warn!(agent_id = %agent.id, scope_key, %error, "failed to record session binding turn outcome");
    }
}

fn completed_turn_result(
    status: TurnStatus,
    text: String,
    last_error: Option<String>,
) -> Result<String, RuntimeError> {
    if matches!(status, TurnStatus::Failed | TurnStatus::Cancelled) {
        return Err(RuntimeError::Delivery(
            last_error.unwrap_or_else(|| format!("runtime turn ended: {status:?}")),
        ));
    }
    if text.trim().is_empty() {
        return Err(RuntimeError::Delivery(last_error.unwrap_or_else(|| {
            "runtime completed without a text reply".to_owned()
        })));
    }
    Ok(text)
}

fn inactive_session_status(agent: &Agent) -> RuntimeSessionStatus {
    RuntimeSessionStatus {
        agent_id: agent.id,
        session_id: String::new(),
        runtime: agent.runtime.clone(),
        model: agent.model.clone(),
        running: false,
        recovering: false,
        active_turn: false,
        supports_turn_cancel: false,
        supports_turn_steer: false,
        supports_thread_fork: false,
        input_tokens: 0,
        context_window_tokens: 0,
        context_util_pct: 0.0,
        tier: ContextPressureTier::Healthy.as_str().to_owned(),
        fork_suggested: false,
        session_age_seconds: 0,
        recovery: None,
    }
}

async fn wait_for_turn(
    running: &mut AgentActor<cocli_agent::state::Running>,
    timeout: Duration,
    collect_text: bool,
) -> Result<String, RuntimeError> {
    tokio::time::timeout(timeout, async {
        let mut text = String::new();
        let mut last_error = None;
        while let Some(event) = running.state.event_rx.recv().await {
            match event {
                DriverEvent::TextDelta { text: delta } if collect_text => text.push_str(&delta),
                DriverEvent::Error { message, .. } => last_error = Some(message),
                DriverEvent::TurnEnd { status, .. } => {
                    if matches!(status, TurnStatus::Failed | TurnStatus::Cancelled) {
                        return Err(RuntimeError::Delivery(
                            last_error.unwrap_or_else(|| format!("runtime turn ended: {status:?}")),
                        ));
                    }
                    if collect_text && text.trim().is_empty() {
                        return Err(RuntimeError::Delivery(last_error.unwrap_or_else(|| {
                            "runtime completed without a text reply".to_owned()
                        })));
                    }
                    return Ok(text);
                }
                DriverEvent::Write { data } => running
                    .write_driver_request(&data)
                    .await
                    .map_err(RuntimeError::Delivery)?,
                _ => {}
            }
        }
        Err(RuntimeError::Delivery(last_error.unwrap_or_else(|| {
            "runtime exited before completing the turn".to_owned()
        })))
    })
    .await
    .map_err(|_| RuntimeError::Delivery("runtime turn timed out".to_owned()))?
}

fn resolve_bridge(probe: &dyn RuntimeProbe) -> Result<PathBuf, RuntimeSetupError> {
    if let Some(binary) = probe.resolve_binary(Path::new("cocli-bridge")) {
        return Ok(binary);
    }
    let sibling = std::env::current_exe()
        .map_err(RuntimeSetupError::CurrentExecutable)?
        .with_file_name("cocli-bridge");
    Ok(sibling)
}

fn create_driver(name: &str, binary: PathBuf, bridge: PathBuf) -> Option<Arc<dyn Driver>> {
    match name {
        "chatrs" => Some(Arc::new(ChatrsDriver::new(binary, bridge))),
        "claude" => Some(Arc::new(ClaudeDriver::new(binary, bridge))),
        "cursor" => Some(Arc::new(CursorDriver::new(binary, bridge))),
        "codex" => Some(Arc::new(CodexDriver::new(binary, bridge))),
        "gemini" => Some(Arc::new(GeminiDriver::new(binary, bridge))),
        "grok" => Some(Arc::new(GrokDriver::new(binary))),
        "kimi" => Some(Arc::new(KimiDriver::new(binary, bridge))),
        "opencode" => Some(Arc::new(OpenCodeDriver::new(binary, bridge))),
        _ => None,
    }
}

fn runtime_info(entry: &RuntimeCatalogEntry) -> RuntimeInfo {
    RuntimeInfo {
        name: entry.name.clone(),
        installed: entry.installed && entry.unavailable_reason.is_none(),
        binary: entry
            .binary
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        version: entry.version.clone(),
        models: entry.models.iter().map(|model| model.id.clone()).collect(),
        capabilities: entry
            .capabilities
            .as_ref()
            .map(capability_names)
            .unwrap_or_default(),
        unavailable_reason: entry.unavailable_reason.clone(),
    }
}

fn capability_names(capabilities: &RuntimeCapabilities) -> Vec<String> {
    let mut names = vec![
        format!("delivery:{}", capabilities.busy_delivery_mode),
        format!("env:{}", capabilities.env_propagation),
        format!("skills:{}", capabilities.skill_compatibility),
    ];
    if capabilities.supports_work_dir {
        names.push("work_dir".to_owned());
    }
    if capabilities.supports_turn_cancel {
        names.push("turn_cancel".to_owned());
    }
    if capabilities.supports_turn_steer {
        names.push("turn_steer".to_owned());
    }
    if capabilities.supports_thread_fork {
        names.push("thread_fork".to_owned());
    }
    if capabilities.is_turn_exit {
        names.push("turn_exit".to_owned());
    }
    names
}

/// Errors raised while assembling the local runtime service.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeSetupError {
    /// The current executable path could not be inspected.
    #[error("failed to inspect the current executable while resolving cocli-bridge")]
    CurrentExecutable(#[source] std::io::Error),
}

#[cfg(test)]
// Fake drivers spawn `/bin/sh` scripts for process lifecycle coverage.
// Windows CI still builds the library; these integration paths are Unix-only.
#[cfg(unix)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;

    use cocli_driver_core::types::{
        BusyDeliveryMode, DriverAgentConfig, EnvPropagation, MessageMode, SkillCompatibility,
        SpawnConfig,
    };
    use cocli_driver_core::{DriverError, DriverEvent};
    use cocli_pidfile::TestPidDirGuard;
    use cocli_runtime_pool::{RuntimeModel, RuntimeSpec};
    use tempfile::tempdir;
    use tokio::process::Command;

    use super::*;

    fn encode_test_line(text: &str) -> String {
        text.replace('\n', "\\n")
    }

    struct FakeDriver;

    struct FailingHistorySink;

    struct BlockingSessionEndSink {
        release: Arc<tokio::sync::Notify>,
    }

    struct FailingTurnHistorySink;

    #[derive(Default)]
    struct RecordingLiveEventSink {
        events: tokio::sync::Mutex<Vec<LiveEvent>>,
    }

    #[async_trait]
    impl LiveEventSink for RecordingLiveEventSink {
        async fn emit(&self, event: LiveEvent) {
            self.events.lock().await.push(event);
        }
    }

    #[async_trait]
    impl RuntimeHistorySink for FailingHistorySink {
        async fn record(&self, _event: RuntimeHistoryEvent) -> Result<(), cocli_store::StoreError> {
            Err(cocli_store::StoreError::InvalidValue {
                kind: "history",
                value: "simulated failure".to_owned(),
            })
        }
    }

    #[async_trait]
    impl RuntimeHistorySink for BlockingSessionEndSink {
        async fn record(&self, event: RuntimeHistoryEvent) -> Result<(), cocli_store::StoreError> {
            if matches!(event, RuntimeHistoryEvent::SessionEnded { .. }) {
                self.release.notified().await;
            }
            Ok(())
        }
    }

    #[async_trait]
    impl RuntimeHistorySink for FailingTurnHistorySink {
        async fn record(&self, event: RuntimeHistoryEvent) -> Result<(), cocli_store::StoreError> {
            if matches!(event, RuntimeHistoryEvent::SessionStarted { .. }) {
                return Ok(());
            }
            Err(cocli_store::StoreError::InvalidValue {
                kind: "history",
                value: "simulated turn failure".to_owned(),
            })
        }
    }

    #[async_trait]
    impl Driver for FakeDriver {
        fn name(&self) -> &str {
            "fake"
        }

        fn mcp_tool_prefix(&self) -> &str {
            ""
        }

        fn busy_delivery_mode(&self) -> BusyDeliveryMode {
            BusyDeliveryMode::Direct
        }

        fn requires_initial_prompt(&self) -> bool {
            true
        }

        fn env_propagation(&self) -> EnvPropagation {
            EnvPropagation::Inherit
        }

        fn skill_compatibility(&self) -> SkillCompatibility {
            SkillCompatibility::Supported
        }

        fn prepare_workspace(
            &self,
            _work_dir: &Path,
            _config: &DriverAgentConfig,
            _agent_id: &str,
            _system_prompt: &str,
        ) -> Result<(), DriverError> {
            Ok(())
        }

        fn spawn(&self, _cfg: &SpawnConfig) -> Result<tokio::process::Child, DriverError> {
            Command::new("/bin/sh")
                .arg("-c")
                .arg(
                    "printf 'session\\n'; while IFS= read -r line; do printf 'text:%s\\n' \"$line\"; printf 'turn\\n'; done",
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(DriverError::Io)
        }

        fn parse_event(&self, line: &str) -> Vec<DriverEvent> {
            if line == "session" {
                vec![DriverEvent::SessionStarted {
                    session_id: "session-1".to_owned(),
                }]
            } else if let Some(text) = line.strip_prefix("text:") {
                vec![DriverEvent::TextDelta {
                    text: text.to_owned(),
                }]
            } else if line == "turn" {
                vec![DriverEvent::TurnEnd {
                    status: TurnStatus::Completed,
                    input_tokens: 1,
                    output_tokens: 1,
                    cost_usd: 0.0,
                    cache_creation_tokens: 0,
                    cache_read_tokens: 0,
                    context_window_tokens: 1024,
                }]
            } else {
                vec![DriverEvent::Unknown]
            }
        }

        fn encode_stdin_message(
            &self,
            text: &str,
            _session_id: Option<&str>,
            _mode: MessageMode,
        ) -> Option<String> {
            Some(encode_test_line(text))
        }

        fn supports_turn_cancel(&self) -> bool {
            true
        }

        fn skill_search_paths(&self, _workspace: &Path) -> Vec<PathBuf> {
            Vec::new()
        }
    }

    /// Fake runtime whose turns follow a marker in the message: `__SLOW__`
    /// reports for 1.2s before finishing, `__HANG__` never reports, and
    /// `__FOREVER__` reports without ever finishing.
    struct ScriptedDriver;

    #[async_trait]
    impl Driver for ScriptedDriver {
        fn name(&self) -> &str {
            "scripted"
        }

        fn mcp_tool_prefix(&self) -> &str {
            ""
        }

        fn busy_delivery_mode(&self) -> BusyDeliveryMode {
            BusyDeliveryMode::Direct
        }

        fn requires_initial_prompt(&self) -> bool {
            true
        }

        fn env_propagation(&self) -> EnvPropagation {
            EnvPropagation::Inherit
        }

        fn skill_compatibility(&self) -> SkillCompatibility {
            SkillCompatibility::Supported
        }

        fn prepare_workspace(
            &self,
            _work_dir: &Path,
            _config: &DriverAgentConfig,
            _agent_id: &str,
            _system_prompt: &str,
        ) -> Result<(), DriverError> {
            Ok(())
        }

        fn spawn(&self, _cfg: &SpawnConfig) -> Result<tokio::process::Child, DriverError> {
            Command::new("/bin/sh")
                .arg("-c")
                .arg(
                    r#"printf 'session\n'
while IFS= read -r line; do
  case "$line" in
    *__HANG__*) ;;
    *__FOREVER__*) while :; do printf 'text:tick\n'; sleep 0.1; done ;;
    *__SLOW__*) i=0; while [ "$i" -lt 12 ]; do printf 'text:tick\n'; sleep 0.1; i=$((i+1)); done
      printf 'text:%s\n' "$line"; printf 'turn\n' ;;
    *) printf 'text:%s\n' "$line"; printf 'turn\n' ;;
  esac
done"#,
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(DriverError::Io)
        }

        fn parse_event(&self, line: &str) -> Vec<DriverEvent> {
            FakeDriver.parse_event(line)
        }

        fn encode_stdin_message(
            &self,
            text: &str,
            _session_id: Option<&str>,
            _mode: MessageMode,
        ) -> Option<String> {
            Some(encode_test_line(text))
        }

        fn supports_turn_cancel(&self) -> bool {
            true
        }

        fn skill_search_paths(&self, _workspace: &Path) -> Vec<PathBuf> {
            Vec::new()
        }
    }

    fn scripted_service(
        temp: &tempfile::TempDir,
        turn_idle_timeout: Duration,
        turn_max_duration: Duration,
    ) -> LocalRuntimeService {
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(ScriptedDriver));
        let catalog = registry.discover(
            &[RuntimeSpec::new("scripted", "/bin/sh")
                .with_models(vec![RuntimeModel::new("test-model", "Test Model")])],
            &SystemRuntimeProbe::with_path(None),
        );
        LocalRuntimeService::from_catalog(
            registry,
            catalog,
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(5),
                turn_idle_timeout,
                turn_max_duration,
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        )
    }

    struct PromptCaptureDriver {
        prompts: Arc<StdMutex<Vec<String>>>,
    }

    #[async_trait]
    impl Driver for PromptCaptureDriver {
        fn name(&self) -> &str {
            "prompt-capture"
        }

        fn mcp_tool_prefix(&self) -> &str {
            ""
        }

        fn busy_delivery_mode(&self) -> BusyDeliveryMode {
            BusyDeliveryMode::Direct
        }

        fn requires_initial_prompt(&self) -> bool {
            true
        }

        fn env_propagation(&self) -> EnvPropagation {
            EnvPropagation::Inherit
        }

        fn skill_compatibility(&self) -> SkillCompatibility {
            SkillCompatibility::Supported
        }

        fn prepare_workspace(
            &self,
            _work_dir: &Path,
            _config: &DriverAgentConfig,
            _agent_id: &str,
            system_prompt: &str,
        ) -> Result<(), DriverError> {
            self.prompts
                .lock()
                .expect("prompt capture mutex")
                .push(system_prompt.to_owned());
            Ok(())
        }

        fn spawn(&self, _cfg: &SpawnConfig) -> Result<tokio::process::Child, DriverError> {
            Command::new("/bin/sh")
                .arg("-c")
                .arg(
                    "printf 'session\\n'; while IFS= read -r line; do printf 'text:%s\\n' \"$line\"; printf 'turn\\n'; done",
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(DriverError::Io)
        }

        fn parse_event(&self, line: &str) -> Vec<DriverEvent> {
            FakeDriver.parse_event(line)
        }

        fn encode_stdin_message(
            &self,
            text: &str,
            _session_id: Option<&str>,
            _mode: MessageMode,
        ) -> Option<String> {
            Some(encode_test_line(text))
        }

        fn supports_turn_cancel(&self) -> bool {
            true
        }

        fn skill_search_paths(&self, _workspace: &Path) -> Vec<PathBuf> {
            Vec::new()
        }
    }

    struct BootstrapWriteDriver;

    #[async_trait]
    impl Driver for BootstrapWriteDriver {
        fn name(&self) -> &str {
            "bootstrap-write"
        }

        fn mcp_tool_prefix(&self) -> &str {
            ""
        }

        fn busy_delivery_mode(&self) -> BusyDeliveryMode {
            BusyDeliveryMode::Direct
        }

        fn env_propagation(&self) -> EnvPropagation {
            EnvPropagation::Inherit
        }

        fn skill_compatibility(&self) -> SkillCompatibility {
            SkillCompatibility::Supported
        }

        fn prepare_workspace(
            &self,
            _work_dir: &Path,
            _config: &DriverAgentConfig,
            _agent_id: &str,
            _system_prompt: &str,
        ) -> Result<(), DriverError> {
            Ok(())
        }

        fn spawn(&self, _cfg: &SpawnConfig) -> Result<tokio::process::Child, DriverError> {
            Command::new("/bin/sh")
                .arg("-c")
                .arg(
                    "printf 'session\\n'; while IFS= read -r line; do printf 'text:%s\\n' \"$line\"; printf 'turn\\n'; done",
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(DriverError::Io)
        }

        fn parse_event(&self, line: &str) -> Vec<DriverEvent> {
            if line == "session" {
                vec![
                    DriverEvent::SessionStarted {
                        session_id: "session-2".to_owned(),
                    },
                    DriverEvent::Write {
                        data: "bootstrap".to_owned(),
                    },
                ]
            } else {
                FakeDriver.parse_event(line)
            }
        }

        fn encode_stdin_message(
            &self,
            text: &str,
            _session_id: Option<&str>,
            _mode: MessageMode,
        ) -> Option<String> {
            Some(encode_test_line(text))
        }

        fn supports_turn_cancel(&self) -> bool {
            true
        }

        fn skill_search_paths(&self, _workspace: &Path) -> Vec<PathBuf> {
            Vec::new()
        }
    }

    struct ControllableDriver {
        spawn_count: Arc<AtomicUsize>,
        fork_count: Arc<AtomicUsize>,
        steers: Arc<StdMutex<Vec<String>>>,
        native_fork: bool,
    }

    #[async_trait]
    impl Driver for ControllableDriver {
        fn name(&self) -> &str {
            "controllable"
        }

        fn mcp_tool_prefix(&self) -> &str {
            ""
        }

        fn busy_delivery_mode(&self) -> BusyDeliveryMode {
            BusyDeliveryMode::Direct
        }

        fn requires_initial_prompt(&self) -> bool {
            true
        }

        fn env_propagation(&self) -> EnvPropagation {
            EnvPropagation::Inherit
        }

        fn skill_compatibility(&self) -> SkillCompatibility {
            SkillCompatibility::Supported
        }

        fn context_window_tokens(&self) -> Option<u32> {
            Some(1_000)
        }

        fn prepare_workspace(
            &self,
            _work_dir: &Path,
            _config: &DriverAgentConfig,
            _agent_id: &str,
            _system_prompt: &str,
        ) -> Result<(), DriverError> {
            Ok(())
        }

        fn spawn(&self, _cfg: &SpawnConfig) -> Result<tokio::process::Child, DriverError> {
            self.spawn_count.fetch_add(1, Ordering::Relaxed);
            Command::new("/bin/sh")
                .arg("-c")
                .arg(
                    "printf 'session\\n'; n=0; while IFS= read -r line; do n=$((n+1)); printf 'text:%s\\n' \"$line\"; if [ \"$n\" -gt 1 ]; then sleep 0.15; fi; printf 'turn\\n'; done",
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(DriverError::Io)
        }

        fn parse_event(&self, line: &str) -> Vec<DriverEvent> {
            if line == "session" {
                vec![DriverEvent::SessionStarted {
                    session_id: "session-control".to_owned(),
                }]
            } else if let Some(text) = line.strip_prefix("text:") {
                vec![DriverEvent::TextDelta {
                    text: text.to_owned(),
                }]
            } else if line == "turn" {
                vec![DriverEvent::TurnEnd {
                    status: TurnStatus::Completed,
                    input_tokens: 800,
                    output_tokens: 20,
                    cost_usd: 0.0,
                    cache_creation_tokens: 0,
                    cache_read_tokens: 0,
                    context_window_tokens: 1_000,
                }]
            } else {
                vec![DriverEvent::Unknown]
            }
        }

        fn encode_stdin_message(
            &self,
            text: &str,
            _session_id: Option<&str>,
            _mode: MessageMode,
        ) -> Option<String> {
            Some(encode_test_line(text))
        }

        fn supports_turn_cancel(&self) -> bool {
            true
        }

        fn supports_turn_steer(&self) -> bool {
            true
        }

        fn supports_thread_fork(&self) -> bool {
            self.native_fork
        }

        async fn turn_steer(&self, input: &str) -> Result<(), DriverError> {
            self.steers
                .lock()
                .expect("steer lock")
                .push(input.to_owned());
            Ok(())
        }

        async fn fork_thread(&self, _thread_id: &str) -> Result<String, DriverError> {
            let fork = self.fork_count.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(format!("session-forked-{fork}"))
        }

        fn skill_search_paths(&self, _workspace: &Path) -> Vec<PathBuf> {
            Vec::new()
        }
    }

    struct TurnExitDriver {
        spawn_count: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Driver for TurnExitDriver {
        fn name(&self) -> &str {
            "turn-exit"
        }

        fn mcp_tool_prefix(&self) -> &str {
            ""
        }

        fn busy_delivery_mode(&self) -> BusyDeliveryMode {
            BusyDeliveryMode::None
        }

        fn requires_initial_prompt(&self) -> bool {
            true
        }

        fn env_propagation(&self) -> EnvPropagation {
            EnvPropagation::Inherit
        }

        fn skill_compatibility(&self) -> SkillCompatibility {
            SkillCompatibility::Supported
        }

        fn prepare_workspace(
            &self,
            _work_dir: &Path,
            _config: &DriverAgentConfig,
            _agent_id: &str,
            _system_prompt: &str,
        ) -> Result<(), DriverError> {
            Ok(())
        }

        fn spawn(&self, cfg: &SpawnConfig) -> Result<tokio::process::Child, DriverError> {
            self.spawn_count.fetch_add(1, Ordering::Relaxed);
            Command::new("/bin/sh")
                .arg("-c")
                .arg("printf 'session\\ntext:%s\\nturn\\n' \"$1\"")
                .arg("turn-exit")
                .arg(encode_test_line(cfg.initial_prompt))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(DriverError::Io)
        }

        fn parse_event(&self, line: &str) -> Vec<DriverEvent> {
            if line == "session" {
                vec![DriverEvent::SessionStarted {
                    session_id: "session-turn-exit".to_owned(),
                }]
            } else if let Some(text) = line.strip_prefix("text:") {
                vec![DriverEvent::TextDelta {
                    text: text.to_owned(),
                }]
            } else if line == "turn" {
                vec![DriverEvent::TurnEnd {
                    status: TurnStatus::Completed,
                    input_tokens: 10,
                    output_tokens: 2,
                    cost_usd: 0.0,
                    cache_creation_tokens: 0,
                    cache_read_tokens: 0,
                    context_window_tokens: 1_000,
                }]
            } else {
                Vec::new()
            }
        }

        fn encode_stdin_message(
            &self,
            _text: &str,
            _session_id: Option<&str>,
            _mode: MessageMode,
        ) -> Option<String> {
            None
        }

        fn supports_turn_cancel(&self) -> bool {
            true
        }

        fn is_turn_exit(&self) -> bool {
            true
        }

        fn skill_search_paths(&self, _workspace: &Path) -> Vec<PathBuf> {
            Vec::new()
        }
    }

    struct CrashOnceDriver {
        spawn_count: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Driver for CrashOnceDriver {
        fn name(&self) -> &str {
            "crash-once"
        }

        fn mcp_tool_prefix(&self) -> &str {
            ""
        }

        fn busy_delivery_mode(&self) -> BusyDeliveryMode {
            BusyDeliveryMode::Direct
        }

        fn requires_initial_prompt(&self) -> bool {
            true
        }

        fn env_propagation(&self) -> EnvPropagation {
            EnvPropagation::Inherit
        }

        fn skill_compatibility(&self) -> SkillCompatibility {
            SkillCompatibility::Supported
        }

        fn prepare_workspace(
            &self,
            _work_dir: &Path,
            _config: &DriverAgentConfig,
            _agent_id: &str,
            _system_prompt: &str,
        ) -> Result<(), DriverError> {
            Ok(())
        }

        fn spawn(&self, _cfg: &SpawnConfig) -> Result<tokio::process::Child, DriverError> {
            let spawn = self.spawn_count.fetch_add(1, Ordering::Relaxed) + 1;
            let script = if spawn == 1 {
                "printf 'session\\n'; n=0; while IFS= read -r line; do n=$((n+1)); if [ \"$n\" -eq 1 ]; then printf 'text:%s\\nturn\\n' \"$line\"; else exit 1; fi; done"
            } else {
                "printf 'session\\n'; while IFS= read -r line; do printf 'text:%s\\nturn\\n' \"$line\"; done"
            };
            Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(DriverError::Io)
        }

        fn parse_event(&self, line: &str) -> Vec<DriverEvent> {
            if line == "session" {
                vec![DriverEvent::SessionStarted {
                    session_id: "session-crash-once".to_owned(),
                }]
            } else if let Some(text) = line.strip_prefix("text:") {
                vec![DriverEvent::TextDelta {
                    text: text.to_owned(),
                }]
            } else if line == "turn" {
                vec![DriverEvent::TurnEnd {
                    status: TurnStatus::Completed,
                    input_tokens: 10,
                    output_tokens: 2,
                    cost_usd: 0.0,
                    cache_creation_tokens: 0,
                    cache_read_tokens: 0,
                    context_window_tokens: 1_000,
                }]
            } else {
                Vec::new()
            }
        }

        fn encode_stdin_message(
            &self,
            text: &str,
            _session_id: Option<&str>,
            _mode: MessageMode,
        ) -> Option<String> {
            Some(encode_test_line(text))
        }

        fn supports_turn_cancel(&self) -> bool {
            true
        }

        fn skill_search_paths(&self, _workspace: &Path) -> Vec<PathBuf> {
            Vec::new()
        }
    }

    struct QuotaOnceDriver {
        spawn_count: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Driver for QuotaOnceDriver {
        fn name(&self) -> &str {
            "quota-once"
        }

        fn mcp_tool_prefix(&self) -> &str {
            ""
        }

        fn busy_delivery_mode(&self) -> BusyDeliveryMode {
            BusyDeliveryMode::Direct
        }

        fn requires_initial_prompt(&self) -> bool {
            true
        }

        fn env_propagation(&self) -> EnvPropagation {
            EnvPropagation::Inherit
        }

        fn skill_compatibility(&self) -> SkillCompatibility {
            SkillCompatibility::Supported
        }

        fn prepare_workspace(
            &self,
            _work_dir: &Path,
            _config: &DriverAgentConfig,
            _agent_id: &str,
            _system_prompt: &str,
        ) -> Result<(), DriverError> {
            Ok(())
        }

        fn spawn(&self, _cfg: &SpawnConfig) -> Result<tokio::process::Child, DriverError> {
            let spawn = self.spawn_count.fetch_add(1, Ordering::Relaxed) + 1;
            let script = if spawn == 1 {
                "printf 'session\\n'; n=0; while IFS= read -r line; do n=$((n+1)); if [ \"$n\" -eq 1 ]; then printf 'text:%s\\nturn\\n' \"$line\"; else printf 'rate\\nturn-failed\\n'; while IFS= read -r _; do :; done; fi; done"
            } else {
                "printf 'session\\n'; while IFS= read -r line; do printf 'text:%s\\nturn\\n' \"$line\"; done"
            };
            Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(DriverError::Io)
        }

        fn parse_event(&self, line: &str) -> Vec<DriverEvent> {
            if line == "session" {
                vec![DriverEvent::SessionStarted {
                    session_id: "session-quota-once".to_owned(),
                }]
            } else if let Some(text) = line.strip_prefix("text:") {
                vec![DriverEvent::TextDelta {
                    text: text.to_owned(),
                }]
            } else if line == "rate" {
                vec![DriverEvent::RateLimit {
                    limit_type: "requests".to_owned(),
                    status: "limited".to_owned(),
                    resets_at: chrono::Utc::now().timestamp(),
                    overage_status: None,
                    overage_resets: None,
                    is_using_overage: false,
                }]
            } else if line == "turn-failed" {
                vec![DriverEvent::TurnEnd {
                    status: TurnStatus::Failed,
                    input_tokens: 10,
                    output_tokens: 0,
                    cost_usd: 0.0,
                    cache_creation_tokens: 0,
                    cache_read_tokens: 0,
                    context_window_tokens: 1_000,
                }]
            } else if line == "turn" {
                vec![DriverEvent::TurnEnd {
                    status: TurnStatus::Completed,
                    input_tokens: 10,
                    output_tokens: 2,
                    cost_usd: 0.0,
                    cache_creation_tokens: 0,
                    cache_read_tokens: 0,
                    context_window_tokens: 1_000,
                }]
            } else {
                Vec::new()
            }
        }

        fn encode_stdin_message(
            &self,
            text: &str,
            _session_id: Option<&str>,
            _mode: MessageMode,
        ) -> Option<String> {
            Some(encode_test_line(text))
        }

        fn supports_turn_cancel(&self) -> bool {
            true
        }

        fn skill_search_paths(&self, _workspace: &Path) -> Vec<PathBuf> {
            Vec::new()
        }
    }

    fn test_agent(runtime: &str) -> Agent {
        Agent {
            id: Uuid::new_v4(),
            channel_id: Uuid::new_v4(),
            name: "builder".to_owned(),
            description: None,
            instructions: None,
            runtime: runtime.to_owned(),
            model: Some("test-model".to_owned()),
            work_dir: None,
            permission_mode: "accept_edits".to_owned(),
            is_worker: false,
            owner_agent_id: None,
            status: cocli_store::AgentStatus::Running,
            lifecycle_status: cocli_store::AgentLifecycleStatus::Active,
            created_by_agent_id: None,
            created_by_channel_id: None,
            created_at: chrono::Utc::now(),
        }
    }

    fn test_message(agent: &Agent, seq: i64, content: &str) -> Message {
        Message {
            id: Uuid::new_v4(),
            channel_id: agent.channel_id,
            seq,
            agent_id: None,
            role: cocli_store::MessageRole::User,
            content: content.to_owned(),
            created_at: chrono::Utc::now(),
        }
    }

    #[tokio::test]
    async fn reporting_turn_outlives_the_idle_limit() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let service = scripted_service(&temp, Duration::from_millis(400), Duration::from_secs(10));
        let agent = test_agent("scripted");
        service.start(&agent).await.expect("runtime starts");

        let started = Instant::now();
        let reply = service
            .reply(&agent, &test_message(&agent, 1, "__SLOW__ ship it"))
            .await
            .expect("a turn that keeps reporting completes");

        assert!(reply.contains("ship it"));
        assert!(started.elapsed() >= Duration::from_millis(1200));
    }

    #[tokio::test]
    async fn silent_turn_times_out_at_the_idle_limit() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let service = scripted_service(&temp, Duration::from_millis(300), Duration::from_secs(10));
        let agent = test_agent("scripted");
        service.start(&agent).await.expect("runtime starts");

        let started = Instant::now();
        let error = service
            .reply(&agent, &test_message(&agent, 1, "__HANG__"))
            .await
            .expect_err("a silent turn times out");

        assert!(error.to_string().contains("no runtime activity"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn reporting_turn_still_stops_at_the_max_duration() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let service = scripted_service(
            &temp,
            Duration::from_millis(400),
            Duration::from_millis(900),
        );
        let agent = test_agent("scripted");
        service.start(&agent).await.expect("runtime starts");

        let error = service
            .reply(&agent, &test_message(&agent, 1, "__FOREVER__"))
            .await
            .expect_err("an endless turn hits the ceiling");

        assert!(error.to_string().contains("exceeded"), "{error}");
    }

    #[tokio::test]
    async fn reply_tracked_signals_acceptance_before_the_turn_finishes() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let service = scripted_service(&temp, Duration::from_secs(5), Duration::from_secs(10));
        let agent = test_agent("scripted");
        let message = test_message(&agent, 1, "__SLOW__ tracked");
        let (accepted_tx, mut accepted_rx) = oneshot::channel();
        let mut reply = service.reply_tracked(&agent, &message, accepted_tx);

        let accepted = tokio::select! {
            accepted = &mut accepted_rx => accepted,
            _ = &mut reply => panic!("turn finished before acceptance was signalled"),
        };

        assert!(accepted.is_ok());
        assert!(reply.await.expect("turn completes").contains("tracked"));
    }

    #[tokio::test]
    async fn completes_a_reply_through_agent_actor() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(FakeDriver));
        let catalog = registry.discover(
            &[RuntimeSpec::new("fake", "/bin/sh")
                .with_models(vec![RuntimeModel::new("test-model", "Test Model")])],
            &SystemRuntimeProbe::with_path(None),
        );
        let service = LocalRuntimeService::from_catalog(
            registry,
            catalog,
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        let live_events = Arc::new(RecordingLiveEventSink::default());
        service.set_live_event_sink(live_events.clone());
        let agent = Agent {
            id: Uuid::new_v4(),
            channel_id: Uuid::new_v4(),
            name: "builder".to_owned(),
            description: None,
            instructions: None,
            runtime: "fake".to_owned(),
            model: Some("test-model".to_owned()),
            work_dir: None,
            permission_mode: "accept_edits".to_owned(),
            is_worker: false,
            owner_agent_id: None,
            status: cocli_store::AgentStatus::Running,
            lifecycle_status: cocli_store::AgentLifecycleStatus::Active,
            created_by_agent_id: None,
            created_by_channel_id: None,
            created_at: chrono::Utc::now(),
        };
        let message = Message {
            id: Uuid::new_v4(),
            channel_id: agent.channel_id,
            seq: 1,
            agent_id: None,
            role: cocli_store::MessageRole::User,
            content: "ship it".to_owned(),
            created_at: chrono::Utc::now(),
        };

        let reply = service
            .reply(&agent, &message)
            .await
            .expect("runtime reply");

        assert!(reply.contains("ship it"));
        assert_eq!(service.list().await[0].models, vec!["test-model"]);
        let event_kinds = live_events
            .events
            .lock()
            .await
            .iter()
            .map(|event| event.kind.clone())
            .collect::<Vec<_>>();
        assert!(event_kinds.iter().any(|kind| kind == "turn_started"));
        assert!(event_kinds.iter().any(|kind| kind == "text_delta"));
        assert!(event_kinds.iter().any(|kind| kind == "turn_finished"));
    }

    #[tokio::test]
    async fn materializes_sqlite_memory_and_refreshes_live_runtime_mirror() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let store = cocli_store::Store::in_memory()
            .await
            .expect("store should open");
        let channel = store
            .create_channel("knowledge")
            .await
            .expect("channel should persist");
        let agent = store
            .create_agent(
                channel.id,
                "builder",
                "prompt-capture",
                Some("test-model"),
                cocli_store::AgentStatus::Running,
            )
            .await
            .expect("agent should persist");
        store
            .write_memory_topic(
                cocli_store::MemoryNamespace::Agent(agent.id),
                "project",
                "alpha",
                "Alpha decisions",
                "Keep the local platform SQLite-first.",
                Some("test"),
                None,
            )
            .await
            .expect("agent memory should persist");
        store
            .write_memory_topic(
                cocli_store::MemoryNamespace::Channel(channel.id),
                "feedback",
                "beta",
                "Shared feedback",
                "Keep all agents aligned.",
                Some("test"),
                None,
            )
            .await
            .expect("channel memory should persist");

        let prompts = Arc::new(StdMutex::new(Vec::new()));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(PromptCaptureDriver {
            prompts: Arc::clone(&prompts),
        }));
        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        service.set_knowledge_provider(Arc::new(cocli_api::SqliteRuntimeKnowledgeProvider::new(
            store.clone(),
        )));

        service.start(&agent).await.expect("runtime should start");

        let workspace = temp.path().join("workspaces").join(agent.id.to_string());
        let agent_topic = workspace.join("memory/project_alpha.md");
        let channel_topic = workspace
            .join("memory/channels")
            .join(channel.id.to_string())
            .join("feedback_beta.md");
        assert!(tokio::fs::read_to_string(&agent_topic)
            .await
            .expect("agent mirror")
            .contains("SQLite-first"));
        assert!(tokio::fs::read_to_string(&channel_topic)
            .await
            .expect("channel mirror")
            .contains("all agents aligned"));

        let prompt = prompts
            .lock()
            .expect("prompt capture mutex")
            .last()
            .cloned()
            .expect("captured system prompt");
        assert!(prompt.contains("Alpha decisions"));
        assert!(prompt.contains("Shared feedback"));
        assert!(prompt.contains("memory/channels/<channel-id>"));
        assert!(prompt.contains(&channel.id.to_string()));

        store
            .write_memory_topic(
                cocli_store::MemoryNamespace::Agent(agent.id),
                "reference",
                "gamma",
                "Gamma reference",
                "Refresh this before the next live turn.",
                Some("test"),
                None,
            )
            .await
            .expect("new memory should persist");
        let message = test_message(&agent, 1, "refresh memory");
        service
            .reply(&agent, &message)
            .await
            .expect("live runtime reply");
        assert!(
            tokio::fs::read_to_string(workspace.join("memory/reference_gamma.md"))
                .await
                .expect("refreshed mirror")
                .contains("next live turn")
        );
        service.stop(agent.id).await.expect("runtime should stop");
    }

    #[tokio::test]
    async fn memory_manifest_removes_only_previously_managed_files() {
        let temp = tempdir().expect("temp directory");
        let agent = test_agent("fake");
        let config = LocalRuntimeConfig {
            workspace_root: temp.path().join("workspaces"),
            server_url: "http://127.0.0.1:8090".to_owned(),
            auth_token: String::new(),
            turn_timeout: Duration::from_secs(2),
            turn_idle_timeout: Duration::from_secs(2),
            turn_max_duration: Duration::from_secs(2),
            idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
            watchdog_backoff: [Duration::from_millis(1); 5],
            recovery_backoff: [Duration::from_millis(1); 5],
        };
        let first = RuntimeKnowledgeSnapshot {
            files: vec![cocli_api::RuntimeKnowledgeFile {
                relative_path: "memory/project_alpha.md".to_owned(),
                content: "managed".to_owned(),
            }],
            agent_index: String::new(),
            channel_index: String::new(),
        };
        materialize_runtime_knowledge(&config, &agent, &first)
            .await
            .expect("first materialization");
        let workspace = config.workspace_root.join(agent.id.to_string());
        tokio::fs::write(workspace.join("memory/manual.md"), "user-owned")
            .await
            .expect("manual file");

        materialize_runtime_knowledge(&config, &agent, &RuntimeKnowledgeSnapshot::default())
            .await
            .expect("second materialization");

        assert!(!workspace.join("memory/project_alpha.md").exists());
        assert_eq!(
            tokio::fs::read_to_string(workspace.join("memory/manual.md"))
                .await
                .expect("manual file should remain"),
            "user-owned"
        );
    }

    #[tokio::test]
    async fn runtime_actor_persists_session_turn_and_activity_history() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let store = cocli_store::Store::in_memory()
            .await
            .expect("store should open");
        let channel = store
            .create_channel("history")
            .await
            .expect("channel should persist");
        let agent = store
            .create_agent(
                channel.id,
                "builder",
                "fake",
                Some("test-model"),
                cocli_store::AgentStatus::Running,
            )
            .await
            .expect("agent should persist");
        let message = store
            .append_message(
                channel.id,
                None,
                cocli_store::MessageRole::User,
                "record this",
            )
            .await
            .expect("message should persist");

        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(FakeDriver));
        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        service.set_history_sink(Arc::new(cocli_api::SqliteRuntimeHistorySink::new(
            store.clone(),
        )));

        let reply = service
            .reply(&agent, &message)
            .await
            .expect("runtime reply");
        assert!(reply.contains("record this"));
        service.stop(agent.id).await.expect("runtime should stop");

        let sessions = store
            .list_agent_sessions(agent.id, 20, Some("chat"))
            .await
            .expect("sessions should list");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].end_reason.as_deref(), Some("manual_stop"));
        assert_eq!(sessions[0].turn_count, 1);
        assert_eq!(sessions[0].input_tokens, 1);
        assert_eq!(sessions[0].output_tokens, 1);

        let turns = store
            .list_agent_turns(agent.id, Some("session-1"), 50, 0)
            .await
            .expect("turns should list");
        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0].message_ref.as_ref().map(|link| link.message_id),
            Some(message.id)
        );
        assert_eq!(turns[0].entries[0]["kind"], "input");
        assert!(turns[0]
            .entries
            .as_array()
            .expect("entries should be an array")
            .iter()
            .any(|entry| entry["kind"] == "text"));

        let activity = store
            .list_agent_activity(agent.id, 50, 0)
            .await
            .expect("activity should list");
        assert!(activity.iter().any(|entry| entry.activity == "online"));
    }

    #[tokio::test]
    async fn runtime_start_fails_when_session_history_is_not_durable() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(FakeDriver));
        let catalog = registry.discover(
            &[RuntimeSpec::new("fake", "/bin/sh")
                .with_models(vec![RuntimeModel::new("test-model", "Test Model")])],
            &SystemRuntimeProbe::with_path(None),
        );
        let service = LocalRuntimeService::from_catalog(
            registry,
            catalog,
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        service.set_history_sink(Arc::new(FailingHistorySink));

        let error = service
            .start(&test_agent("fake"))
            .await
            .expect_err("history failure must abort runtime start");

        assert!(matches!(
            error,
            RuntimeError::Delivery(message)
                if message.contains("persist local runtime history")
        ));
    }

    #[tokio::test]
    async fn stop_timeout_retains_session_ownership_until_shutdown_finishes() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(FakeDriver));
        let catalog = registry.discover(
            &[RuntimeSpec::new("fake", "/bin/sh")
                .with_models(vec![RuntimeModel::new("test-model", "Test Model")])],
            &SystemRuntimeProbe::with_path(None),
        );
        let service = LocalRuntimeService::from_catalog(
            registry,
            catalog,
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        let release = Arc::new(tokio::sync::Notify::new());
        service.set_history_sink(Arc::new(BlockingSessionEndSink {
            release: Arc::clone(&release),
        }));
        let agent = test_agent("fake");
        service.start(&agent).await.expect("runtime starts");

        let error = service
            .stop(agent.id)
            .await
            .expect_err("blocked durable session end should time out");
        assert!(error.to_string().contains("timed out"));
        assert!(
            service
                .status(&agent)
                .await
                .expect("status while stop is pending")
                .running,
            "timed-out stop must retain the live session handle"
        );

        release.notify_waiters();
        for _ in 0..100 {
            if !service
                .status(&agent)
                .await
                .expect("status after release")
                .running
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !service
                .status(&agent)
                .await
                .expect("runtime should finish stopping")
                .running
        );
        service
            .stop(agent.id)
            .await
            .expect("repeated stop after completion is idempotent");
    }

    #[tokio::test]
    async fn stopping_an_active_turn_clears_the_active_turn_metric() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(ControllableDriver {
            spawn_count: Arc::new(AtomicUsize::new(0)),
            fork_count: Arc::new(AtomicUsize::new(0)),
            steers: Arc::new(StdMutex::new(Vec::new())),
            native_fork: true,
        }));
        let service = Arc::new(LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        ));
        let agent = test_agent("controllable");
        let reply_service = Arc::clone(&service);
        let reply_agent = agent.clone();
        let reply = tokio::spawn(async move {
            reply_service
                .reply(&reply_agent, &test_message(&reply_agent, 1, "stop me"))
                .await
        });

        for _ in 0..100 {
            if service
                .status(&agent)
                .await
                .expect("runtime status")
                .active_turn
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            service
                .status(&agent)
                .await
                .expect("active runtime status")
                .active_turn
        );

        service.stop(agent.id).await.expect("runtime should stop");
        assert!(reply
            .await
            .expect("reply task should join")
            .expect_err("active reply should be aborted")
            .to_string()
            .contains("stopped during active turn"));
        assert_eq!(
            service.metrics().await.gauges["local_agent_active_turns"],
            0.0
        );
    }

    #[tokio::test]
    async fn turn_history_failure_replies_with_error_and_reaps_runtime() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(FakeDriver));
        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        service.set_history_sink(Arc::new(FailingTurnHistorySink));
        let agent = test_agent("fake");

        let error = service
            .reply(&agent, &test_message(&agent, 1, "persist this"))
            .await
            .expect_err("turn must fail when durable history fails");
        assert!(error.to_string().contains("simulated turn failure"));
        for _ in 0..100 {
            if !service
                .status(&agent)
                .await
                .expect("runtime status")
                .running
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !service
                .status(&agent)
                .await
                .expect("runtime should be reaped")
                .running
        );
    }

    #[test]
    fn creates_every_runtime_in_the_oss_catalog() {
        let binary = PathBuf::from("/bin/false");
        let bridge = PathBuf::from("/bin/cocli-bridge");

        for runtime in initial_oss_runtime_specs() {
            let driver = create_driver(&runtime.name, binary.clone(), bridge.clone())
                .unwrap_or_else(|| panic!("missing local driver constructor: {}", runtime.name));
            assert_eq!(driver.name(), runtime.name);
        }
    }

    #[tokio::test]
    async fn executes_driver_requested_bootstrap_write_before_waiting_for_turn() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(BootstrapWriteDriver));
        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        let agent = Agent {
            id: Uuid::new_v4(),
            channel_id: Uuid::new_v4(),
            name: "builder".to_owned(),
            description: None,
            instructions: None,
            runtime: "bootstrap-write".to_owned(),
            model: Some("test-model".to_owned()),
            work_dir: None,
            permission_mode: "accept_edits".to_owned(),
            is_worker: false,
            owner_agent_id: None,
            status: cocli_store::AgentStatus::Running,
            lifecycle_status: cocli_store::AgentLifecycleStatus::Active,
            created_by_agent_id: None,
            created_by_channel_id: None,
            created_at: chrono::Utc::now(),
        };
        let message = Message {
            id: Uuid::new_v4(),
            channel_id: agent.channel_id,
            seq: 1,
            agent_id: None,
            role: cocli_store::MessageRole::User,
            content: "ship it".to_owned(),
            created_at: chrono::Utc::now(),
        };

        let reply = service
            .reply(&agent, &message)
            .await
            .expect("runtime reply");

        assert!(reply.contains("ship it"));
    }

    #[tokio::test]
    async fn reuses_one_live_process_and_tracks_context_pressure() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let spawn_count = Arc::new(AtomicUsize::new(0));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(ControllableDriver {
            spawn_count: Arc::clone(&spawn_count),
            fork_count: Arc::new(AtomicUsize::new(0)),
            steers: Arc::new(StdMutex::new(Vec::new())),
            native_fork: true,
        }));
        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        let agent = test_agent("controllable");

        let first = service
            .reply(&agent, &test_message(&agent, 1, "first"))
            .await
            .expect("first reply");
        let second = service
            .reply(&agent, &test_message(&agent, 2, "second"))
            .await
            .expect("second reply");

        assert!(first.contains("first"));
        assert!(second.contains("second"));
        assert_eq!(spawn_count.load(Ordering::Relaxed), 1);
        let status = service.status(&agent).await.expect("runtime status");
        assert!(status.running);
        assert!(!status.active_turn);
        assert_eq!(status.session_id, "session-control");
        assert_eq!(status.input_tokens, 800);
        assert_eq!(status.context_window_tokens, 1_000);
        assert_eq!(status.tier, "warn");
        assert!(status.fork_suggested);
        let metrics = service.metrics().await;
        assert_eq!(metrics.counters["local_agent_session_started_total"], 1);
        assert_eq!(metrics.counters["local_agent_session_reused_total"], 1);
        assert_eq!(metrics.counters["local_agent_turn_started_total"], 2);
        assert_eq!(metrics.counters["local_agent_turn_completed_total"], 2);
        assert_eq!(metrics.gauges["local_agent_active_sessions"], 1.0);
        assert_eq!(metrics.gauges["local_agent_active_turns"], 0.0);
    }

    #[tokio::test]
    async fn steers_active_turn_and_forks_idle_session_natively() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let spawn_count = Arc::new(AtomicUsize::new(0));
        let fork_count = Arc::new(AtomicUsize::new(0));
        let steers = Arc::new(StdMutex::new(Vec::new()));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(ControllableDriver {
            spawn_count: Arc::clone(&spawn_count),
            fork_count: Arc::clone(&fork_count),
            steers: Arc::clone(&steers),
            native_fork: true,
        }));
        let service = Arc::new(LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        ));
        let agent = test_agent("controllable");
        service.start(&agent).await.expect("session starts");

        let reply_task = {
            let service = Arc::clone(&service);
            let agent = agent.clone();
            tokio::spawn(async move {
                service
                    .reply(&agent, &test_message(&agent, 1, "redirectable"))
                    .await
            })
        };
        for _ in 0..50 {
            if service
                .status(&agent)
                .await
                .expect("runtime status")
                .active_turn
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            service
                .status(&agent)
                .await
                .expect("runtime status")
                .active_turn
        );

        service
            .steer(agent.id, "change direction")
            .await
            .expect("turn steer");
        assert_eq!(
            steers.lock().expect("steer lock").as_slice(),
            ["change direction"]
        );
        let reply = reply_task
            .await
            .expect("reply task")
            .expect("runtime reply");
        assert!(reply.contains("redirectable"));

        let fork = service
            .fork(&agent, "natural breakpoint")
            .await
            .expect("thread fork");
        assert!(fork.native);
        assert_eq!(fork.fork_id, "session-forked-1");
        assert_eq!(fork_count.load(Ordering::Relaxed), 1);
        assert_eq!(spawn_count.load(Ordering::Relaxed), 1);
        assert_eq!(
            service
                .status(&agent)
                .await
                .expect("runtime status")
                .session_id,
            "session-forked-1"
        );
    }

    #[tokio::test]
    async fn unsupported_native_fork_restarts_with_a_fresh_process() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let spawn_count = Arc::new(AtomicUsize::new(0));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(ControllableDriver {
            spawn_count: Arc::clone(&spawn_count),
            fork_count: Arc::new(AtomicUsize::new(0)),
            steers: Arc::new(StdMutex::new(Vec::new())),
            native_fork: false,
        }));
        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        let agent = test_agent("controllable");
        service.start(&agent).await.expect("session starts");

        let fork = service
            .fork(&agent, "context_reset: fresh context")
            .await
            .expect("restart-backed fork");

        assert!(!fork.native);
        assert_eq!(fork.fork_id, "session-control");
        assert_eq!(spawn_count.load(Ordering::Relaxed), 2);
        assert!(
            service
                .status(&agent)
                .await
                .expect("runtime status")
                .running
        );
    }

    #[tokio::test]
    async fn turn_exit_runtime_parks_between_turns_without_watchdog_restart() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let spawn_count = Arc::new(AtomicUsize::new(0));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(TurnExitDriver {
            spawn_count: Arc::clone(&spawn_count),
        }));
        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        let agent = test_agent("turn-exit");

        let first = service
            .reply(&agent, &test_message(&agent, 1, "first"))
            .await
            .expect("first reply");
        let second = service
            .reply(&agent, &test_message(&agent, 2, "second"))
            .await
            .expect("second reply");

        assert!(first.contains("first"));
        assert!(second.contains("second"));
        assert_eq!(spawn_count.load(Ordering::Relaxed), 3);
        let status = service.status(&agent).await.expect("runtime status");
        assert!(status.running);
        assert!(!status.recovering);
        let metrics = service.metrics().await;
        assert_eq!(metrics.counters["local_agent_watchdog_restart_total"], 0);
        assert_eq!(metrics.gauges["local_agent_active_sessions"], 1.0);
    }

    #[tokio::test]
    async fn watchdog_restarts_unexpectedly_exited_persistent_runtime() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let spawn_count = Arc::new(AtomicUsize::new(0));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(CrashOnceDriver {
            spawn_count: Arc::clone(&spawn_count),
        }));
        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        let agent = test_agent("crash-once");
        service.start(&agent).await.expect("session starts");

        let first = service
            .reply(&agent, &test_message(&agent, 1, "crash now"))
            .await;
        assert!(matches!(first, Err(RuntimeError::Delivery(_))));

        for _ in 0..100 {
            let status = service.status(&agent).await.expect("runtime status");
            if status.running && !status.recovering && spawn_count.load(Ordering::Relaxed) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let status = service.status(&agent).await.expect("runtime status");
        assert!(status.running);
        assert!(!status.recovering);
        assert_eq!(spawn_count.load(Ordering::Relaxed), 2);

        let reply = service
            .reply(&agent, &test_message(&agent, 2, "after restart"))
            .await
            .expect("reply after watchdog restart");
        assert!(reply.contains("after restart"));
        let metrics = service.metrics().await;
        assert_eq!(metrics.counters["local_agent_watchdog_restart_total"], 1);
        assert_eq!(metrics.counters["local_agent_watchdog_failure_total"], 0);
        assert_eq!(metrics.counters["local_agent_session_started_total"], 2);
    }

    #[tokio::test]
    async fn quota_limit_enters_recovery_and_restarts_after_expected_time() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let spawn_count = Arc::new(AtomicUsize::new(0));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(QuotaOnceDriver {
            spawn_count: Arc::clone(&spawn_count),
        }));
        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        let agent = test_agent("quota-once");
        service.start(&agent).await.expect("session starts");

        let limited = service
            .reply(&agent, &test_message(&agent, 1, "hit quota"))
            .await;
        assert!(matches!(limited, Err(RuntimeError::Delivery(_))));

        for _ in 0..100 {
            let status = service.status(&agent).await.expect("runtime status");
            if status.running && !status.recovering && spawn_count.load(Ordering::Relaxed) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let status = service.status(&agent).await.expect("runtime status");
        assert!(status.running);
        assert!(!status.recovering);
        assert!(status.recovery.is_none());
        assert_eq!(spawn_count.load(Ordering::Relaxed), 2);

        let reply = service
            .reply(&agent, &test_message(&agent, 2, "after quota"))
            .await
            .expect("reply after quota recovery");
        assert!(reply.contains("after quota"));

        let metrics = service.metrics().await;
        assert_eq!(metrics.counters["agent_recovery_probe_scheduled_total"], 1);
        assert_eq!(metrics.counters["agent_recovery_probe_recovered_total"], 1);
        assert_eq!(metrics.counters["agent_recovery_probe_error_total"], 0);
        assert_eq!(metrics.gauges["agent_recovery_tracked_agents"], 0.0);
        assert_eq!(metrics.counters["local_agent_session_started_total"], 2);

        let probe = service
            .probe_recovery(&agent)
            .await
            .expect("recovery probe");
        assert_eq!(probe.result, "no_state");
    }

    struct LifecycleTestDriver {
        name: &'static str,
        spawn_count: Arc<AtomicUsize>,
        fork_count: Arc<AtomicUsize>,
        seen_resumes: Arc<StdMutex<Vec<Option<String>>>>,
        seen_inputs: Arc<StdMutex<Vec<String>>>,
        reject_resumes: Arc<std::sync::atomic::AtomicBool>,
        include_cache_tokens: bool,
        fail_next_turn: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl Driver for LifecycleTestDriver {
        fn name(&self) -> &str {
            self.name
        }

        fn mcp_tool_prefix(&self) -> &str {
            "mcp__chat__"
        }

        fn requires_initial_prompt(&self) -> bool {
            true
        }

        fn supports_work_dir(&self) -> bool {
            true
        }

        fn busy_delivery_mode(&self) -> BusyDeliveryMode {
            BusyDeliveryMode::Direct
        }

        fn env_propagation(&self) -> EnvPropagation {
            EnvPropagation::Inherit
        }

        fn skill_compatibility(&self) -> SkillCompatibility {
            SkillCompatibility::Supported
        }

        fn context_window_tokens(&self) -> Option<u32> {
            Some(1_000)
        }

        fn context_occupancy_tokens(
            &self,
            input_tokens: u64,
            cache_creation_tokens: u64,
            cache_read_tokens: u64,
        ) -> u64 {
            input_tokens + cache_creation_tokens + cache_read_tokens
        }

        fn supports_thread_fork(&self) -> bool {
            true
        }

        fn supports_turn_cancel(&self) -> bool {
            true
        }

        fn prepare_workspace(
            &self,
            _work_dir: &Path,
            _config: &DriverAgentConfig,
            _agent_id: &str,
            _system_prompt: &str,
        ) -> Result<(), DriverError> {
            Ok(())
        }

        fn spawn(&self, cfg: &SpawnConfig) -> Result<tokio::process::Child, DriverError> {
            let spawn_idx = self.spawn_count.fetch_add(1, Ordering::Relaxed) + 1;
            let resume = cfg.resume_session.map(str::to_owned);
            self.seen_resumes
                .lock()
                .expect("seen_resumes")
                .push(resume.clone());

            if resume.is_some() && self.reject_resumes.load(Ordering::Acquire) {
                return Command::new("/bin/sh")
                    .arg("-c")
                    .arg("printf 'error:No conversation found with session ID\\n'; exit 1")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(DriverError::Io);
            }

            let session_id = resume.unwrap_or_else(|| format!("sess-{spawn_idx}"));
            let script = format!(
                "printf 'session:%s\\n' '{session_id}'; while IFS= read -r line; do case \"$line\" in *slow\\ turn*) sleep 0.25 ;; esac; printf 'text:%s\\n' \"$line\"; printf 'turn\\n'; done"
            );
            Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(DriverError::Io)
        }

        fn parse_event(&self, line: &str) -> Vec<DriverEvent> {
            if let Some(sid) = line.strip_prefix("session:") {
                vec![DriverEvent::SessionStarted {
                    session_id: sid.to_owned(),
                }]
            } else if let Some(err) = line.strip_prefix("error:") {
                vec![DriverEvent::Error {
                    message: err.to_owned(),
                    code: None,
                    severity: None,
                    http_status: None,
                }]
            } else if let Some(text) = line.strip_prefix("text:") {
                let decoded = text.replace("\\n", "\n");
                if decoded.contains("task alpha crash") {
                    self.fail_next_turn.store(true, Ordering::Release);
                }
                self.seen_inputs.lock().expect("seen_inputs").push(decoded.clone());
                vec![DriverEvent::TextDelta { text: decoded }]
            } else if line == "turn" {
                let failed = self.fail_next_turn.swap(false, Ordering::AcqRel);
                let (input, cache_create, cache_read) = if self.include_cache_tokens {
                    (100, 300, 550)
                } else {
                    (100, 0, 0)
                };
                vec![DriverEvent::TurnEnd {
                    status: if failed {
                        TurnStatus::Failed
                    } else {
                        TurnStatus::Completed
                    },
                    input_tokens: input,
                    output_tokens: 10,
                    cost_usd: 0.01,
                    cache_creation_tokens: cache_create,
                    cache_read_tokens: cache_read,
                    context_window_tokens: 1_000,
                }]
            } else {
                Vec::new()
            }
        }

        fn encode_stdin_message(
            &self,
            text: &str,
            _session_id: Option<&str>,
            _mode: MessageMode,
        ) -> Option<String> {
            Some(encode_test_line(text))
        }

        async fn fork_thread(&self, _thread_id: &str) -> Result<String, DriverError> {
            let n = self.fork_count.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(format!("native-fork-{n}"))
        }

        fn skill_search_paths(&self, _workspace: &Path) -> Vec<PathBuf> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn context_reset_fork_never_calls_native_fork_and_injects_handoff() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let store = cocli_store::Store::in_memory().await.expect("store");
        let channel = store.create_channel("chat").await.expect("channel");
        let agent = store
            .create_agent(
                channel.id,
                "assistant",
                "lifecycle",
                None,
                cocli_store::AgentStatus::Running,
            )
            .await
            .expect("agent");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let fork_count = Arc::new(AtomicUsize::new(0));
        let seen_inputs = Arc::new(StdMutex::new(Vec::new()));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(LifecycleTestDriver {
            name: "lifecycle",
            spawn_count: Arc::clone(&spawn_count),
            fork_count: Arc::clone(&fork_count),
            seen_resumes: Arc::new(StdMutex::new(Vec::new())),
            seen_inputs: Arc::clone(&seen_inputs),
            reject_resumes: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            include_cache_tokens: false,
            fail_next_turn: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }));

        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        service.set_session_store(store.clone());

        let m1 = store
            .append_message(channel.id, None, cocli_store::MessageRole::User, "first turn")
            .await
            .expect("m1");
        service.reply(&agent, &m1).await.expect("r1");
        store
            .set_working_state(agent.id, "Implementing Phase 1B", Some("chat"), Some(7), Some("run tests"))
            .await
            .expect("working state");

        let fork = service
            .fork(&agent, "context_reset: rotate cleanly")
            .await
            .expect("context reset fork");
        assert!(!fork.native);
        assert_eq!(fork_count.load(Ordering::Relaxed), 0);
        assert_eq!(spawn_count.load(Ordering::Relaxed), 2);
        assert_eq!(fork.fork_id, "sess-2");

        let m2 = store
            .append_message(channel.id, None, cocli_store::MessageRole::User, "second turn")
            .await
            .expect("m2");
        let reply2 = service.reply(&agent, &m2).await.expect("r2");
        assert!(reply2.contains("<session_handoff mode=\"conversation_resume\" reason=\"explicit_reset\">"));
        assert!(reply2.contains("Implementing Phase 1B"));
        assert!(reply2.contains("first turn"));
    }

    #[tokio::test]
    async fn parked_binding_resumes_and_falls_back_once_when_rejected() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let store = cocli_store::Store::in_memory().await.expect("store");
        let channel = store.create_channel("chat").await.expect("channel");
        let agent = store
            .create_agent(
                channel.id,
                "assistant",
                "lifecycle",
                None,
                cocli_store::AgentStatus::Running,
            )
            .await
            .expect("agent");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let seen_resumes = Arc::new(StdMutex::new(Vec::new()));
        let reject_resumes = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(LifecycleTestDriver {
            name: "lifecycle",
            spawn_count: Arc::clone(&spawn_count),
            fork_count: Arc::new(AtomicUsize::new(0)),
            seen_resumes: Arc::clone(&seen_resumes),
            seen_inputs: Arc::new(StdMutex::new(Vec::new())),
            reject_resumes: Arc::clone(&reject_resumes),
            include_cache_tokens: false,
            fail_next_turn: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }));

        let config = LocalRuntimeConfig {
            workspace_root: temp.path().join("workspaces"),
            server_url: "http://127.0.0.1:8090".to_owned(),
            auth_token: String::new(),
            turn_timeout: Duration::from_secs(2),
            turn_idle_timeout: Duration::from_secs(2),
            turn_max_duration: Duration::from_secs(2),
            idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
            watchdog_backoff: [Duration::from_millis(1); 5],
            recovery_backoff: [Duration::from_millis(1); 5],
        };

        // First service parks session cleanly on stop.
        let svc1 = LocalRuntimeService::from_catalog(
            RuntimeRegistry::new(),
            RuntimeCatalog::default(),
            config.clone(),
        );
        drop(svc1);

        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            config,
        );
        service.set_session_store(store.clone());

        let m1 = store
            .append_message(channel.id, None, cocli_store::MessageRole::User, "hello")
            .await
            .expect("m1");
        service.reply(&agent, &m1).await.expect("r1");
        service.stop(agent.id).await.expect("stop");

        let binding = store
            .get_session_binding(agent.id, "chat")
            .await
            .expect("binding")
            .expect("exists");
        assert_eq!(binding.status, cocli_store::SessionBindingStatus::Parked);
        assert_eq!(binding.cli_session_id.as_deref(), Some("sess-1"));

        // Successful --resume reuses sess-1.
        let m2 = store
            .append_message(channel.id, None, cocli_store::MessageRole::User, "resume ok")
            .await
            .expect("m2");
        let r2 = service.reply(&agent, &m2).await.expect("r2");
        assert!(!r2.contains("<session_handoff"));
        assert_eq!(
            seen_resumes.lock().expect("resumes").as_slice(),
            [None, Some("sess-1".to_owned())]
        );

        // Stop again (parks sess-1), then force resume rejection -> single transparent fallback.
        service.stop(agent.id).await.expect("stop 2");
        reject_resumes.store(true, Ordering::Release);
        let m3 = store
            .append_message(channel.id, None, cocli_store::MessageRole::User, "resume fails")
            .await
            .expect("m3");
        let r3 = service.reply(&agent, &m3).await.expect("r3 fallback");
        assert!(r3.contains("<session_handoff mode=\"conversation_resume\" reason=\"resume_rejected\">"));
        assert_eq!(spawn_count.load(Ordering::Relaxed), 4);
        let binding_after = store
            .get_session_binding(agent.id, "chat")
            .await
            .expect("binding")
            .expect("exists");
        assert_eq!(binding_after.status, cocli_store::SessionBindingStatus::Active);
        assert_eq!(binding_after.cli_session_id.as_deref(), Some("sess-4"));
        assert_eq!(binding_after.turn_count, 1);
    }

    #[tokio::test]
    async fn context_occupancy_rotates_on_next_delivery_with_handoff() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let store = cocli_store::Store::in_memory().await.expect("store");
        let channel = store.create_channel("chat").await.expect("channel");
        let agent = store
            .create_agent(
                channel.id,
                "assistant",
                "lifecycle",
                None,
                cocli_store::AgentStatus::Running,
            )
            .await
            .expect("agent");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(LifecycleTestDriver {
            name: "lifecycle",
            spawn_count: Arc::clone(&spawn_count),
            fork_count: Arc::new(AtomicUsize::new(0)),
            seen_resumes: Arc::new(StdMutex::new(Vec::new())),
            seen_inputs: Arc::new(StdMutex::new(Vec::new())),
            reject_resumes: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            include_cache_tokens: true, // 100 + 300 + 550 = 950 / 1000 = 95% >= 90%
            fail_next_turn: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }));

        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        service.set_session_store(store.clone());

        let m1 = store
            .append_message(channel.id, None, cocli_store::MessageRole::User, "heavy prompt")
            .await
            .expect("m1");
        let r1 = service.reply(&agent, &m1).await.expect("r1");
        assert!(!r1.contains("<session_handoff"));

        let binding = store
            .get_session_binding(agent.id, "chat")
            .await
            .expect("binding")
            .expect("exists");
        assert_eq!(binding.last_context_pct, Some(95));
        assert_eq!(
            binding.pending_rotate_reason.as_deref(),
            Some("context_pressure")
        );

        let m2 = store
            .append_message(channel.id, None, cocli_store::MessageRole::User, "next prompt")
            .await
            .expect("m2");
        let r2 = service.reply(&agent, &m2).await.expect("r2");
        assert_eq!(spawn_count.load(Ordering::Relaxed), 2);
        assert!(r2.contains("<session_handoff mode=\"conversation_resume\" reason=\"context_pressure\">"));
    }

    #[tokio::test]
    async fn worker_slot_isolates_sources_rotates_on_failure_and_explicit_fresh() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let store = cocli_store::Store::in_memory().await.expect("store");
        let channel = store.create_channel("main").await.expect("channel");
        let assistant = store
            .create_agent(
                channel.id,
                "chief",
                "lifecycle",
                None,
                cocli_store::AgentStatus::Running,
            )
            .await
            .expect("assistant");
        let worker = store
            .ensure_worker_agent(
                assistant.id,
                "lifecycle",
                temp.path().to_str().expect("utf8"),
                None,
                "accept_edits",
            )
            .await
            .expect("worker");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let fail_next_turn = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(LifecycleTestDriver {
            name: "lifecycle",
            spawn_count: Arc::clone(&spawn_count),
            fork_count: Arc::new(AtomicUsize::new(0)),
            seen_resumes: Arc::new(StdMutex::new(Vec::new())),
            seen_inputs: Arc::new(StdMutex::new(Vec::new())),
            reject_resumes: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            include_cache_tokens: false,
            fail_next_turn: Arc::clone(&fail_next_turn),
        }));

        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        service.set_session_store(store.clone());

        let d1 = store
            .create_work_dispatch(cocli_store::NewWorkDispatch {
                assistant_agent_id: assistant.id,
                worker_agent_id: worker.id,
                runtime: "lifecycle".to_owned(),
                dir: temp.path().to_string_lossy().into_owned(),
                brief: "task alpha 1".to_owned(),
                source: Some("alpha".to_owned()),
                permission_mode: "accept_edits".to_owned(),
                session_mode: "auto".to_owned(),
            })
            .await
            .expect("d1");
        let wch = store
            .ensure_direct_channel_for_agent(worker.id)
            .await
            .expect("wch");
        let m1 = store
            .append_message(wch.id, None, cocli_store::MessageRole::User, "task alpha 1")
            .await
            .expect("m1");
        let r1 = service
            .reply_with_options(
                &worker,
                &m1,
                ReplyOptions {
                    scope_tag: Some("alpha".to_owned()),
                    force_fresh: false,
                    session_mode: Some("auto".to_owned()),
                },
            )
            .await
            .expect("r1");
        assert!(!r1.contains("<session_handoff"));
        store
            .claim_next_work_dispatch()
            .await
            .expect("claim");
        store
            .finish_work_dispatch(
                d1.id,
                cocli_store::WorkDispatchStatus::Done,
                Some("alpha 1 finished"),
                None,
                None,
            )
            .await
            .expect("finish d1");

        // Switch to source "beta": parks "work:alpha", spawns new session with ZERO handoff.
        let m2 = store
            .append_message(wch.id, None, cocli_store::MessageRole::User, "task beta 1")
            .await
            .expect("m2");
        let r2 = service
            .reply_with_options(
                &worker,
                &m2,
                ReplyOptions {
                    scope_tag: Some("beta".to_owned()),
                    force_fresh: false,
                    session_mode: Some("auto".to_owned()),
                },
            )
            .await
            .expect("r2");
        assert_eq!(spawn_count.load(Ordering::Relaxed), 2);
        assert!(!r2.contains("<session_handoff"));
        assert!(!r2.contains("alpha 1 finished"));

        let alpha_binding = store
            .get_session_binding(worker.id, "work:alpha")
            .await
            .expect("alpha")
            .expect("exists");
        assert_eq!(alpha_binding.status, cocli_store::SessionBindingStatus::Parked);

        // Explicit fresh on beta rotates without handoff.
        let m3 = store
            .append_message(wch.id, None, cocli_store::MessageRole::User, "task beta fresh")
            .await
            .expect("m3");
        let r3 = service
            .reply_with_options(
                &worker,
                &m3,
                ReplyOptions {
                    scope_tag: Some("beta".to_owned()),
                    force_fresh: true,
                    session_mode: Some("fresh".to_owned()),
                },
            )
            .await
            .expect("r3");
        assert_eq!(spawn_count.load(Ordering::Relaxed), 3);
        assert!(!r3.contains("<session_handoff"));

        // Fail a turn on alpha -> worker tainted -> next alpha turn rotates with WorkRecap handoff.
        let m4 = store
            .append_message(wch.id, None, cocli_store::MessageRole::User, "task alpha crash")
            .await
            .expect("m4");
        let err = service
            .reply_with_options(
                &worker,
                &m4,
                ReplyOptions {
                    scope_tag: Some("alpha".to_owned()),
                    force_fresh: false,
                    session_mode: Some("auto".to_owned()),
                },
            )
            .await
            .expect_err("must fail");
        assert!(err.to_string().contains("Failed"));

        let alpha_tainted = store
            .get_session_binding(worker.id, "work:alpha")
            .await
            .expect("alpha")
            .expect("exists");
        assert!(alpha_tainted.tainted);

        let m5 = store
            .append_message(wch.id, None, cocli_store::MessageRole::User, "task alpha recover")
            .await
            .expect("m5");
        let r5 = service
            .reply_with_options(
                &worker,
                &m5,
                ReplyOptions {
                    scope_tag: Some("alpha".to_owned()),
                    force_fresh: false,
                    session_mode: Some("auto".to_owned()),
                },
            )
            .await
            .expect("r5");
        assert!(r5.contains("<session_handoff mode=\"work_recap\" reason=\"tainted\">"));
        assert!(r5.contains("alpha 1 finished"));
    }

    #[tokio::test]
    async fn idle_reaper_hibernates_idle_session_parks_binding_and_resumes_same_session() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let store = cocli_store::Store::in_memory().await.expect("store");
        let channel = store.create_channel("chat").await.expect("channel");
        let agent = store
            .create_agent(
                channel.id,
                "assistant",
                "lifecycle",
                None,
                cocli_store::AgentStatus::Running,
            )
            .await
            .expect("agent");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let seen_resumes = Arc::new(StdMutex::new(Vec::new()));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(LifecycleTestDriver {
            name: "lifecycle",
            spawn_count: Arc::clone(&spawn_count),
            fork_count: Arc::new(AtomicUsize::new(0)),
            seen_resumes: Arc::clone(&seen_resumes),
            seen_inputs: Arc::new(StdMutex::new(Vec::new())),
            reject_resumes: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            include_cache_tokens: false,
            fail_next_turn: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }));

        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        service.set_session_store(store.clone());
        service.set_history_sink(Arc::new(cocli_api::SqliteRuntimeHistorySink::new(
            store.clone(),
        )));
        service.set_idle_policy_override(Some(40), Some(60_000));

        let m1 = store
            .append_message(channel.id, None, cocli_store::MessageRole::User, "hello")
            .await
            .expect("m1");
        let r1 = service.reply(&agent, &m1).await.expect("r1");
        assert!(r1.contains("hello"));
        assert!(
            cocli_pidfile::read_agent_pidfile(&agent.id.to_string())
                .expect("read pid")
                .is_some(),
            "pidfile should exist while session is live"
        );

        // Before idle_hibernate_after_ms elapses, reaper keeps session live.
        service.reap_idle_sessions_once().await;
        assert!(service.sessions.lock().await.contains_key(&agent.id));

        tokio::time::sleep(Duration::from_millis(60)).await;
        service.reap_idle_sessions_once().await;

        assert!(
            !service.sessions.lock().await.contains_key(&agent.id),
            "hibernated session handle should be removed from memory map"
        );
        assert!(
            !service.status(&agent).await.expect("status").running,
            "hibernated session should no longer be running"
        );
        assert!(
            cocli_pidfile::read_agent_pidfile(&agent.id.to_string())
                .expect("read pid")
                .is_none(),
            "pidfile should be cleaned up on hibernate"
        );

        let binding = store
            .get_session_binding(agent.id, "chat")
            .await
            .expect("binding")
            .expect("exists");
        assert_eq!(binding.status, cocli_store::SessionBindingStatus::Parked);
        assert_eq!(binding.cli_session_id.as_deref(), Some("sess-1"));

        let sessions = store
            .list_agent_sessions(agent.id, 10, None)
            .await
            .expect("sessions");
        assert_eq!(
            sessions.first().and_then(|s| s.end_reason.as_deref()),
            Some("idle_hibernate")
        );

        let m2 = store
            .append_message(channel.id, None, cocli_store::MessageRole::User, "after wake")
            .await
            .expect("m2");
        let r2 = service.reply(&agent, &m2).await.expect("r2");
        assert!(r2.contains("after wake"));
        assert!(!r2.contains("<session_handoff"));
        assert_eq!(
            seen_resumes.lock().expect("resumes").as_slice(),
            [None, Some("sess-1".to_owned())]
        );
    }

    #[tokio::test]
    async fn idle_reaper_retires_expired_session_and_cold_starts_with_handoff() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let store = cocli_store::Store::in_memory().await.expect("store");
        let channel = store.create_channel("chat").await.expect("channel");
        let agent = store
            .create_agent(
                channel.id,
                "assistant",
                "lifecycle",
                None,
                cocli_store::AgentStatus::Running,
            )
            .await
            .expect("agent");

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let seen_resumes = Arc::new(StdMutex::new(Vec::new()));
        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(LifecycleTestDriver {
            name: "lifecycle",
            spawn_count: Arc::clone(&spawn_count),
            fork_count: Arc::new(AtomicUsize::new(0)),
            seen_resumes: Arc::clone(&seen_resumes),
            seen_inputs: Arc::new(StdMutex::new(Vec::new())),
            reject_resumes: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            include_cache_tokens: false,
            fail_next_turn: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }));

        let service = LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        );
        service.set_session_store(store.clone());
        service.set_history_sink(Arc::new(cocli_api::SqliteRuntimeHistorySink::new(
            store.clone(),
        )));
        service.set_idle_policy_override(Some(20), Some(60));

        let m1 = store
            .append_message(channel.id, None, cocli_store::MessageRole::User, "first turn")
            .await
            .expect("m1");
        service.reply(&agent, &m1).await.expect("r1");

        tokio::time::sleep(Duration::from_millis(80)).await;
        service.reap_idle_sessions_once().await;

        assert!(!service.sessions.lock().await.contains_key(&agent.id));
        assert!(!service.status(&agent).await.expect("status").running);
        assert!(
            cocli_pidfile::read_agent_pidfile(&agent.id.to_string())
                .expect("read pid")
                .is_none()
        );

        let binding = store
            .get_session_binding(agent.id, "chat")
            .await
            .expect("binding")
            .expect("exists");
        assert_eq!(binding.status, cocli_store::SessionBindingStatus::Retired);
        assert_eq!(
            binding.pending_rotate_reason.as_deref(),
            Some("idle_expired")
        );

        let m2 = store
            .append_message(channel.id, None, cocli_store::MessageRole::User, "second turn")
            .await
            .expect("m2");
        let r2 = service.reply(&agent, &m2).await.expect("r2");
        assert_eq!(spawn_count.load(Ordering::Relaxed), 2);
        assert_eq!(
            seen_resumes.lock().expect("resumes").as_slice(),
            [None, None]
        );
        assert!(
            r2.contains("<session_handoff mode=\"conversation_resume\" reason=\"idle_expired\">")
        );
    }

    #[tokio::test]
    async fn idle_reaper_never_interrupts_active_turn() {
        let temp = tempdir().expect("temp directory");
        let _pid_guard = TestPidDirGuard::new(&temp.path().join("pids"));
        let store = cocli_store::Store::in_memory().await.expect("store");
        let channel = store.create_channel("chat").await.expect("channel");
        let agent = store
            .create_agent(
                channel.id,
                "assistant",
                "lifecycle",
                None,
                cocli_store::AgentStatus::Running,
            )
            .await
            .expect("agent");

        let mut registry = RuntimeRegistry::new();
        registry.register(Arc::new(LifecycleTestDriver {
            name: "lifecycle",
            spawn_count: Arc::new(AtomicUsize::new(0)),
            fork_count: Arc::new(AtomicUsize::new(0)),
            seen_resumes: Arc::new(StdMutex::new(Vec::new())),
            seen_inputs: Arc::new(StdMutex::new(Vec::new())),
            reject_resumes: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            include_cache_tokens: false,
            fail_next_turn: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }));

        let service = Arc::new(LocalRuntimeService::from_catalog(
            registry,
            RuntimeCatalog::default(),
            LocalRuntimeConfig {
                workspace_root: temp.path().join("workspaces"),
                server_url: "http://127.0.0.1:8090".to_owned(),
                auth_token: String::new(),
                turn_timeout: Duration::from_secs(2),
                turn_idle_timeout: Duration::from_secs(2),
                turn_max_duration: Duration::from_secs(2),
                idle_reaper_interval: DEFAULT_IDLE_REAPER_INTERVAL,
                watchdog_backoff: [Duration::from_millis(1); 5],
                recovery_backoff: [Duration::from_millis(1); 5],
            },
        ));
        service.set_session_store(store.clone());
        service.set_idle_policy_override(Some(10), Some(30));

        let m1 = store
            .append_message(channel.id, None, cocli_store::MessageRole::User, "slow turn")
            .await
            .expect("m1");
        let (accepted_tx, accepted_rx) = oneshot::channel();
        let svc_task = Arc::clone(&service);
        let agent_task = agent.clone();
        let reply_task = tokio::spawn(async move {
            svc_task
                .reply_tracked(&agent_task, &m1, accepted_tx)
                .await
        });

        accepted_rx.await.expect("turn accepted");
        tokio::time::sleep(Duration::from_millis(50)).await;

        service.reap_idle_sessions_once().await;

        // Even if HibernateIfIdle is sent directly during an active turn, the
        // session task itself refuses to abort the turn.
        let handle = service
            .sessions
            .lock()
            .await
            .get(&agent.id)
            .cloned()
            .expect("session handle must still exist");
        let (tx, rx) = oneshot::channel();
        handle
            .command_tx
            .send(LocalSessionCommand::HibernateIfIdle {
                idle_for: Duration::ZERO,
                retire_reason: None,
                reply: tx,
            })
            .await
            .expect("send HibernateIfIdle");
        assert!(
            !rx.await.expect("reply"),
            "HibernateIfIdle must refuse while turn is active"
        );
        assert!(service.status(&agent).await.expect("status").active_turn);

        let reply = reply_task
            .await
            .expect("join reply")
            .expect("active turn must complete cleanly");
        assert!(reply.contains("slow turn"));
    }
}
