use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx_core::query::query;
use sqlx_core::row::Row;
use sqlx_sqlite::SqliteRow;
use uuid::Uuid;

use crate::{Store, StoreError};

/// Lifecycle state of one persisted `(agent_id, scope_key)` CLI session binding.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionBindingStatus {
    Active,
    Parked,
    Retired,
}

impl SessionBindingStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Parked => "parked",
            Self::Retired => "retired",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" => Ok(Self::Active),
            "parked" => Ok(Self::Parked),
            "retired" => Ok(Self::Retired),
            other => Err(StoreError::InvalidValue {
                kind: "session binding status",
                value: other.to_owned(),
            }),
        }
    }
}

/// Persisted mapping between an abstract agent scope and its underlying CLI session.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct AgentSessionBinding {
    pub agent_id: Uuid,
    pub scope_key: String,
    pub active_session_row_id: Option<Uuid>,
    pub cli_session_id: Option<String>,
    pub config_digest: Option<String>,
    pub last_scope_tag: Option<String>,
    pub status: SessionBindingStatus,
    pub turn_count: u32,
    pub last_context_pct: Option<u8>,
    pub consecutive_failures: u32,
    pub tainted: bool,
    pub pending_rotate_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_active_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Inputs for creating or updating one session binding row.
#[derive(Clone, Debug)]
pub struct UpsertSessionBinding {
    pub agent_id: Uuid,
    pub scope_key: String,
    pub active_session_row_id: Option<Uuid>,
    pub cli_session_id: Option<String>,
    pub config_digest: Option<String>,
    pub last_scope_tag: Option<String>,
    pub status: SessionBindingStatus,
    pub turn_count: u32,
    pub last_context_pct: Option<u8>,
    pub consecutive_failures: u32,
    pub tainted: bool,
    pub pending_rotate_reason: Option<String>,
}

/// Summary of startup session binding reconciliation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionReconciliationReport {
    pub retired_interrupted: u64,
    pub parked_idle: u64,
}

const SELECT_COLUMNS: &str = "agent_id, scope_key, active_session_row_id, cli_session_id, \
    config_digest, last_scope_tag, status, turn_count, last_context_pct, \
    consecutive_failures, tainted, pending_rotate_reason, created_at, last_active_at, updated_at";

impl Store {
    /// Returns the persisted session binding for `(agent_id, scope_key)`, if present.
    pub async fn get_session_binding(
        &self,
        agent_id: Uuid,
        scope_key: &str,
    ) -> Result<Option<AgentSessionBinding>, StoreError> {
        let statement = format!(
            "SELECT {SELECT_COLUMNS} FROM agent_session_bindings WHERE agent_id = ? AND scope_key = ?"
        );
        let row = query(&statement)
            .bind(agent_id)
            .bind(scope_key)
            .fetch_optional(&self.pool)
            .await?;
        row.map(session_binding_from_row).transpose()
    }

    /// Lists all persisted session bindings for an agent, most recently active first.
    pub async fn list_agent_session_bindings(
        &self,
        agent_id: Uuid,
    ) -> Result<Vec<AgentSessionBinding>, StoreError> {
        let statement = format!(
            "SELECT {SELECT_COLUMNS} FROM agent_session_bindings \
             WHERE agent_id = ? ORDER BY last_active_at DESC, scope_key ASC"
        );
        let rows = query(&statement).bind(agent_id).fetch_all(&self.pool).await?;
        rows.into_iter().map(session_binding_from_row).collect()
    }

