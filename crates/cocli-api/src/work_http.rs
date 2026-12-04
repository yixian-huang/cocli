use std::collections::HashMap;
use std::path::Path as FsPath;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use cocli_store::{
    Agent, CancelWorkDispatchOutcome, MessageRole, NewWorkDispatch, Store, WorkDispatch,
    WorkDispatchFilter, WorkDispatchStatus,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Mutex, Notify};
use uuid::Uuid;

use crate::{
    non_empty, require_agent, validate_agent_execution_config, ApiError, AppState,
    DeliveryCoordinator, LiveEvent, LiveEventSink, ReplyOptions, RuntimeService,
};

const WORK_POLL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_SUMMARY_CHARS: usize = 2000;
const MAX_BRIEF_PREVIEW_CHARS: usize = 200;

struct ActiveWorkDispatch {
    abort_handle: tokio::task::AbortHandle,
}

/// Coordinates durable asynchronous `work.dispatch` execution.
///
/// Guarantees:
/// - At most one running dispatch per canonical `dir` at any time.
/// - At most one running dispatch per hidden worker at any time.
/// - On startup, stale `running` dispatches are marked `failed` and persisted
///   `queued` dispatches resume automatically.
/// - Worker completion or failure posts a concise summary into the owning
///   assistant's direct channel and enqueues a delivery to wake the assistant.
pub(crate) struct WorkDispatchCoordinator {
    store: Store,
    runtime: Arc<dyn RuntimeService>,
    deliveries: Arc<DeliveryCoordinator>,
    live_events: Arc<dyn LiveEventSink>,
    wake: Notify,
    ready: AtomicBool,
    ready_notify: Notify,
    active: Arc<Mutex<HashMap<Uuid, ActiveWorkDispatch>>>,
}

pub(crate) struct WorkDispatchWorker {
    _shutdown: watch::Sender<()>,
}

