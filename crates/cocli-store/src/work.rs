use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx_core::query::query;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::row::Row;
use sqlx_sqlite::SqliteRow;
use uuid::Uuid;

use crate::{
    agent_row_from_sqlite, delivery_policy_for_status, insert_channel_agent_membership, Agent,
    AgentLifecycleStatus, AgentStatus, MembershipInsert, Store, StoreError,
};

/// Durable lifecycle state of one asynchronous work dispatch.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkDispatchStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl WorkDispatchStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "done" => Ok(Self::Done),
            "failed" => Ok(Self::Failed),
            "cancelled" | "canceled" => Ok(Self::Cancelled),
            other => Err(StoreError::InvalidValue {
                kind: "work dispatch status",
                value: other.to_owned(),
            }),
        }
    }

    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

/// One persisted asynchronous work dispatch record.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WorkDispatch {
    pub id: Uuid,
    pub assistant_agent_id: Uuid,
    pub worker_agent_id: Uuid,
    pub runtime: String,
    pub dir: String,
    pub brief: String,
    pub source: Option<String>,
    pub permission_mode: String,
    #[serde(rename = "session")]
    pub session_mode: String,
    pub status: WorkDispatchStatus,
    pub result_summary: Option<String>,
    pub result_message_id: Option<Uuid>,
    pub error_detail: Option<String>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// Inputs for creating one new work dispatch record.
#[derive(Clone, Debug)]
pub struct NewWorkDispatch {
    pub assistant_agent_id: Uuid,
    pub worker_agent_id: Uuid,
    pub runtime: String,
    pub dir: String,
    pub brief: String,
    pub source: Option<String>,
    pub permission_mode: String,
    pub session_mode: String,
}

/// Filter criteria for listing work dispatches.
#[derive(Clone, Debug, Default)]
pub struct WorkDispatchFilter {
    pub assistant_agent_id: Option<Uuid>,
    pub status: Option<WorkDispatchStatus>,
    pub dir: Option<String>,
    pub limit: i64,
}

/// Outcome of requesting cancellation of a work dispatch.
#[derive(Clone, Debug)]
pub enum CancelWorkDispatchOutcome {
    NotFound,
    AlreadyTerminal(WorkDispatch),
    CancelledQueued(WorkDispatch),
    CancelledRunning(WorkDispatch),
}

impl Store {
    /// Returns the installation-wide default assistant agent id, if configured.
    pub async fn assistant_agent_id(&self) -> Result<Option<Uuid>, StoreError> {
        let raw: Option<String> =
            query_scalar("SELECT assistant_agent_id FROM cocli_installation WHERE singleton = 1")
                .fetch_optional(&self.pool)
                .await?
                .flatten();
        match raw {
            Some(value) if !value.trim().is_empty() => {
                Uuid::parse_str(value.trim()).map(Some).map_err(|_| {
                    StoreError::InvalidValue {
                        kind: "assistant_agent_id",
                        value,
                    }
                })
            }
            _ => Ok(None),
        }
    }

    /// Sets (or clears) the installation-wide default assistant agent id.
    pub async fn set_assistant_agent_id(
        &self,
        agent_id: Option<Uuid>,
    ) -> Result<Option<Uuid>, StoreError> {
        if let Some(id) = agent_id {
            let agent = self.get_agent(id).await?;
            match agent {
                None => {
                    return Err(StoreError::InvalidValue {
                        kind: "assistant_agent_id",
                        value: id.to_string(),
                    });
                }
                Some(agent) if agent.is_worker => {
                    return Err(StoreError::InvalidValue {
                        kind: "assistant_agent_id",
                        value: format!("{id} (worker agent cannot be assistant)"),
                    });
                }
                Some(_) => {}
            }
        }
        let encoded = agent_id.map(|id| id.to_string());
        query("UPDATE cocli_installation SET assistant_agent_id = ? WHERE singleton = 1")
            .bind(encoded)
            .execute(&self.pool)
            .await?;
        Ok(agent_id)
    }