    /// Inserts or updates a session binding for `(agent_id, scope_key)`.
    ///
    /// When transitioning out of `retired` into an active/parked binding,
    /// `created_at` resets to the new session's start timestamp.
    pub async fn upsert_session_binding(
        &self,
        input: UpsertSessionBinding,
    ) -> Result<AgentSessionBinding, StoreError> {
        let now = Utc::now();
        let active_session_row_id = input.active_session_row_id.map(|id| id.to_string());
        let last_context_pct = input.last_context_pct.map(i64::from);
        let statement = format!(
            "INSERT INTO agent_session_bindings \
             (agent_id, scope_key, active_session_row_id, cli_session_id, config_digest, \
              last_scope_tag, status, turn_count, last_context_pct, consecutive_failures, \
              tainted, pending_rotate_reason, created_at, last_active_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(agent_id, scope_key) DO UPDATE SET \
               active_session_row_id = excluded.active_session_row_id, \
               cli_session_id = excluded.cli_session_id, \
               config_digest = excluded.config_digest, \
               last_scope_tag = excluded.last_scope_tag, \
               status = excluded.status, \
               turn_count = excluded.turn_count, \
               last_context_pct = excluded.last_context_pct, \
               consecutive_failures = excluded.consecutive_failures, \
               tainted = excluded.tainted, \
               pending_rotate_reason = excluded.pending_rotate_reason, \
               created_at = CASE \
                 WHEN agent_session_bindings.status = 'retired' AND excluded.status != 'retired' \
                 THEN excluded.created_at \
                 ELSE agent_session_bindings.created_at \
               END, \
               last_active_at = excluded.last_active_at, \
               updated_at = excluded.updated_at \
             RETURNING {SELECT_COLUMNS}"
        );
        let row = query(&statement)
            .bind(input.agent_id)
            .bind(&input.scope_key)
            .bind(active_session_row_id)
            .bind(&input.cli_session_id)
            .bind(&input.config_digest)
            .bind(&input.last_scope_tag)
            .bind(input.status.as_str())
            .bind(i64::from(input.turn_count))
            .bind(last_context_pct)
            .bind(i64::from(input.consecutive_failures))
            .bind(i64::from(input.tainted))
            .bind(&input.pending_rotate_reason)
            .bind(now)
            .bind(now)
            .bind(now)
            .fetch_one(&self.pool)
            .await?;
        session_binding_from_row(row)
    }

    /// Updates `cli_session_id` (and optionally `active_session_row_id`) for a non-retired binding.
    pub async fn update_session_binding_identity(
        &self,
        agent_id: Uuid,
        scope_key: &str,
        cli_session_id: Option<&str>,
        active_session_row_id: Option<Uuid>,
    ) -> Result<Option<AgentSessionBinding>, StoreError> {
        let now = Utc::now();
        let row_id = active_session_row_id.map(|id| id.to_string());
        let statement = format!(
            "UPDATE agent_session_bindings \
             SET cli_session_id = COALESCE(?, cli_session_id), \
                 active_session_row_id = COALESCE(?, active_session_row_id), \
                 updated_at = ? \
             WHERE agent_id = ? AND scope_key = ? AND status != 'retired' \
             RETURNING {SELECT_COLUMNS}"
        );
        let row = query(&statement)
            .bind(cli_session_id)
            .bind(row_id)
            .bind(now)
            .bind(agent_id)
            .bind(scope_key)
            .fetch_optional(&self.pool)
            .await?;
        row.map(session_binding_from_row).transpose()
    }

    /// Parks an active session binding while preserving `cli_session_id` for future `--resume`.
    pub async fn park_session_binding(
        &self,
        agent_id: Uuid,
        scope_key: &str,
    ) -> Result<Option<AgentSessionBinding>, StoreError> {
        let now = Utc::now();
        let statement = format!(
            "UPDATE agent_session_bindings \
             SET status = 'parked', active_session_row_id = NULL, updated_at = ? \
             WHERE agent_id = ? AND scope_key = ? AND status = 'active' \
             RETURNING {SELECT_COLUMNS}"
        );
        let row = query(&statement)
            .bind(now)
            .bind(agent_id)
            .bind(scope_key)
            .fetch_optional(&self.pool)
            .await?;
        if let Some(row) = row {
            return session_binding_from_row(row).map(Some);
        }
        self.get_session_binding(agent_id, scope_key).await
    }