impl WorkDispatchCoordinator {
    pub(crate) fn new(
        store: Store,
        runtime: Arc<dyn RuntimeService>,
        deliveries: Arc<DeliveryCoordinator>,
        live_events: Arc<dyn LiveEventSink>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            runtime,
            deliveries,
            live_events,
            wake: Notify::new(),
            ready: AtomicBool::new(false),
            ready_notify: Notify::new(),
            active: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub(crate) fn spawn(self: &Arc<Self>) -> Arc<WorkDispatchWorker> {
        let coordinator = Arc::clone(self);
        let (shutdown, mut shutdown_rx) = watch::channel(());
        tokio::spawn(async move {
            match coordinator
                .store
                .fail_stale_running_work_dispatches(
                    "cocli restarted while work dispatch was in progress",
                )
                .await
            {
                Ok(stale) => {
                    for dispatch in stale {
                        coordinator.emit_dispatch_updated(&dispatch).await;
                    }
                }
                Err(error) => {
                    tracing::error!(
                        %error,
                        "failed to reconcile stale running work dispatches at startup"
                    );
                }
            }
            coordinator.ready.store(true, Ordering::Release);
            coordinator.ready_notify.notify_waiters();
            coordinator.run(&mut shutdown_rx).await;
        });
        Arc::new(WorkDispatchWorker {
            _shutdown: shutdown,
        })
    }

    async fn wait_until_ready(&self) {
        while !self.ready.load(Ordering::Acquire) {
            let notified = self.ready_notify.notified();
            if self.ready.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    async fn run(self: Arc<Self>, shutdown: &mut watch::Receiver<()>) {
        if let Err(error) = self.drain_claimable().await {
            tracing::error!(%error, "initial work dispatch drain failed");
        }
        let mut interval = tokio::time::interval(WORK_POLL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = self.wake.notified() => {}
                result = shutdown.changed() => {
                    if result.is_err() {
                        break;
                    }
                }
            }
            if let Err(error) = self.drain_claimable().await {
                tracing::error!(%error, "work dispatch drain failed");
            }
        }
        let mut active = self.active.lock().await;
        for (_, entry) in active.drain() {
            entry.abort_handle.abort();
        }
    }

    async fn drain_claimable(self: &Arc<Self>) -> Result<(), cocli_store::StoreError> {
        loop {
            let Some(dispatch) = self.store.claim_next_work_dispatch().await? else {
                break;
            };
            self.emit_dispatch_updated(&dispatch).await;
            let coordinator = Arc::clone(self);
            let dispatch_id = dispatch.id;
            let mut active = self.active.lock().await;
            let handle = tokio::spawn(async move {
                coordinator.execute_dispatch(dispatch).await;
            });
            active.insert(
                dispatch_id,
                ActiveWorkDispatch {
                    abort_handle: handle.abort_handle(),
                },
            );
        }
        Ok(())
    }

    async fn execute_dispatch(self: Arc<Self>, dispatch: WorkDispatch) {
        let outcome = self.run_worker_turn(&dispatch).await;

        let current = match self.store.get_work_dispatch(dispatch.id).await {
            Ok(current) => current,
            Err(error) => {
                tracing::error!(%error, dispatch_id = %dispatch.id, "failed to re-check work dispatch status");
                self.finish_active_slot(dispatch.id).await;
                return;
            }
        };
        if current.map(|d| d.status) != Some(WorkDispatchStatus::Running) {
            // Cancelled while running; do not overwrite status or post completion.
            self.finish_active_slot(dispatch.id).await;
            return;
        }

        let (final_status, summary, error_detail) = match outcome {
            Ok(reply) => {
                let summary = summarize_work_output(&reply, MAX_SUMMARY_CHARS);
                (WorkDispatchStatus::Done, summary, None)
            }
            Err(error) => {
                let detail = truncate_chars(error.trim(), 1000);
                let summary = format!("Worker failed: {detail}");
                (WorkDispatchStatus::Failed, summary, Some(detail))
            }
        };

        let result_message = match self
            .post_result_to_assistant(&dispatch, final_status, &summary)
            .await
        {
            Ok(msg) => Some(msg),
            Err(error) => {
                tracing::error!(
                    %error,
                    dispatch_id = %dispatch.id,
                    "failed to post work dispatch result to assistant direct channel"
                );
                None
            }
        };

        let result_message_id = result_message.as_ref().map(|m| m.id);
        match self
            .store
            .finish_work_dispatch(
                dispatch.id,
                final_status,
                Some(&summary),
                result_message_id,
                error_detail.as_deref(),
            )
            .await
        {
            Ok(Some(updated)) => {
                if let Some(ref message) = result_message {
                    self.deliveries.wait_until_ready().await;
                    if let Err(error) = self
                        .store
                        .enqueue_deliveries(message, &[dispatch.assistant_agent_id])
                        .await
                    {
                        tracing::error!(
                            %error,
                            dispatch_id = %dispatch.id,
                            "failed to enqueue assistant wakeup delivery"
                        );
                    } else {
                        self.deliveries.wake.notify_one();
                    }
                }
                self.emit_dispatch_updated(&updated).await;
            }
            Ok(None) => {
                // Lost race with cancel; nothing further to emit.
            }
            Err(error) => {
                tracing::error!(
                    %error,
                    dispatch_id = %dispatch.id,
                    "failed to finalize work dispatch row"
                );
            }
        }

        self.finish_active_slot(dispatch.id).await;
    }

    async fn run_worker_turn(&self, dispatch: &WorkDispatch) -> Result<String, String> {
        let worker = self
            .store
            .get_agent(dispatch.worker_agent_id)
            .await
            .map_err(|error| format!("failed to load worker agent: {error}"))?
            .ok_or_else(|| format!("worker agent {} not found", dispatch.worker_agent_id))?;

        let worker_channel = self
            .store
            .ensure_direct_channel_for_agent(worker.id)
            .await
            .map_err(|error| format!("failed to resolve worker direct channel: {error}"))?;

        let worker_message = self
            .store
            .append_message(worker_channel.id, None, MessageRole::User, &dispatch.brief)
            .await
            .map_err(|error| format!("failed to record worker brief message: {error}"))?;

        let reply = self
            .runtime
            .reply_with_options(
                &worker,
                &worker_message,
                ReplyOptions {
                    scope_tag: dispatch.source.clone(),
                    force_fresh: dispatch.session_mode == "fresh",
                    session_mode: Some(dispatch.session_mode.clone()),
                },
            )
            .await
            .map_err(|error| error.to_string())?;

        if let Err(error) = self
            .store
            .append_message(
                worker_channel.id,
                Some(worker.id),
                MessageRole::Assistant,
                &reply,
            )
            .await
        {
            tracing::warn!(
                %error,
                dispatch_id = %dispatch.id,
                "failed to persist worker reply message in worker direct channel"
            );
        }

        Ok(reply)
    }

    async fn post_result_to_assistant(
        &self,
        dispatch: &WorkDispatch,
        status: WorkDispatchStatus,
        summary: &str,
    ) -> Result<cocli_store::Message, cocli_store::StoreError> {
        let assistant_channel = self
            .store
            .ensure_direct_channel_for_agent(dispatch.assistant_agent_id)
            .await?;
        let content = format_assistant_result_message(dispatch, status, summary);
        self.store
            .append_message(
                assistant_channel.id,
                Some(dispatch.worker_agent_id),
                MessageRole::Assistant,
                &content,
            )
            .await
    }

    async fn finish_active_slot(&self, dispatch_id: Uuid) {
        self.active.lock().await.remove(&dispatch_id);
        self.wake.notify_one();
    }

    pub(crate) async fn cancel_dispatch(
        &self,
        dispatch_id: Uuid,
    ) -> Result<CancelWorkDispatchOutcome, ApiError> {
        self.wait_until_ready().await;
        let outcome = self.store.cancel_work_dispatch(dispatch_id).await?;
        match &outcome {
            CancelWorkDispatchOutcome::CancelledQueued(dispatch) => {
                self.emit_dispatch_updated(dispatch).await;
            }
            CancelWorkDispatchOutcome::CancelledRunning(dispatch) => {
                let entry = self.active.lock().await.remove(&dispatch_id);
                if let Some(entry) = entry {
                    entry.abort_handle.abort();
                }
                if self.runtime.cancel(dispatch.worker_agent_id).await.is_err() {
                    let _ = self.runtime.stop(dispatch.worker_agent_id).await;
                }
                self.emit_dispatch_updated(dispatch).await;
                self.wake.notify_one();
            }
            CancelWorkDispatchOutcome::NotFound | CancelWorkDispatchOutcome::AlreadyTerminal(_) => {
            }
        }
        Ok(outcome)
    }

    pub(crate) async fn notify_new_dispatch(&self, dispatch: &WorkDispatch) {
        self.wait_until_ready().await;
        self.emit_dispatch_updated(dispatch).await;
        self.wake.notify_one();
    }

    async fn emit_dispatch_updated(&self, dispatch: &WorkDispatch) {
        let channel_id = self
            .store
            .get_direct_channel_for_agent(dispatch.assistant_agent_id)
            .await
            .ok()
            .flatten()
            .map(|c| c.id);
        self.live_events
            .emit(LiveEvent::new(
                "work_dispatch_updated",
                channel_id,
                Some(dispatch.assistant_agent_id),
                dispatch.result_message_id,
                serde_json::json!({ "dispatch": dispatch }),
            ))
            .await;
    }
}

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/settings/assistant",
            get(get_assistant_setting).put(put_assistant_setting),
        )
        .route(
            "/api/work/dispatches",
            get(list_work_dispatches).post(create_work_dispatch),
        )
        .route("/api/work/dispatches/:dispatch_id", get(get_work_dispatch))
        .route(
            "/api/work/dispatches/:dispatch_id/cancel",
            post(cancel_work_dispatch),
        )
}