    /// Ensures a hidden worker agent exists for `(owner_agent_id, runtime, work_dir)`.
    ///
    /// Reuses an existing worker so subsequent dispatches to the same
    /// `(assistant, runtime, dir)` continue the same worker session.
    pub async fn ensure_worker_agent(
        &self,
        owner_agent_id: Uuid,
        runtime: &str,
        work_dir: &str,
        model: Option<&str>,
        permission_mode: &str,
    ) -> Result<Agent, StoreError> {
        let existing = query(
            "SELECT id, channel_id, name, description, instructions, runtime, model, work_dir, \
             permission_mode, is_worker, owner_agent_id, status, lifecycle_status, \
             created_by_agent_id, created_by_channel_id, created_at \
             FROM agents \
             WHERE is_worker = 1 AND owner_agent_id = ? AND runtime = ? AND work_dir = ? \
             ORDER BY created_at ASC LIMIT 1",
        )
        .bind(owner_agent_id)
        .bind(runtime)
        .bind(work_dir)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = existing {
            let worker = Agent::try_from(agent_row_from_sqlite(row)?)?;
            if worker.permission_mode != permission_mode
                || (model.is_some() && worker.model.as_deref() != model)
            {
                let next_model = model.or(worker.model.as_deref());
                query("UPDATE agents SET permission_mode = ?, model = ? WHERE id = ?")
                    .bind(permission_mode)
                    .bind(next_model)
                    .bind(worker.id)
                    .execute(&self.pool)
                    .await?;
                self.ensure_agent_bridge_token(worker.id).await?;
                return self
                    .get_agent(worker.id)
                    .await?
                    .ok_or_else(|| StoreError::InvalidValue {
                        kind: "worker agent",
                        value: worker.id.to_string(),
                    });
            }
            self.ensure_agent_bridge_token(worker.id).await?;
            return Ok(worker);
        }

        let direct_channel_id = Uuid::new_v4();
        let now = Utc::now();
        let dir_label = std::path::Path::new(work_dir)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("workspace");
        let worker = Agent {
            id: Uuid::new_v4(),
            channel_id: direct_channel_id,
            name: format!("worker:{runtime}:{dir_label}"),
            description: Some(format!("Hidden {runtime} worker for {work_dir}")),
            instructions: Some(
                "You are a focused execution worker dispatched by an assistant agent. \
                 Complete the requested task inside your working directory and reply with a concise, factual summary of what you did, what you verified, and any blockers. \
                 Do not dispatch further work."
                    .to_owned(),
            ),
            runtime: runtime.to_owned(),
            model: model.map(str::to_owned),
            work_dir: Some(work_dir.to_owned()),
            permission_mode: permission_mode.to_owned(),
            is_worker: true,
            owner_agent_id: Some(owner_agent_id),
            status: AgentStatus::Running,
            lifecycle_status: AgentLifecycleStatus::Active,
            created_by_agent_id: Some(owner_agent_id),
            created_by_channel_id: None,
            created_at: now,
        };

        let mut tx = self.pool.begin().await?;
        query(
            "INSERT INTO channels \
             (id, name, description, goal, kind, is_system, direct_agent_id, created_by_agent_id, \
              created_by_channel_id, created_at) VALUES (?, ?, NULL, NULL, 'direct', 1, NULL, ?, NULL, ?)",
        )
        .bind(direct_channel_id)
        .bind(format!("worker:{}", worker.id))
        .bind(Some(owner_agent_id))
        .bind(now)
        .execute(&mut *tx)
        .await?;

        query(
            "INSERT INTO agents \
             (id, channel_id, name, description, instructions, runtime, model, work_dir, \
              permission_mode, is_worker, owner_agent_id, status, lifecycle_status, \
              created_by_agent_id, created_by_channel_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?)",
        )
        .bind(worker.id)
        .bind(worker.channel_id)
        .bind(&worker.name)
        .bind(&worker.description)
        .bind(&worker.instructions)
        .bind(&worker.runtime)
        .bind(&worker.model)
        .bind(&worker.work_dir)
        .bind(&worker.permission_mode)
        .bind(worker.owner_agent_id)
        .bind(worker.status.as_str())
        .bind(worker.lifecycle_status.as_str())
        .bind(worker.created_by_agent_id)
        .bind(worker.created_by_channel_id)
        .bind(worker.created_at)
        .execute(&mut *tx)
        .await?;

        insert_channel_agent_membership(
            &mut tx,
            MembershipInsert {
                channel_id: direct_channel_id,
                agent_id: worker.id,
                role: Some("worker"),
                delivery_policy: delivery_policy_for_status(worker.status),
                joined_at: now,
                created_by_agent_id: Some(owner_agent_id),
                created_by_channel_id: None,
            },
        )
        .await?;

        query("UPDATE channels SET direct_agent_id = ? WHERE id = ?")
            .bind(worker.id)
            .bind(direct_channel_id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        self.ensure_agent_bridge_token(worker.id).await?;
        Ok(worker)
    }

    /// Inserts a new queued work dispatch record.
    pub async fn create_work_dispatch(
        &self,
        input: NewWorkDispatch,
    ) -> Result<WorkDispatch, StoreError> {
        let session_mode = normalized_session_mode(&input.session_mode);
        let dispatch = WorkDispatch {
            id: Uuid::new_v4(),
            assistant_agent_id: input.assistant_agent_id,
            worker_agent_id: input.worker_agent_id,
            runtime: input.runtime,
            dir: input.dir,
            brief: input.brief,
            source: input.source,
            permission_mode: input.permission_mode,
            session_mode,
            status: WorkDispatchStatus::Queued,
            result_summary: None,
            result_message_id: None,
            error_detail: None,
            created_at: Utc::now(),
            started_at: None,
            finished_at: None,
        };
        query(
            "INSERT INTO work_dispatches \
             (id, assistant_agent_id, worker_agent_id, runtime, dir, brief, source, \
              permission_mode, session_mode, status, result_summary, result_message_id, error_detail, \
              created_at, started_at, finished_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, ?, NULL, NULL)",
        )
        .bind(dispatch.id)
        .bind(dispatch.assistant_agent_id)
        .bind(dispatch.worker_agent_id)
        .bind(&dispatch.runtime)
        .bind(&dispatch.dir)
        .bind(&dispatch.brief)
        .bind(&dispatch.source)
        .bind(&dispatch.permission_mode)
        .bind(&dispatch.session_mode)
        .bind(dispatch.status.as_str())
        .bind(dispatch.created_at)
        .execute(&self.pool)
        .await?;
        Ok(dispatch)
    }

    /// Returns one work dispatch by id.
    pub async fn get_work_dispatch(
        &self,
        dispatch_id: Uuid,
    ) -> Result<Option<WorkDispatch>, StoreError> {
        let row = query(
            "SELECT id, assistant_agent_id, worker_agent_id, runtime, dir, brief, source, \
             permission_mode, session_mode, status, result_summary, result_message_id, error_detail, \
             created_at, started_at, finished_at \
             FROM work_dispatches WHERE id = ?",
        )
        .bind(dispatch_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(work_dispatch_from_row).transpose()
    }

    /// Lists recent finished work dispatches for a `(worker_agent_id, source)` slot, newest first.
    pub async fn list_recent_worker_dispatches_for_source(
        &self,
        worker_agent_id: Uuid,
        source: &str,
        limit: i64,
    ) -> Result<Vec<WorkDispatch>, StoreError> {
        let rows = query(
            "SELECT id, assistant_agent_id, worker_agent_id, runtime, dir, brief, source, \
             permission_mode, session_mode, status, result_summary, result_message_id, error_detail, \
             created_at, started_at, finished_at \
             FROM work_dispatches \
             WHERE worker_agent_id = ? AND source = ? AND status IN ('done', 'failed', 'cancelled') \
             ORDER BY created_at DESC, id DESC \
             LIMIT ?",
        )
        .bind(worker_agent_id)
        .bind(source)
        .bind(limit.clamp(1, 20))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(work_dispatch_from_row).collect()
    }

    /// Lists work dispatches matching the filter, newest first.
    pub async fn list_work_dispatches(
        &self,
        filter: WorkDispatchFilter,
    ) -> Result<Vec<WorkDispatch>, StoreError> {
        let limit = if filter.limit <= 0 {
            100
        } else {
            filter.limit.min(500)
        };
        let status_str = filter.status.map(WorkDispatchStatus::as_str);
        let rows = query(
            "SELECT id, assistant_agent_id, worker_agent_id, runtime, dir, brief, source, \
             permission_mode, session_mode, status, result_summary, result_message_id, error_detail, \
             created_at, started_at, finished_at \
             FROM work_dispatches \
             WHERE (? IS NULL OR assistant_agent_id = ?) \
               AND (? IS NULL OR status = ?) \
               AND (? IS NULL OR dir = ?) \
             ORDER BY created_at DESC, id DESC \
             LIMIT ?",
        )
        .bind(filter.assistant_agent_id)
        .bind(filter.assistant_agent_id)
        .bind(status_str)
        .bind(status_str)
        .bind(&filter.dir)
        .bind(&filter.dir)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(work_dispatch_from_row).collect()
    }

    /// Atomically claims the oldest queued dispatch whose `dir` and `worker_agent_id`
    /// have no currently running dispatch.
    pub async fn claim_next_work_dispatch(&self) -> Result<Option<WorkDispatch>, StoreError> {
        let mut tx = self.pool.begin().await?;
        let candidate_id: Option<Uuid> = query_scalar(
            "SELECT w.id FROM work_dispatches w \
             WHERE w.status = 'queued' \
               AND NOT EXISTS ( \
                 SELECT 1 FROM work_dispatches r \
                 WHERE r.status = 'running' \
                   AND (r.dir = w.dir OR r.worker_agent_id = w.worker_agent_id) \
               ) \
             ORDER BY w.created_at ASC, w.id ASC \
             LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await?;

        let Some(dispatch_id) = candidate_id else {
            tx.commit().await?;
            return Ok(None);
        };

        let now = Utc::now();
        let updated = query(
            "UPDATE work_dispatches SET status = 'running', started_at = ? \
             WHERE id = ? AND status = 'queued'",
        )
        .bind(now)
        .bind(dispatch_id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            tx.commit().await?;
            return Ok(None);
        }

        let row = query(
            "SELECT id, assistant_agent_id, worker_agent_id, runtime, dir, brief, source, \
             permission_mode, session_mode, status, result_summary, result_message_id, error_detail, \
             created_at, started_at, finished_at \
             FROM work_dispatches WHERE id = ?",
        )
        .bind(dispatch_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        work_dispatch_from_row(row).map(Some)
    }

    /// Completes a running work dispatch as `done` or `failed`.
    ///
    /// Returns `Ok(None)` if the dispatch was already cancelled or otherwise
    /// no longer in `running` state.
    pub async fn finish_work_dispatch(
        &self,
        dispatch_id: Uuid,
        status: WorkDispatchStatus,
        result_summary: Option<&str>,
        result_message_id: Option<Uuid>,
        error_detail: Option<&str>,
    ) -> Result<Option<WorkDispatch>, StoreError> {
        let now = Utc::now();
        let updated = query(
            "UPDATE work_dispatches \
             SET status = ?, result_summary = ?, result_message_id = ?, error_detail = ?, finished_at = ? \
             WHERE id = ? AND status = 'running'",
        )
        .bind(status.as_str())
        .bind(result_summary)
        .bind(result_message_id)
        .bind(error_detail)
        .bind(now)
        .bind(dispatch_id)
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() == 0 {
            return Ok(None);
        }
        self.get_work_dispatch(dispatch_id).await
    }

    /// Cancels a `queued` or `running` work dispatch.
    pub async fn cancel_work_dispatch(
        &self,
        dispatch_id: Uuid,
    ) -> Result<CancelWorkDispatchOutcome, StoreError> {
        let mut tx = self.pool.begin().await?;
        let existing = query(
            "SELECT id, assistant_agent_id, worker_agent_id, runtime, dir, brief, source, \
             permission_mode, session_mode, status, result_summary, result_message_id, error_detail, \
             created_at, started_at, finished_at \
             FROM work_dispatches WHERE id = ?",
        )
        .bind(dispatch_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = existing else {
            tx.commit().await?;
            return Ok(CancelWorkDispatchOutcome::NotFound);
        };
        let dispatch = work_dispatch_from_row(row)?;
        if dispatch.status.is_terminal() {
            tx.commit().await?;
            return Ok(CancelWorkDispatchOutcome::AlreadyTerminal(dispatch));
        }
        let was_running = dispatch.status == WorkDispatchStatus::Running;
        let now = Utc::now();
        query(
            "UPDATE work_dispatches SET status = 'cancelled', finished_at = ? \
             WHERE id = ? AND status IN ('queued', 'running')",
        )
        .bind(now)
        .bind(dispatch_id)
        .execute(&mut *tx)
        .await?;
        let updated_row = query(
            "SELECT id, assistant_agent_id, worker_agent_id, runtime, dir, brief, source, \
             permission_mode, session_mode, status, result_summary, result_message_id, error_detail, \
             created_at, started_at, finished_at \
             FROM work_dispatches WHERE id = ?",
        )
        .bind(dispatch_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        let updated = work_dispatch_from_row(updated_row)?;
        if was_running {
            Ok(CancelWorkDispatchOutcome::CancelledRunning(updated))
        } else {
            Ok(CancelWorkDispatchOutcome::CancelledQueued(updated))
        }
    }

    /// Marks any dispatches left in `running` state from a previous process as `failed`.
    /// Queued dispatches remain queued so they run after restart.
    pub async fn fail_stale_running_work_dispatches(
        &self,
        reason: &str,
    ) -> Result<Vec<WorkDispatch>, StoreError> {
        // Single write statement: avoids read-then-write lock upgrade failures
        // (SQLITE_BUSY) racing other startup writers.
        let rows = query(
            "UPDATE work_dispatches \
             SET status = 'failed', error_detail = ?, finished_at = ? \
             WHERE status = 'running' \
             RETURNING id, assistant_agent_id, worker_agent_id, runtime, dir, brief, source, \
             permission_mode, session_mode, status, result_summary, result_message_id, error_detail, \
             created_at, started_at, finished_at",
        )
        .bind(reason)
        .bind(Utc::now())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(work_dispatch_from_row).collect()
    }
}

fn normalized_session_mode(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fresh" => "fresh".to_owned(),
        "reuse" => "reuse".to_owned(),
        _ => "auto".to_owned(),
    }
}

fn work_dispatch_from_row(row: SqliteRow) -> Result<WorkDispatch, StoreError> {
    let status_raw: String = row.try_get("status")?;
    let session_mode: String = row.try_get("session_mode")?;
    Ok(WorkDispatch {
        id: row.try_get("id")?,
        assistant_agent_id: row.try_get("assistant_agent_id")?,
        worker_agent_id: row.try_get("worker_agent_id")?,
        runtime: row.try_get("runtime")?,
        dir: row.try_get("dir")?,
        brief: row.try_get("brief")?,
        source: row.try_get("source")?,
        permission_mode: row.try_get("permission_mode")?,
        session_mode,
        status: WorkDispatchStatus::parse(&status_raw)?,
        result_summary: row.try_get("result_summary")?,
        result_message_id: row.try_get("result_message_id")?,
        error_detail: row.try_get("error_detail")?,
        created_at: row.try_get("created_at")?,
        started_at: row.try_get("started_at")?,
        finished_at: row.try_get("finished_at")?,
    })
}