    /// Retires a session binding so the next delivery cold-starts a fresh CLI session.
    pub async fn retire_session_binding(
        &self,
        agent_id: Uuid,
        scope_key: &str,
        reason: &str,
    ) -> Result<Option<AgentSessionBinding>, StoreError> {
        let now = Utc::now();
        let statement = format!(
            "UPDATE agent_session_bindings \
             SET status = 'retired', active_session_row_id = NULL, \
                 pending_rotate_reason = ?, updated_at = ? \
             WHERE agent_id = ? AND scope_key = ? \
             RETURNING {SELECT_COLUMNS}"
        );
        let row = query(&statement)
            .bind(reason)
            .bind(now)
            .bind(agent_id)
            .bind(scope_key)
            .fetch_optional(&self.pool)
            .await?;
        row.map(session_binding_from_row).transpose()
    }

    /// Updates turn counters, context pressure, failure streak, and optional pending rotation.
    pub async fn mark_session_binding_turn_outcome(
        &self,
        agent_id: Uuid,
        scope_key: &str,
        failed: bool,
        context_pct: Option<u8>,
        pending_rotate_reason: Option<&str>,
    ) -> Result<Option<AgentSessionBinding>, StoreError> {
        let now = Utc::now();
        let pct_i64 = context_pct.map(i64::from);
        let statement = format!(
            "UPDATE agent_session_bindings \
             SET turn_count = turn_count + 1, \
                 consecutive_failures = CASE WHEN ? THEN consecutive_failures + 1 ELSE 0 END, \
                 last_context_pct = COALESCE(?, last_context_pct), \
                 tainted = CASE \
                   WHEN ? AND EXISTS (SELECT 1 FROM agents WHERE id = ? AND is_worker = 1) THEN 1 \
                   ELSE tainted \
                 END, \
                 pending_rotate_reason = COALESCE(?, pending_rotate_reason), \
                 last_active_at = ?, \
                 updated_at = ? \
             WHERE agent_id = ? AND scope_key = ? \
             RETURNING {SELECT_COLUMNS}"
        );
        let row = query(&statement)
            .bind(failed)
            .bind(pct_i64)
            .bind(failed)
            .bind(agent_id)
            .bind(pending_rotate_reason)
            .bind(now)
            .bind(now)
            .bind(agent_id)
            .bind(scope_key)
            .fetch_optional(&self.pool)
            .await?;
        row.map(session_binding_from_row).transpose()
    }

    /// Reconciles persisted session bindings and open `agent_sessions` at server startup.
    ///
    /// - Sessions that were mid-turn when the previous process died (an `in_flight`
    ///   delivery with `accepted_at IS NOT NULL` or a `running` work dispatch) are
    ///   marked `process_restart_interrupted` in `agent_sessions` and `retired` +
    ///   `tainted = 1` in `agent_session_bindings`.
    /// - Clean idle `active` bindings are parked (`status = 'parked'`) with their
    ///   `cli_session_id` preserved for future `--resume`, and their stale OS
    ///   process rows in `agent_sessions` are closed as `process_restart`.
    pub async fn reconcile_session_bindings_on_startup(
        &self,
    ) -> Result<SessionReconciliationReport, StoreError> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;

        query(
            "UPDATE agent_sessions \
             SET end_reason = 'process_restart_interrupted', ended_at = ? \
             WHERE ended_at IS NULL \
               AND ( \
                 EXISTS ( \
                   SELECT 1 FROM delivery_queue dq \
                   WHERE dq.agent_id = agent_sessions.agent_id \
                     AND dq.state = 'in_flight' \
                     AND dq.accepted_at IS NOT NULL \
                 ) \
                 OR EXISTS ( \
                   SELECT 1 FROM work_dispatches wd \
                   WHERE wd.worker_agent_id = agent_sessions.agent_id \
                     AND wd.status = 'running' \
                 ) \
               )",
        )
        .bind(now)
        .execute(&mut *tx)
        .await?;