#[derive(Serialize)]
struct AssistantSettingResponse {
    assistant_agent_id: Option<Uuid>,
    agent: Option<Agent>,
}

#[derive(Deserialize)]
struct PutAssistantSettingRequest {
    assistant_agent_id: Option<Uuid>,
}

async fn get_assistant_setting(
    State(state): State<AppState>,
) -> Result<Json<AssistantSettingResponse>, ApiError> {
    let assistant_agent_id = state.store.assistant_agent_id().await?;
    let agent = match assistant_agent_id {
        Some(id) => state.store.get_agent(id).await?,
        None => None,
    };
    let resolved_id = agent.as_ref().map(|a| a.id);
    Ok(Json(AssistantSettingResponse {
        assistant_agent_id: resolved_id,
        agent,
    }))
}

async fn put_assistant_setting(
    State(state): State<AppState>,
    Json(request): Json<PutAssistantSettingRequest>,
) -> Result<Json<AssistantSettingResponse>, ApiError> {
    let agent = if let Some(id) = request.assistant_agent_id {
        let agent = require_agent(&state.store, id).await?;
        if agent.is_worker {
            return Err(ApiError::bad_request(
                "worker agent cannot be configured as the default assistant",
            ));
        }
        Some(agent)
    } else {
        None
    };
    let saved = state
        .store
        .set_assistant_agent_id(agent.as_ref().map(|a| a.id))
        .await?;
    Ok(Json(AssistantSettingResponse {
        assistant_agent_id: saved,
        agent,
    }))
}