        let retired = query(
            "UPDATE agent_session_bindings \
             SET status = 'retired', \
                 tainted = 1, \
                 pending_rotate_reason = COALESCE(pending_rotate_reason, 'tainted'), \
                 active_session_row_id = NULL, \
                 updated_at = ? \
             WHERE status = 'active' \
               AND ( \
                 EXISTS ( \
                   SELECT 1 FROM delivery_queue dq \
                   WHERE dq.agent_id = agent_session_bindings.agent_id \
                     AND dq.state = 'in_flight' \
                     AND dq.accepted_at IS NOT NULL \
                 ) \
                 OR EXISTS ( \
                   SELECT 1 FROM work_dispatches wd \
                   WHERE wd.worker_agent_id = agent_session_bindings.agent_id \
                     AND wd.status = 'running' \
                 ) \
               )",
        )
        .bind(now)
        .execute(&mut *tx)
        .await?;

        let parked = query(
            "UPDATE agent_session_bindings \
             SET status = 'parked', \
                 active_session_row_id = NULL, \
                 updated_at = ? \
             WHERE status = 'active'",
        )
        .bind(now)
        .execute(&mut *tx)
        .await?;

        query(
            "UPDATE agent_sessions \
             SET end_reason = 'process_restart', ended_at = ? \
             WHERE ended_at IS NULL",
        )
        .bind(now)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(SessionReconciliationReport {
            retired_interrupted: retired.rows_affected(),
            parked_idle: parked.rows_affected(),
        })
    }
}

fn session_binding_from_row(row: SqliteRow) -> Result<AgentSessionBinding, StoreError> {
    let status_raw: String = row.try_get("status")?;
    let active_row_raw: Option<String> = row.try_get("active_session_row_id")?;
    let active_session_row_id = match active_row_raw {
        Some(raw) if !raw.trim().is_empty() => {
            Some(Uuid::parse_str(raw.trim()).map_err(|_| StoreError::InvalidValue {
                kind: "active_session_row_id",
                value: raw,
            })?)
        }
        _ => None,
    };
    let turn_count: i64 = row.try_get("turn_count")?;
    let last_context_pct: Option<i64> = row.try_get("last_context_pct")?;
    let consecutive_failures: i64 = row.try_get("consecutive_failures")?;
    let tainted: i64 = row.try_get("tainted")?;

    Ok(AgentSessionBinding {
        agent_id: row.try_get("agent_id")?,
        scope_key: row.try_get("scope_key")?,
        active_session_row_id,
        cli_session_id: row.try_get("cli_session_id")?,
        config_digest: row.try_get("config_digest")?,
        last_scope_tag: row.try_get("last_scope_tag")?,
        status: SessionBindingStatus::parse(&status_raw)?,
        turn_count: u32::try_from(turn_count.max(0)).unwrap_or(u32::MAX),
        last_context_pct: last_context_pct.map(|pct| pct.clamp(0, 100) as u8),
        consecutive_failures: u32::try_from(consecutive_failures.max(0)).unwrap_or(u32::MAX),
        tainted: tainted != 0,
        pending_rotate_reason: row.try_get("pending_rotate_reason")?,
        created_at: row.try_get("created_at")?,
        last_active_at: row.try_get("last_active_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentStatus, NewWorkDispatch};

    #[tokio::test]
    async fn session_bindings_crud_and_turn_outcome_work() {
        let store = Store::in_memory().await.expect("store");
        let channel = store.create_channel("chat").await.expect("channel");
        let agent = store
            .create_agent(channel.id, "chief", "claude", None, AgentStatus::Running)
            .await
            .expect("agent");

        assert!(store
            .get_session_binding(agent.id, "chat")
            .await
            .expect("query")
            .is_none());

        let row_id = Uuid::new_v4();
        let created = store
            .upsert_session_binding(UpsertSessionBinding {
                agent_id: agent.id,
                scope_key: "chat".to_owned(),
                active_session_row_id: Some(row_id),
                cli_session_id: Some("cli-1".to_owned()),
                config_digest: Some("digest-1".to_owned()),
                last_scope_tag: None,
                status: SessionBindingStatus::Active,
                turn_count: 0,
                last_context_pct: None,
                consecutive_failures: 0,
                tainted: false,
                pending_rotate_reason: None,
            })
            .await
            .expect("upsert");
        assert_eq!(created.status, SessionBindingStatus::Active);
        assert_eq!(created.cli_session_id.as_deref(), Some("cli-1"));
        assert_eq!(created.active_session_row_id, Some(row_id));

        let after_ok = store
            .mark_session_binding_turn_outcome(agent.id, "chat", false, Some(42), None)
            .await
            .expect("turn outcome")
            .expect("binding exists");
        assert_eq!(after_ok.turn_count, 1);
        assert_eq!(after_ok.last_context_pct, Some(42));
        assert_eq!(after_ok.consecutive_failures, 0);
        assert!(!after_ok.tainted);

        let after_fail = store
            .mark_session_binding_turn_outcome(
                agent.id,
                "chat",
                true,
                None,
                Some("context_pressure"),
            )
            .await
            .expect("turn fail")
            .expect("binding exists");
        assert_eq!(after_fail.turn_count, 2);
        assert_eq!(after_fail.consecutive_failures, 1);
        assert_eq!(after_fail.last_context_pct, Some(42));
        assert_eq!(
            after_fail.pending_rotate_reason.as_deref(),
            Some("context_pressure")
        );
        assert!(!after_fail.tainted);

        let parked = store
            .park_session_binding(agent.id, "chat")
            .await
            .expect("park")
            .expect("binding");
        assert_eq!(parked.status, SessionBindingStatus::Parked);
        assert_eq!(parked.cli_session_id.as_deref(), Some("cli-1"));
        assert!(parked.active_session_row_id.is_none());

        let retired = store
            .retire_session_binding(agent.id, "chat", "explicit_reset")
            .await
            .expect("retire")
            .expect("binding");
        assert_eq!(retired.status, SessionBindingStatus::Retired);
        assert_eq!(
            retired.pending_rotate_reason.as_deref(),
            Some("explicit_reset")
        );
    }

    #[tokio::test]
    async fn reconcile_session_bindings_grades_interrupted_vs_idle_sessions() {
        let store = Store::in_memory().await.expect("store");
        let channel = store.create_channel("main").await.expect("channel");
        let idle_agent = store
            .create_agent(channel.id, "idle-bot", "claude", None, AgentStatus::Running)
            .await
            .expect("idle agent");
        let busy_agent = store
            .create_agent(channel.id, "busy-bot", "claude", None, AgentStatus::Running)
            .await
            .expect("busy agent");
        let worker = store
            .ensure_worker_agent(busy_agent.id, "codex", "/tmp", None, "accept_edits")
            .await
            .expect("worker");

        // Open OS session rows for all three.
        let idle_sess = store
            .create_agent_session(
                idle_agent.id,
                Some(channel.id),
                "cli-idle",
                Some("launch-idle"),
                None,
                "chat",
                Utc::now(),
            )
            .await
            .expect("idle session");
        let busy_sess = store
            .create_agent_session(
                busy_agent.id,
                Some(channel.id),
                "cli-busy",
                Some("launch-busy"),
                None,
                "chat",
                Utc::now(),
            )
            .await
            .expect("busy session");
        let worker_sess = store
            .create_agent_session(
                worker.id,
                None,
                "cli-worker",
                Some("launch-worker"),
                None,
                "chat",
                Utc::now(),
            )
            .await
            .expect("worker session");

        for (agent_id, scope_key, row_id, cli_id) in [
            (idle_agent.id, "chat", idle_sess.id, "cli-idle"),
            (busy_agent.id, "chat", busy_sess.id, "cli-busy"),
            (worker.id, "work:repo-a", worker_sess.id, "cli-worker"),
        ] {
            store
                .upsert_session_binding(UpsertSessionBinding {
                    agent_id,
                    scope_key: scope_key.to_owned(),
                    active_session_row_id: Some(row_id),
                    cli_session_id: Some(cli_id.to_owned()),
                    config_digest: Some("d".to_owned()),
                    last_scope_tag: None,
                    status: SessionBindingStatus::Active,
                    turn_count: 1,
                    last_context_pct: Some(20),
                    consecutive_failures: 0,
                    tainted: false,
                    pending_rotate_reason: None,
                })
                .await
                .expect("binding");
        }

        // Simulate busy_agent having accepted an in-flight delivery before crash.
        let msg = store
            .append_message(channel.id, None, crate::MessageRole::User, "hello")
            .await
            .expect("message");
        let deliveries = store
            .enqueue_deliveries(&msg, &[busy_agent.id])
            .await
            .expect("enqueue");
        let reserved = store
            .reserve_delivery(deliveries[0].id, 3, Utc::now())
            .await
            .expect("reserve")
            .expect("reserved");
        store
            .mark_delivery_accepted(reserved.id)
            .await
            .expect("accept");

        // Simulate worker having a running work dispatch before crash.
        let dispatch = store
            .create_work_dispatch(NewWorkDispatch {
                assistant_agent_id: busy_agent.id,
                worker_agent_id: worker.id,
                runtime: "codex".to_owned(),
                dir: "/tmp".to_owned(),
                brief: "fix bug".to_owned(),
                source: Some("repo-a".to_owned()),
                permission_mode: "accept_edits".to_owned(),
                session_mode: "auto".to_owned(),
            })
            .await
            .expect("dispatch");
        let claimed = store
            .claim_next_work_dispatch()
            .await
            .expect("claim")
            .expect("claimed");
        assert_eq!(claimed.id, dispatch.id);

        let report = store
            .reconcile_session_bindings_on_startup()
            .await
            .expect("reconcile");
        assert_eq!(report.retired_interrupted, 2);
        assert_eq!(report.parked_idle, 1);

        let idle_binding = store
            .get_session_binding(idle_agent.id, "chat")
            .await
            .expect("idle binding")
            .expect("exists");
        assert_eq!(idle_binding.status, SessionBindingStatus::Parked);
        assert_eq!(idle_binding.cli_session_id.as_deref(), Some("cli-idle"));
        assert!(!idle_binding.tainted);

        let busy_binding = store
            .get_session_binding(busy_agent.id, "chat")
            .await
            .expect("busy binding")
            .expect("exists");
        assert_eq!(busy_binding.status, SessionBindingStatus::Retired);
        assert!(busy_binding.tainted);

        let worker_binding = store
            .get_session_binding(worker.id, "work:repo-a")
            .await
            .expect("worker binding")
            .expect("exists");
        assert_eq!(worker_binding.status, SessionBindingStatus::Retired);
        assert!(worker_binding.tainted);

        // Verify agent_sessions end_reasons.
        let idle_sessions = store
            .list_agent_sessions(idle_agent.id, 10, None)
            .await
            .expect("idle sessions");
        assert_eq!(idle_sessions[0].end_reason.as_deref(), Some("process_restart"));

        let busy_sessions = store
            .list_agent_sessions(busy_agent.id, 10, None)
            .await
            .expect("busy sessions");
        assert_eq!(
            busy_sessions[0].end_reason.as_deref(),
            Some("process_restart_interrupted")
        );

        let worker_sessions = store
            .list_agent_sessions(worker.id, 10, None)
            .await
            .expect("worker sessions");
        assert_eq!(
            worker_sessions[0].end_reason.as_deref(),
            Some("process_restart_interrupted")
        );
    }
}