#[derive(Deserialize)]
pub(crate) struct CreateWorkDispatchRequest {
    #[serde(default)]
    pub(crate) assistant_agent_id: Option<Uuid>,
    pub(crate) runtime: String,
    pub(crate) dir: String,
    pub(crate) brief: String,
    #[serde(default)]
    pub(crate) source: Option<String>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) permission_mode: Option<String>,
    #[serde(default)]
    pub(crate) session: Option<String>,
}

#[derive(Deserialize, Default)]
pub(crate) struct ListWorkDispatchesQuery {
    #[serde(default)]
    pub(crate) assistant_agent_id: Option<Uuid>,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default)]
    pub(crate) dir: Option<String>,
    #[serde(default)]
    pub(crate) limit: Option<i64>,
}

#[derive(Serialize)]
pub(crate) struct WorkDispatchesResponse {
    pub(crate) dispatches: Vec<WorkDispatch>,
}

async fn create_work_dispatch(
    State(state): State<AppState>,
    Json(request): Json<CreateWorkDispatchRequest>,
) -> Result<(StatusCode, Json<WorkDispatch>), ApiError> {
    let assistant_id = match request.assistant_agent_id {
        Some(id) => id,
        None => state
            .store
            .assistant_agent_id()
            .await?
            .ok_or_else(|| {
                ApiError::bad_request(
                    "assistant_agent_id is required when no default assistant is configured",
                )
            })?,
    };
    let dispatch = enqueue_work_dispatch(&state, assistant_id, &request).await?;
    Ok((StatusCode::CREATED, Json(dispatch)))
}

async fn list_work_dispatches(
    State(state): State<AppState>,
    Query(query): Query<ListWorkDispatchesQuery>,
) -> Result<Json<WorkDispatchesResponse>, ApiError> {
    let status = parse_work_status_filter(query.status.as_deref())?;
    let dir = query
        .dir
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(canonicalize_existing_or_keep);
    let dispatches = state
        .store
        .list_work_dispatches(WorkDispatchFilter {
            assistant_agent_id: query.assistant_agent_id,
            status,
            dir,
            limit: query.limit.unwrap_or(100),
        })
        .await?;
    Ok(Json(WorkDispatchesResponse { dispatches }))
}

async fn get_work_dispatch(
    State(state): State<AppState>,
    Path(dispatch_id): Path<Uuid>,
) -> Result<Json<WorkDispatch>, ApiError> {
    let dispatch = state
        .store
        .get_work_dispatch(dispatch_id)
        .await?
        .ok_or_else(|| ApiError::not_found("work dispatch not found"))?;
    Ok(Json(dispatch))
}

async fn cancel_work_dispatch(
    State(state): State<AppState>,
    Path(dispatch_id): Path<Uuid>,
) -> Result<Json<WorkDispatch>, ApiError> {
    match state.work.cancel_dispatch(dispatch_id).await? {
        CancelWorkDispatchOutcome::NotFound => Err(ApiError::not_found("work dispatch not found")),
        CancelWorkDispatchOutcome::AlreadyTerminal(dispatch)
        | CancelWorkDispatchOutcome::CancelledQueued(dispatch)
        | CancelWorkDispatchOutcome::CancelledRunning(dispatch) => Ok(Json(dispatch)),
    }
}

pub(crate) async fn bridge_dispatch_work(
    State(state): State<AppState>,
    Path(agent_id): Path<Uuid>,
    Json(request): Json<CreateWorkDispatchRequest>,
) -> Result<(StatusCode, Json<WorkDispatch>), ApiError> {
    let dispatch = enqueue_work_dispatch(&state, agent_id, &request).await?;
    Ok((StatusCode::CREATED, Json(dispatch)))
}

pub(crate) async fn bridge_list_work(
    State(state): State<AppState>,
    Path(agent_id): Path<Uuid>,
    Query(query): Query<ListWorkDispatchesQuery>,
) -> Result<Json<WorkDispatchesResponse>, ApiError> {
    let caller = require_agent(&state.store, agent_id).await?;
    if caller.is_worker {
        return Err(ApiError::forbidden(
            "worker agents cannot manage work dispatches",
        ));
    }
    let status = parse_work_status_filter(query.status.as_deref())?;
    let dispatches = state
        .store
        .list_work_dispatches(WorkDispatchFilter {
            assistant_agent_id: Some(agent_id),
            status,
            dir: None,
            limit: query.limit.unwrap_or(50),
        })
        .await?;
    Ok(Json(WorkDispatchesResponse { dispatches }))
}

pub(crate) async fn bridge_cancel_work(
    State(state): State<AppState>,
    Path((agent_id, dispatch_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<WorkDispatch>, ApiError> {
    let caller = require_agent(&state.store, agent_id).await?;
    if caller.is_worker {
        return Err(ApiError::forbidden(
            "worker agents cannot cancel work dispatches",
        ));
    }
    let existing = state
        .store
        .get_work_dispatch(dispatch_id)
        .await?
        .ok_or_else(|| ApiError::not_found("work dispatch not found"))?;
    if existing.assistant_agent_id != agent_id {
        return Err(ApiError::forbidden(
            "work dispatch does not belong to this agent",
        ));
    }
    match state.work.cancel_dispatch(dispatch_id).await? {
        CancelWorkDispatchOutcome::NotFound => Err(ApiError::not_found("work dispatch not found")),
        CancelWorkDispatchOutcome::AlreadyTerminal(dispatch)
        | CancelWorkDispatchOutcome::CancelledQueued(dispatch)
        | CancelWorkDispatchOutcome::CancelledRunning(dispatch) => Ok(Json(dispatch)),
    }
}

async fn enqueue_work_dispatch(
    state: &AppState,
    assistant_agent_id: Uuid,
    request: &CreateWorkDispatchRequest,
) -> Result<WorkDispatch, ApiError> {
    let assistant = require_agent(&state.store, assistant_agent_id).await?;
    if assistant.is_worker {
        return Err(ApiError::forbidden(
            "worker agents cannot dispatch further work (maximum dispatch depth is 1)",
        ));
    }
    let runtime_name = non_empty("runtime", &request.runtime)?;
    let dir_raw = non_empty("dir", &request.dir)?;
    let brief = non_empty("brief", &request.brief)?;

    let runtimes = state.runtime.list().await;
    let runtime = runtimes
        .iter()
        .find(|item| item.name == runtime_name)
        .ok_or_else(|| ApiError::bad_request(format!("unknown runtime: {runtime_name}")))?;
    if !runtime.installed {
        return Err(ApiError::bad_request(
            runtime
                .unavailable_reason
                .clone()
                .unwrap_or_else(|| format!("runtime is unavailable: {runtime_name}")),
        ));
    }

    let (validated_dir, permission_mode) = validate_agent_execution_config(
        runtime,
        Some(dir_raw),
        request.permission_mode.as_deref(),
    )?;
    let dir_str = validated_dir.ok_or_else(|| ApiError::bad_request("dir must not be empty"))?;
    let canonical_dir = canonicalize_existing_or_keep(&dir_str);

    let model = request
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let source = request
        .source
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let session_mode = parse_session_mode(request.session.as_deref())?;

    let worker = state
        .store
        .ensure_worker_agent(
            assistant.id,
            runtime_name,
            &canonical_dir,
            model,
            permission_mode.as_str(),
        )
        .await?;

    let dispatch = state
        .store
        .create_work_dispatch(NewWorkDispatch {
            assistant_agent_id: assistant.id,
            worker_agent_id: worker.id,
            runtime: runtime_name.to_owned(),
            dir: canonical_dir,
            brief: brief.to_owned(),
            source,
            permission_mode: permission_mode.as_str().to_owned(),
            session_mode,
        })
        .await?;

    state.work.notify_new_dispatch(&dispatch).await;
    Ok(dispatch)
}

fn parse_session_mode(raw: Option<&str>) -> Result<String, ApiError> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok("auto".to_owned()),
        Some(value) => match value.to_ascii_lowercase().as_str() {
            "auto" => Ok("auto".to_owned()),
            "fresh" => Ok("fresh".to_owned()),
            "reuse" => Ok("reuse".to_owned()),
            _ => Err(ApiError::bad_request(format!(
                "unsupported work dispatch session mode: {value} (expected auto, fresh, or reuse)"
            ))),
        },
    }
}

fn parse_work_status_filter(status: Option<&str>) -> Result<Option<WorkDispatchStatus>, ApiError> {
    match status.map(str::trim).filter(|value| !value.is_empty()) {
        None | Some("all") => Ok(None),
        Some(raw) => WorkDispatchStatus::parse(raw)
            .map(Some)
            .map_err(|_| ApiError::bad_request(format!("unsupported work dispatch status: {raw}"))),
    }
}

fn canonicalize_existing_or_keep(raw: &str) -> String {
    match std::fs::canonicalize(FsPath::new(raw)) {
        Ok(canonical) => canonical
            .to_str()
            .map(str::to_owned)
            .unwrap_or_else(|| raw.to_owned()),
        Err(_) => raw.to_owned(),
    }
}

fn summarize_work_output(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "(worker completed with no output)".to_owned();
    }
    truncate_chars(trimmed, max_chars)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

fn format_assistant_result_message(
    dispatch: &WorkDispatch,
    status: WorkDispatchStatus,
    summary: &str,
) -> String {
    let brief_preview = truncate_chars(
        &dispatch
            .brief
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        MAX_BRIEF_PREVIEW_CHARS,
    );
    let mut lines = vec![format!(
        "[work:{}] {} · {} · {}",
        dispatch.id,
        dispatch.runtime,
        dispatch.dir,
        status.as_str()
    )];
    if let Some(source) = dispatch.source.as_deref() {
        lines.push(format!("Source: {source}"));
    }
    lines.push(format!("Brief: {brief_preview}"));
    lines.push(String::new());
    lines.push(summary.to_owned());
    lines.join("\n")
}
