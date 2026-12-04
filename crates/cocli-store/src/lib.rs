//! SQLite-backed persistence for cocli local.

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx_core::query::query;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::row::Row;
use sqlx_core::transaction::Transaction;
use sqlx_sqlite::{Sqlite, SqliteConnectOptions, SqlitePool, SqlitePoolOptions, SqliteRow};
use uuid::Uuid;

mod memory;
pub use memory::{
    MemoryDocument, MemoryDocumentEntry, MemoryMoveResult, MemoryNamespace, MemoryScope,
    MemoryTopic,
};
mod mcp_apply;
pub use mcp_apply::{McpApplyRun, McpApplyRunStatus, NewMcpApplyRun};
mod mcp_bundle;
pub use mcp_bundle::{
    McpBundleImportAudit, McpBundleImportBindingMutation, McpBundleImportCommit,
    McpBundleImportProfileMutation, McpBundleImportStatus, NewMcpBundleImportAudit,
};
mod mcp_governance;
pub use mcp_governance::{
    McpPlanDecision, McpPlanDecisionStatus, NewMcpPlanDecision, NewMcpProfile,
    NewMcpProfileBinding, UpdateMcpProfile,
};
mod skills;
pub use skills::{
    AgentSkillInstall, NewSkillLibrary, SkillLibraryEntry, SkillLibraryFile, SkillLibraryFileMeta,
};
mod skill_governance;
pub use skill_governance::{
    NewSkillGovernanceApplyAction, NewSkillGovernanceApplyRun, NewSkillGovernanceGcReference,
    NewSkillGovernanceManagedArtifact, NewSkillGovernanceMaterialization, NewSkillLockSnapshot,
    SkillGovernanceAdoptionAudit, SkillGovernanceApplyAction, SkillGovernanceApplyActionStatus,
    SkillGovernanceApplyAudit, SkillGovernanceApplyRun, SkillGovernanceApplyRunStatus,
    SkillGovernanceGcCandidate, SkillGovernanceGcReference, SkillGovernanceInstallationMode,
    SkillGovernanceLeaseAcquire, SkillGovernanceManagedArtifact, SkillGovernanceMaterialization,
    SkillGovernanceMaterializationOwnership, SkillGovernanceMaterializationRootKind,
    SkillGovernancePlan, SkillGovernancePlanAudit, SkillGovernancePlanStatus,
    SkillGovernanceRecoveryStatus, SkillGovernanceScope, SkillGovernanceScopedLock,
    SkillGovernanceVerifyStatus, SkillGovernanceWorkspaceLockfile, SkillLockSnapshot, SkillProfile,
    SkillProfileBinding,
};
mod session_bindings;
pub use session_bindings::{
    AgentSessionBinding, SessionBindingStatus, SessionReconciliationReport, UpsertSessionBinding,
};
mod work;
pub use work::{
    CancelWorkDispatchOutcome, NewWorkDispatch, WorkDispatch, WorkDispatchFilter,
    WorkDispatchStatus,
};
mod workspace;
pub use workspace::{
    LegacyWorkspace, SubjectType, SubjectWorkspace, Workspace, WorkspaceBinding,
    WorkspaceBindingState, WorkspaceProviderKey,
};

/// Latest SQLite schema version understood by this build.
pub const CURRENT_SCHEMA_VERSION: i64 = 24;

/// Errors returned by the local SQLite store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A database query or connection failed.
    #[error(transparent)]
    Sqlx(#[from] sqlx_core::Error),
    /// Persisted JSON could not be encoded or decoded.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// A persisted enum value was not recognized.
    #[error("invalid persisted {kind} value: {value}")]
    InvalidValue {
        /// The domain field being decoded.
        kind: &'static str,
        /// The unexpected persisted value.
        value: String,
    },
    /// A canonical Workspace descriptor contains an installation-local locator.
    #[error("invalid portable locator for Workspace provider {provider_key}: {value}")]
    InvalidWorkspacePortableLocator {
        /// Provider whose canonical locator rule was violated.
        provider_key: String,
        /// Rejected locator or `<missing>`.
        value: String,
    },
    /// A delivery completion was attempted after it was already finalized or released.
    #[error("delivery is not in flight: {0}")]
    DeliveryNotInFlight(Uuid),
    /// A requested channel task does not exist.
    #[error("task #{task_number} not found")]
    TaskNotFound {
        /// Channel-local task number.
        task_number: i64,
    },
    /// A task is already assigned to another agent.
    #[error("task #{task_number} is already claimed")]
    TaskAlreadyClaimed {
        /// Channel-local task number.
        task_number: i64,
    },
    /// A task cannot be claimed until its dependencies are complete.
    #[error("task #{task_number} has unmet dependencies")]
    TaskUnmetDependencies {
        /// Channel-local task number.
        task_number: i64,
    },
    /// The requested task status change is not permitted.
    #[error("invalid task transition: {from} -> {to}")]
    InvalidTaskTransition {
        /// Persisted source state.
        from: String,
        /// Requested destination state.
        to: String,
    },
    /// A task cannot depend on itself.
    #[error("a task cannot depend on itself")]
    TaskDependencySelf,
    /// A task dependency would introduce a cycle.
    #[error("circular task dependency detected")]
    TaskDependencyCycle,
    /// A memory write used a stale optimistic-concurrency version.
    #[error(
        "document version conflict at path {path:?}: current={current_version}, ifVersion={attempted_version}"
    )]
    MemoryVersionConflict {
        /// Canonical document path.
        path: String,
        /// Version currently stored.
        current_version: i64,
        /// Version supplied by the caller.
        attempted_version: i64,
    },
    /// A requested memory topic does not exist.
    #[error("memory topic not found: {0}")]
    MemoryTopicNotFound(String),
    /// A memory topic type is outside the fixed local taxonomy.
    #[error("invalid memory type: {0}")]
    InvalidMemoryType(String),
    /// A memory topic slug is unsafe or too long.
    #[error("invalid memory topic: {0}")]
    InvalidMemoryTopic(String),
    /// A memory description cannot be represented safely in frontmatter.
    #[error("invalid memory description: {0}")]
    InvalidMemoryDescription(String),
    /// A memory topic exceeded the per-file byte cap.
    #[error("memory topic is too large: {bytes} bytes exceeds {limit} bytes")]
    MemoryTopicTooLarge {
        /// Actual UTF-8 byte length.
        bytes: usize,
        /// Maximum permitted UTF-8 byte length.
        limit: usize,
    },
    /// A memory namespace exceeded its aggregate byte cap.
    #[error("memory namespace is full: {bytes} bytes exceeds {limit} bytes")]
    MemoryNamespaceFull {
        /// Actual aggregate byte length.
        bytes: i64,
        /// Maximum permitted aggregate byte length.
        limit: i64,
    },
    /// A generated memory index exceeded its line cap.
    #[error("memory index is full: {lines} lines exceeds {limit} lines")]
    MemoryIndexFull {
        /// Generated line count.
        lines: usize,
        /// Maximum permitted line count.
        limit: usize,
    },
    /// A memory move cannot target the same namespace.
    #[error("source and destination memory namespaces are identical")]
    MemoryMoveSameNamespace,
    /// A skill name is not a safe local slug.
    #[error("invalid skill name: {0}")]
    InvalidSkillName(String),
    /// A skill file or install path is unsafe.
    #[error("invalid skill file path: {0}")]
    InvalidSkillFilePath(String),
    /// A skill file's declared size does not match its body.
    #[error("invalid skill file size for {path}: declared={declared}, actual={actual}")]
    InvalidSkillFileSize {
        path: String,
        declared: i64,
        actual: usize,
    },
    /// A skill library entry exceeds the local aggregate size cap.
    #[error("skill library is too large: {bytes} bytes exceeds {limit} bytes")]
    SkillLibraryTooLarge { bytes: usize, limit: usize },
    /// A skill name is already present in the local catalog.
    #[error("skill name already exists: {0}")]
    SkillNameConflict(String),
    /// A requested skill library entry does not exist.
    #[error("skill library entry not found: {0}")]
    SkillLibraryNotFound(Uuid),
    /// A requested managed install does not exist.
    #[error("agent skill install not found: {0}")]
    SkillInstallNotFound(Uuid),
    /// The same library is already installed for an agent.
    #[error("skill library {library_id} is already installed for agent {agent_id}")]
    SkillAlreadyInstalled { agent_id: Uuid, library_id: Uuid },
    /// A skill-governance optimistic-concurrency check failed.
    #[error(
        "{entity} version conflict for {id}: current={current_version}, attempted={attempted_version}"
    )]
    SkillGovernanceVersionConflict {
        /// Entity type being modified.
        entity: &'static str,
        /// Stable record identifier, or related profile id for scope bindings.
        id: Uuid,
        /// Version currently stored.
        current_version: i64,
        /// Version supplied by the caller.
        attempted_version: i64,
    },
    /// A governance plan decision was attempted from a terminal/incompatible state.
    #[error("skill governance plan {id} cannot transition from {from} to {to}")]
    SkillGovernanceTransitionConflict {
        /// Plan being transitioned.
        id: Uuid,
        /// Current persisted state.
        from: String,
        /// Requested state.
        to: String,
    },
    /// A requested skill-governance row does not exist.
    #[error("{entity} not found: {id}")]
    SkillGovernanceNotFound {
        /// Entity type being loaded or changed.
        entity: &'static str,
        /// Missing record identifier.
        id: Uuid,
    },
    /// A non-expired skill-governance scoped lock is owned by another actor.
    #[error(
        "skill governance lock for {scope}:{scope_id} is held by {owner} until {lease_expires_at}"
    )]
    SkillGovernanceLockHeld {
        /// Persisted scope.
        scope: String,
        /// Persisted scope identifier.
        scope_id: String,
        /// Current lock owner.
        owner: String,
        /// Lease expiry timestamp.
        lease_expires_at: DateTime<Utc>,
    },
    /// An idempotency key was reused with different durable request identity fields.
    #[error("skill governance idempotency conflict for {entity} {id}")]
    SkillGovernanceIdempotencyConflict {
        /// Entity type being created idempotently.
        entity: &'static str,
        /// Existing durable record identifier.
        id: Uuid,
    },
    /// A skill-governance delete was not safe under current references, ownership, or fingerprint.
    #[error("skill governance delete conflict for {entity} {id}: {reason}")]
    SkillGovernanceDeleteConflict {
        /// Entity type being deleted.
        entity: &'static str,
        /// Durable record identifier.
        id: Uuid,
        /// Stable reason string.
        reason: &'static str,
    },
    /// A requested logical workspace does not exist.
    #[error("workspace not found: {0}")]
    WorkspaceNotFound(Uuid),
    /// A workspace attachment target does not exist.
    #[error("{subject_type} not found: {subject_id}")]
    SubjectNotFound {
        /// Persisted subject type string.
        subject_type: &'static str,
        /// Missing Agent or Channel id.
        subject_id: Uuid,
    },
    /// The current installation has no binding for a requested workspace.
    #[error("workspace binding not found: {0}")]
    WorkspaceBindingNotFound(Uuid),
    /// A requested MCP profile does not exist.
    #[error("MCP profile not found: {0}")]
    McpProfileNotFound(Uuid),
    /// An MCP profile write used a stale optimistic-concurrency version.
    #[error("MCP profile version conflict for {profile_id}: current={current_version}, expected={expected_version}")]
    McpProfileVersionConflict {
        /// MCP profile id.
        profile_id: Uuid,
        /// Version currently stored.
        current_version: i64,
        /// Version supplied by the caller.
        expected_version: i64,
    },
    /// A requested MCP profile binding does not exist.
    #[error("MCP profile binding not found: {0}")]
    McpProfileBindingNotFound(Uuid),
    /// An MCP profile binding delete used a stale optimistic-concurrency version.
    #[error("MCP profile binding version conflict for {binding_id}: current={current_version}, expected={expected_version}")]
    McpProfileBindingVersionConflict {
        /// MCP profile binding id.
        binding_id: Uuid,
        /// Version currently stored.
        current_version: i64,
        /// Version supplied by the caller.
        expected_version: i64,
    },
    /// An MCP profile failed policy validation.
    #[error("invalid MCP profile: {0}")]
    InvalidMcpProfile(&'static str),
    /// An MCP binding target is not part of the canonical local ownership model.
    #[error("invalid MCP binding target: {0}")]
    InvalidMcpBindingTarget(String),
    /// A requested MCP plan does not exist.
    #[error("MCP plan not found: {0}")]
    McpPlanNotFound(String),
    /// An MCP plan decision did not match the persisted dry-run plan contract.
    #[error("invalid MCP plan decision: {0}")]
    InvalidMcpPlanDecision(String),
    /// An MCP apply run is invalid or contains unsafe persisted material.
    #[error("invalid MCP apply run: {0}")]
    InvalidMcpApplyRun(String),
    /// A requested MCP apply run does not exist.
    #[error("MCP apply run not found: {0}")]
    McpApplyRunNotFound(Uuid),
    /// A requested MCP bundle import audit does not exist.
    #[error("MCP bundle import audit not found: {0}")]
    McpBundleImportNotFound(Uuid),
    /// A bundle import commit used a stale audit version or profile version.
    #[error("MCP bundle import conflict: {0}")]
    McpBundleImportConflict(String),
    /// An MCP bundle import is unsafe or incomplete.
    #[error("invalid MCP bundle import: {0}")]
    InvalidMcpBundleImport(String),
}

/// A local conversation channel.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Channel {
    /// Stable channel identifier.
    pub id: Uuid,
    /// User-visible channel name.
    pub name: String,
    /// Optional durable description of the collaboration context.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional durable outcome the channel is organizing toward.
    #[serde(default)]
    pub goal: Option<String>,
    /// Channel type. Direct channels are system-managed one-to-one agent inboxes.
    #[serde(default = "default_channel_kind")]
    pub kind: String,
    /// Whether this channel is managed by cocli rather than explicitly created by a user.
    #[serde(default)]
    pub is_system: bool,
    /// Agent owning a direct channel, when this is a direct channel.
    #[serde(default)]
    pub direct_agent_id: Option<Uuid>,
    /// Agent that created this channel, when created by an agent.
    #[serde(default)]
    pub created_by_agent_id: Option<Uuid>,
    /// Channel context that created this channel, when applicable.
    #[serde(default)]
    pub created_by_channel_id: Option<Uuid>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

fn default_channel_kind() -> String {
    "standard".to_owned()
}

/// Persistent lifecycle state for an agent identity.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentLifecycleStatus {
    /// The agent is available for work.
    Active,
    /// The agent is retained but should not take new work.
    Paused,
    /// The agent is retained for history and should be hidden by default.
    Archived,
}

impl AgentLifecycleStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Archived => "archived",
        }
    }

    fn parse(value: String) -> Result<Self, StoreError> {
        match value.as_str() {
            "active" => Ok(Self::Active),
            "paused" => Ok(Self::Paused),
            "archived" => Ok(Self::Archived),
            _ => Err(StoreError::InvalidValue {
                kind: "agent lifecycle status",
                value,
            }),
        }
    }
}

/// Whether an agent should receive new channel messages.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    /// The agent is eligible for message delivery.
    Running,
    /// The agent remains configured but does not receive messages.
    Stopped,
}

impl AgentStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
        }
    }

    fn parse(value: String) -> Result<Self, StoreError> {
        match value.as_str() {
            "running" => Ok(Self::Running),
            "stopped" => Ok(Self::Stopped),
            _ => Err(StoreError::InvalidValue {
                kind: "agent status",
                value,
            }),
        }
    }
}

/// Installation-wide product shell. Switching chrome does not change subjects.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProductMode {
    /// Conversation and membership; Skills/MCP stay out of primary nav.
    Task,
    /// Environment, Skills, MCP, plan/apply, and diagnostics.
    Customize,
}

impl ProductMode {
    /// Stable persisted / HTTP value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Customize => "customize",
        }
    }

    /// Parses a persisted or HTTP product-mode value.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidValue`] when `value` is not `task` or `customize`.
    pub fn parse(value: impl AsRef<str>) -> Result<Self, StoreError> {
        match value.as_ref() {
            "task" => Ok(Self::Task),
            "customize" => Ok(Self::Customize),
            other => Err(StoreError::InvalidValue {
                kind: "product mode",
                value: other.to_owned(),
            }),
        }
    }
}

fn default_agent_permission_mode() -> String {
    "accept_edits".to_owned()
}

/// A configured local agent.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Agent {
    /// Stable agent identifier.
    pub id: Uuid,
    /// Compatibility default channel. Membership is the source of truth for channel participation.
    #[serde(skip_serializing)]
    pub channel_id: Uuid,
    /// User-visible agent name.
    pub name: String,
    /// Optional durable summary of the agent's purpose.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional durable operating instructions independent of Runtime sessions.
    #[serde(default)]
    pub instructions: Option<String>,
    /// Runtime registry key.
    pub runtime: String,
    /// Optional runtime model identifier.
    pub model: Option<String>,
    /// Optional external working directory (absolute path) separated from the agent's private workspace.
    #[serde(default)]
    pub work_dir: Option<String>,
    /// Execution permission ceiling (`accept_edits`, `read_only`, `bypass`).
    #[serde(default = "default_agent_permission_mode")]
    pub permission_mode: String,
    /// Whether this agent is an internal hidden worker created for asynchronous `work.dispatch`.
    #[serde(default)]
    pub is_worker: bool,
    /// Owning assistant agent id when `is_worker` is true.
    #[serde(default)]
    pub owner_agent_id: Option<Uuid>,
    /// Current delivery status.
    pub status: AgentStatus,
    /// Persistent identity lifecycle status.
    pub lifecycle_status: AgentLifecycleStatus,
    /// Agent that created this agent, when created by an agent.
    pub created_by_agent_id: Option<Uuid>,
    /// Channel context that created this agent, when applicable.
    pub created_by_channel_id: Option<Uuid>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

struct AgentRow {
    id: Uuid,
    channel_id: Uuid,
    name: String,
    description: Option<String>,
    instructions: Option<String>,
    runtime: String,
    model: Option<String>,
    work_dir: Option<String>,
    permission_mode: String,
    is_worker: bool,
    owner_agent_id: Option<Uuid>,
    status: String,
    lifecycle_status: String,
    created_by_agent_id: Option<Uuid>,
    created_by_channel_id: Option<Uuid>,
    created_at: DateTime<Utc>,
}

impl TryFrom<AgentRow> for Agent {
    type Error = StoreError;

    fn try_from(row: AgentRow) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            channel_id: row.channel_id,
            name: row.name,
            description: row.description,
            instructions: row.instructions,
            runtime: row.runtime,
            model: row.model,
            work_dir: row.work_dir,
            permission_mode: row.permission_mode,
            is_worker: row.is_worker,
            owner_agent_id: row.owner_agent_id,
            status: AgentStatus::parse(row.status)?,
            lifecycle_status: AgentLifecycleStatus::parse(row.lifecycle_status)?,
            created_by_agent_id: row.created_by_agent_id,
            created_by_channel_id: row.created_by_channel_id,
            created_at: row.created_at,
        })
    }
}

/// Agent membership in a channel.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ChannelAgent {
    /// Channel identifier.
    pub channel_id: Uuid,
    /// Agent identifier.
    pub agent_id: Uuid,
    /// Channel-local role label.
    pub role: Option<String>,
    /// Whether new channel messages should be delivered to this agent.
    pub delivery_policy: String,
    /// Membership creation timestamp.
    pub joined_at: DateTime<Utc>,
    /// Agent that created this membership, when applicable.
    pub created_by_agent_id: Option<Uuid>,
    /// Channel context that created this membership, when applicable.
    pub created_by_channel_id: Option<Uuid>,
}

/// Audited persistent mutation initiated through an Agent capability.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct AgentOperation {
    /// Stable operation record identifier.
    pub id: Uuid,
    /// Agent whose capability authorized the operation.
    pub caller_agent_id: Uuid,
    /// Stable action name such as `channel.create`.
    pub action: String,
    /// Caller-supplied key used to make retries repeat-safe.
    pub idempotency_key: Option<String>,
    /// Canonical request fingerprint used to reject key reuse with new inputs.
    pub request_fingerprint: String,
    /// Type of durable subject produced by the operation.
    pub result_type: String,
    /// Identifier of the durable result.
    pub result_id: String,
    /// Channel context from which the operation originated, when known.
    pub source_channel_id: Option<Uuid>,
    /// Runtime session context from which the operation originated, when known.
    pub source_session_id: Option<String>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

/// The author role of a persisted message.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    /// A message submitted through the local API.
    User,
    /// A reply emitted by an agent runtime.
    Assistant,
}

impl MessageRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }

    fn parse(value: String) -> Result<Self, StoreError> {
        match value.as_str() {
            "user" => Ok(Self::User),
            "assistant" => Ok(Self::Assistant),
            _ => Err(StoreError::InvalidValue {
                kind: "message role",
                value,
            }),
        }
    }
}

/// A channel-local sequenced message.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Message {
    /// Stable message identifier.
    pub id: Uuid,
    /// Owning channel.
    pub channel_id: Uuid,
    /// Monotonic sequence number within the channel.
    pub seq: i64,
    /// Replying agent, when the role is [`MessageRole::Assistant`].
    pub agent_id: Option<Uuid>,
    /// Message author role.
    pub role: MessageRole,
    /// Plain-text message body.
    pub content: String,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

/// Durable state of one user-message delivery to one agent.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    /// Ready now or after `next_attempt_at`.
    Pending,
    /// Reserved by the local delivery worker.
    InFlight,
    /// Retry budget was exhausted and manual intervention is required.
    Exhausted,
}

impl DeliveryState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InFlight => "in_flight",
            Self::Exhausted => "exhausted",
        }
    }

    fn parse(value: String) -> Result<Self, StoreError> {
        match value.as_str() {
            "pending" => Ok(Self::Pending),
            "in_flight" => Ok(Self::InFlight),
            "exhausted" => Ok(Self::Exhausted),
            _ => Err(StoreError::InvalidValue {
                kind: "delivery state",
                value,
            }),
        }
    }
}

/// Persisted delivery from one channel message to one configured agent.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Delivery {
    pub id: Uuid,
    pub agent_id: Uuid,
    pub channel_id: Uuid,
    pub message_id: Uuid,
    pub seq: i64,
    pub state: DeliveryState,
    pub attempts: i64,
    pub next_attempt_at: DateTime<Utc>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Aggregate durable-delivery backlog state.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct DeliveryStats {
    pub pending: i64,
    pub in_flight: i64,
    pub exhausted: i64,
    pub ready: i64,
    pub max_attempts: i64,
}

/// Durable current-work anchor exposed through the local bridge.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WorkingState {
    pub agent_id: Uuid,
    pub summary: String,
    pub channel_name: Option<String>,
    pub task_number: Option<i64>,
    pub next_step_hint: Option<String>,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Lifecycle state of a local channel task.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Todo,
    InProgress,
    InReview,
    Done,
}

impl TaskStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::InProgress => "in_progress",
            Self::InReview => "in_review",
            Self::Done => "done",
        }
    }

    fn parse(value: String) -> Result<Self, StoreError> {
        match value.as_str() {
            "todo" => Ok(Self::Todo),
            "in_progress" => Ok(Self::InProgress),
            "in_review" => Ok(Self::InReview),
            "done" => Ok(Self::Done),
            _ => Err(StoreError::InvalidValue {
                kind: "task status",
                value,
            }),
        }
    }

    fn can_transition_to(self, next: Self) -> bool {
        self == next
            || matches!(
                (self, next),
                (Self::Todo, Self::InProgress)
                    | (Self::InProgress, Self::InReview | Self::Done)
                    | (Self::InReview, Self::InProgress | Self::Done)
            )
    }
}

/// One channel-scoped task exposed to both the local UI and agent bridge.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: Uuid,
    pub channel_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<Uuid>,
    pub task_number: i64,
    pub title: String,
    pub status: TaskStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by_type: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One persisted local runtime session.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSession {
    pub id: Uuid,
    pub agent_id: Uuid,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
    pub turn_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
    pub context_window: i64,
    pub session_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_chat_session_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_changed: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_success: Option<bool>,
    pub started_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
}

/// Final aggregate values recorded when a runtime session ends.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentSessionFinish {
    pub end_reason: String,
    pub turn_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
    pub context_window: i64,
    pub task_summary: Option<String>,
    pub files_changed: Option<Vec<String>>,
    pub task_success: Option<bool>,
    pub ended_at: DateTime<Utc>,
}

/// Direct link from a persisted turn to its source channel message.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnMessageRef {
    pub channel_id: Uuid,
    pub message_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
}

/// One completed runtime turn and its structured trajectory.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTurn {
    pub id: Uuid,
    pub agent_id: Uuid,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_id: Option<String>,
    pub turn_number: i64,
    pub started_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
    pub context_window: i64,
    pub entries: serde_json::Value,
    pub session_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_ref: Option<TurnMessageRef>,
}

/// Values used to insert or idempotently replace one completed turn.
#[derive(Clone, Debug, PartialEq)]
pub struct NewAgentTurn {
    pub agent_id: Uuid,
    pub session_id: String,
    pub launch_id: Option<String>,
    pub turn_number: i64,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
    pub context_window: i64,
    pub entries: serde_json::Value,
    pub session_type: String,
    pub channel_id: Option<Uuid>,
    pub source_message_id: Option<Uuid>,
}

/// One durable runtime activity marker.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentActivity {
    pub id: Uuid,
    pub agent_id: Uuid,
    pub activity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub trajectory: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_id: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_row_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

struct TaskRow {
    id: Uuid,
    channel_id: Uuid,
    message_id: Option<Uuid>,
    task_number: i64,
    title: String,
    status: String,
    progress: Option<String>,
    assignee_id: Option<Uuid>,
    assignee_name: Option<String>,
    created_by_agent_id: Option<Uuid>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

struct MessageRow {
    id: Uuid,
    channel_id: Uuid,
    seq: i64,
    agent_id: Option<Uuid>,
    role: String,
    content: String,
    created_at: DateTime<Utc>,
}

struct DeliveryRow {
    id: Uuid,
    agent_id: Uuid,
    channel_id: Uuid,
    message_id: Uuid,
    seq: i64,
    state: String,
    attempts: i64,
    next_attempt_at: DateTime<Utc>,
    last_error: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl TryFrom<MessageRow> for Message {
    type Error = StoreError;

    fn try_from(row: MessageRow) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            channel_id: row.channel_id,
            seq: row.seq,
            agent_id: row.agent_id,
            role: MessageRole::parse(row.role)?,
            content: row.content,
            created_at: row.created_at,
        })
    }
}

impl TryFrom<DeliveryRow> for Delivery {
    type Error = StoreError;

    fn try_from(row: DeliveryRow) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            agent_id: row.agent_id,
            channel_id: row.channel_id,
            message_id: row.message_id,
            seq: row.seq,
            state: DeliveryState::parse(row.state)?,
            attempts: row.attempts,
            next_attempt_at: row.next_attempt_at,
            last_error: row.last_error,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

impl TryFrom<TaskRow> for Task {
    type Error = StoreError;

    fn try_from(row: TaskRow) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            channel_id: row.channel_id,
            message_id: row.message_id,
            task_number: row.task_number,
            title: row.title,
            status: TaskStatus::parse(row.status)?,
            progress: row.progress,
            assignee_id: row.assignee_id,
            assignee_type: row.assignee_id.map(|_| "agent".to_owned()),
            assignee_name: row.assignee_name,
            created_by_id: row.created_by_agent_id,
            created_by_type: row.created_by_agent_id.map(|_| "agent".to_owned()),
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

/// Cloneable handle to the local SQLite database.
#[derive(Clone, Debug)]
pub struct Store {
    pool: SqlitePool,
    installation_id: String,
}

/// Portable-state inventory embedded in backup manifests and preflight output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableInventory {
    /// SQLite schema version recorded by this installation.
    pub schema_version: i64,
    /// Durable Channel count.
    pub channels: i64,
    /// Durable Agent count.
    pub agents: i64,
    /// Durable Task count.
    pub tasks: i64,
    /// Logical Workspace descriptor count.
    pub workspaces: i64,
    /// Subject-to-Workspace attachment count.
    pub workspace_attachments: i64,
    /// Source-installation binding hint count.
    pub workspace_binding_hints: i64,
    /// Provider keys required to interpret every Workspace descriptor.
    pub required_provider_keys: Vec<String>,
    /// Runtime keys referenced by durable Agents.
    pub required_runtime_keys: Vec<String>,
}

impl Store {
    /// Opens or creates a file-backed SQLite database and applies migrations.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the database cannot be opened or migrated.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true);
        Self::connect(options, 5).await
    }

    /// Creates a single-connection in-memory database for tests.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the database cannot be initialized.
    pub async fn in_memory() -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::new()
            .filename(":memory:")
            .foreign_keys(true);
        Self::connect(options, 1).await
    }

    /// Writes a transactionally consistent SQLite snapshot to a new file.
    ///
    /// The destination must not already exist. Runtime worktrees are not part
    /// of this application-state snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when SQLite cannot create the snapshot.
    pub async fn export_snapshot(&self, destination: &Path) -> Result<(), StoreError> {
        self.export_portable_snapshot(destination).await.map(|_| ())
    }

    /// Writes a sanitized SQLite snapshot and returns inventory from that exact snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when SQLite cannot create or inspect the snapshot.
    pub async fn export_portable_snapshot(
        &self,
        destination: &Path,
    ) -> Result<PortableInventory, StoreError> {
        query("VACUUM INTO ?")
            .bind(destination.to_string_lossy().as_ref())
            .execute(&self.pool)
            .await?;
        let snapshot = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(destination))
            .await?;
        sanitize_portable_state(&snapshot, true).await?;
        let inventory = portable_inventory_from_pool(&snapshot).await?;
        snapshot.close().await;
        Ok(inventory)
    }

    /// Returns the durable inventory needed for portable-backup preflight.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when inventory queries fail.
    pub async fn portable_inventory(&self) -> Result<PortableInventory, StoreError> {
        portable_inventory_from_pool(&self.pool)
            .await
            .map_err(Into::into)
    }

    /// Sanitizes a staged portable restore and assigns a fresh installation id.
    ///
    /// The returned id takes effect after this handle is closed and the staged
    /// database is reopened. Existing Workspace bindings remain as source-machine
    /// hints and are never selected for the new installation.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when staged-state sanitization fails.
    pub async fn prepare_portable_restore(&self) -> Result<String, StoreError> {
        sanitize_portable_state(&self.pool, true).await?;
        let installation_id = Uuid::new_v4().to_string();
        let product_mode = default_product_mode(&self.pool).await?;
        query(
            "INSERT INTO cocli_installation (singleton, installation_id, created_at, product_mode) \
             VALUES (1, ?, ?, ?)",
        )
        .bind(&installation_id)
        .bind(Utc::now())
        .bind(product_mode)
        .execute(&self.pool)
        .await?;
        Ok(installation_id)
    }

    /// Returns the locally generated identifier used to select machine bindings.
    #[must_use]
    pub fn current_installation_id(&self) -> &str {
        &self.installation_id
    }

    /// Returns the installation-wide product shell.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the installation row is missing or the stored value is invalid.
    pub async fn product_mode(&self) -> Result<ProductMode, StoreError> {
        let value: String =
            query_scalar("SELECT product_mode FROM cocli_installation WHERE singleton = 1")
                .fetch_one(&self.pool)
                .await?;
        ProductMode::parse(value)
    }

    /// Sets the installation-wide product shell without changing subjects or data.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the update fails.
    pub async fn set_product_mode(&self, mode: ProductMode) -> Result<ProductMode, StoreError> {
        query("UPDATE cocli_installation SET product_mode = ? WHERE singleton = 1")
            .bind(mode.as_str())
            .execute(&self.pool)
            .await?;
        Ok(mode)
    }

    /// Closes all pooled SQLite connections and waits for checked-out handles.
    pub async fn close(&self) {
        self.pool.close().await;
    }

    async fn connect(
        options: SqliteConnectOptions,
        max_connections: u32,
    ) -> Result<Self, StoreError> {
        let options = options.busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .connect_with(options)
            .await?;
        apply_schema(&pool).await?;
        let installation_id = ensure_installation_id(&pool).await?;
        query(
            "UPDATE workspace_bindings SET installation_id = ? \
             WHERE installation_id = '__current_installation__'",
        )
        .bind(&installation_id)
        .execute(&pool)
        .await?;
        Ok(Self {
            pool,
            installation_id,
        })
    }

    /// Creates a channel.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the insert fails.
    pub async fn create_channel(&self, name: &str) -> Result<Channel, StoreError> {
        let channel = Channel {
            id: Uuid::new_v4(),
            name: name.to_owned(),
            description: None,
            goal: None,
            kind: "standard".to_owned(),
            is_system: false,
            direct_agent_id: None,
            created_by_agent_id: None,
            created_by_channel_id: None,
            created_at: Utc::now(),
        };
        query(
            "INSERT INTO channels \
             (id, name, description, goal, kind, is_system, direct_agent_id, created_by_agent_id, \
              created_by_channel_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(channel.id)
        .bind(&channel.name)
        .bind(&channel.description)
        .bind(&channel.goal)
        .bind(&channel.kind)
        .bind(channel.is_system)
        .bind(channel.direct_agent_id)
        .bind(channel.created_by_agent_id)
        .bind(channel.created_by_channel_id)
        .bind(channel.created_at)
        .execute(&self.pool)
        .await?;
        Ok(channel)
    }

    /// Updates durable descriptive fields for a channel.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the update or follow-up query fails.
    pub async fn update_channel_profile(
        &self,
        channel_id: Uuid,
        description: Option<&str>,
        goal: Option<&str>,
    ) -> Result<Option<Channel>, StoreError> {
        query("UPDATE channels SET description = ?, goal = ? WHERE id = ?")
            .bind(description)
            .bind(goal)
            .bind(channel_id)
            .execute(&self.pool)
            .await?;
        self.get_channel(channel_id).await
    }

    /// Lists channels in creation order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn list_channels(&self) -> Result<Vec<Channel>, StoreError> {
        let rows = query(
            "SELECT id, name, description, goal, kind, is_system, direct_agent_id, created_by_agent_id, \
             created_by_channel_id, created_at FROM channels ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(channel_from_row).collect()
    }

    /// Returns one channel by identifier.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn get_channel(&self, channel_id: Uuid) -> Result<Option<Channel>, StoreError> {
        let row = query(
            "SELECT id, name, description, goal, kind, is_system, direct_agent_id, created_by_agent_id, \
             created_by_channel_id, created_at FROM channels WHERE id = ?",
        )
            .bind(channel_id)
            .fetch_optional(&self.pool)
            .await?;
        row.map(channel_from_row).transpose()
    }

    /// Returns one channel by its exact local name.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn get_channel_by_name(&self, name: &str) -> Result<Option<Channel>, StoreError> {
        let row = query(
            "SELECT id, name, description, goal, kind, is_system, direct_agent_id, created_by_agent_id, \
             created_by_channel_id, created_at FROM channels \
             WHERE name = ? ORDER BY created_at, id LIMIT 1",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        row.map(channel_from_row).transpose()
    }

    /// Creates an agent attached to a channel.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the insert fails.
    pub async fn create_agent(
        &self,
        channel_id: Uuid,
        name: &str,
        runtime: &str,
        model: Option<&str>,
        status: AgentStatus,
    ) -> Result<Agent, StoreError> {
        let agent = Agent {
            id: Uuid::new_v4(),
            channel_id,
            name: name.to_owned(),
            description: None,
            instructions: None,
            runtime: runtime.to_owned(),
            model: model.map(str::to_owned),
            work_dir: None,
            permission_mode: default_agent_permission_mode(),
            is_worker: false,
            owner_agent_id: None,
            status,
            lifecycle_status: AgentLifecycleStatus::Active,
            created_by_agent_id: None,
            created_by_channel_id: Some(channel_id),
            created_at: Utc::now(),
        };
        let mut transaction = self.pool.begin().await?;
        query(
            "INSERT INTO agents \
             (id, channel_id, name, description, instructions, runtime, model, work_dir, permission_mode, is_worker, owner_agent_id, status, lifecycle_status, \
              created_by_agent_id, created_by_channel_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 0, NULL, ?, ?, ?, ?, ?)",
        )
        .bind(agent.id)
        .bind(agent.channel_id)
        .bind(&agent.name)
        .bind(&agent.description)
        .bind(&agent.instructions)
        .bind(&agent.runtime)
        .bind(&agent.model)
        .bind(&agent.work_dir)
        .bind(&agent.permission_mode)
        .bind(agent.status.as_str())
        .bind(agent.lifecycle_status.as_str())
        .bind(agent.created_by_agent_id)
        .bind(agent.created_by_channel_id)
        .bind(agent.created_at)
        .execute(&mut *transaction)
        .await?;
        insert_channel_agent_membership(
            &mut transaction,
            MembershipInsert {
                channel_id,
                agent_id: agent.id,
                role: None,
                delivery_policy: delivery_policy_for_status(status),
                joined_at: agent.created_at,
                created_by_agent_id: None,
                created_by_channel_id: Some(channel_id),
            },
        )
        .await?;
        transaction.commit().await?;
        Ok(agent)
    }

    /// Creates an agent identity without requiring an explicit user channel.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the insert fails.
    pub async fn create_standalone_agent(
        &self,
        name: &str,
        runtime: &str,
        model: Option<&str>,
        status: AgentStatus,
        created_by_agent_id: Option<Uuid>,
        created_by_channel_id: Option<Uuid>,
    ) -> Result<Agent, StoreError> {
        let direct_channel_id = Uuid::new_v4();
        let now = Utc::now();
        let agent = Agent {
            id: Uuid::new_v4(),
            channel_id: direct_channel_id,
            name: name.to_owned(),
            description: None,
            instructions: None,
            runtime: runtime.to_owned(),
            model: model.map(str::to_owned),
            work_dir: None,
            permission_mode: default_agent_permission_mode(),
            is_worker: false,
            owner_agent_id: None,
            status,
            lifecycle_status: AgentLifecycleStatus::Active,
            created_by_agent_id,
            created_by_channel_id,
            created_at: now,
        };
        let mut transaction = self.pool.begin().await?;
        query(
            "INSERT INTO channels \
             (id, name, description, goal, kind, is_system, direct_agent_id, created_by_agent_id, \
              created_by_channel_id, created_at) VALUES (?, ?, NULL, NULL, 'direct', 1, NULL, ?, ?, ?)",
        )
        .bind(direct_channel_id)
        .bind(format!("direct:{}", agent.id))
        .bind(created_by_agent_id)
        .bind(created_by_channel_id)
        .bind(now)
        .execute(&mut *transaction)
        .await?;
        query(
            "INSERT INTO agents \
             (id, channel_id, name, description, instructions, runtime, model, work_dir, permission_mode, is_worker, owner_agent_id, status, lifecycle_status, \
              created_by_agent_id, created_by_channel_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 0, NULL, ?, ?, ?, ?, ?)",
        )
        .bind(agent.id)
        .bind(agent.channel_id)
        .bind(&agent.name)
        .bind(&agent.description)
        .bind(&agent.instructions)
        .bind(&agent.runtime)
        .bind(&agent.model)
        .bind(&agent.work_dir)
        .bind(&agent.permission_mode)
        .bind(agent.status.as_str())
        .bind(agent.lifecycle_status.as_str())
        .bind(agent.created_by_agent_id)
        .bind(agent.created_by_channel_id)
        .bind(agent.created_at)
        .execute(&mut *transaction)
        .await?;
        insert_channel_agent_membership(
            &mut transaction,
            MembershipInsert {
                channel_id: direct_channel_id,
                agent_id: agent.id,
                role: Some("direct"),
                delivery_policy: delivery_policy_for_status(status),
                joined_at: now,
                created_by_agent_id,
                created_by_channel_id,
            },
        )
        .await?;
        query("UPDATE channels SET direct_agent_id = ? WHERE id = ?")
            .bind(agent.id)
            .bind(direct_channel_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(agent)
    }

    /// Updates durable descriptive and operating fields for an agent identity.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the update or follow-up query fails.
    pub async fn update_agent_profile(
        &self,
        agent_id: Uuid,
        description: Option<&str>,
        instructions: Option<&str>,
    ) -> Result<Option<Agent>, StoreError> {
        query("UPDATE agents SET description = ?, instructions = ? WHERE id = ?")
            .bind(description)
            .bind(instructions)
            .bind(agent_id)
            .execute(&self.pool)
            .await?;
        self.get_agent(agent_id).await
    }

    /// Updates optional external working directory and permission ceiling for an agent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the update or follow-up query fails.
    pub async fn set_agent_execution_config(
        &self,
        agent_id: Uuid,
        work_dir: Option<&str>,
        permission_mode: &str,
    ) -> Result<Option<Agent>, StoreError> {
        query("UPDATE agents SET work_dir = ?, permission_mode = ? WHERE id = ?")
            .bind(work_dir)
            .bind(permission_mode)
            .bind(agent_id)
            .execute(&self.pool)
            .await?;
        self.get_agent(agent_id).await
    }

    /// Returns a previously recorded idempotent Agent operation.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn get_agent_operation(
        &self,
        caller_agent_id: Uuid,
        action: &str,
        idempotency_key: &str,
    ) -> Result<Option<AgentOperation>, StoreError> {
        let row = query(
            "SELECT id, caller_agent_id, action, idempotency_key, request_fingerprint, \
             result_type, result_id, source_channel_id, source_session_id, created_at \
             FROM agent_operations \
             WHERE caller_agent_id = ? AND action = ? AND idempotency_key = ?",
        )
        .bind(caller_agent_id)
        .bind(action)
        .bind(idempotency_key)
        .fetch_optional(&self.pool)
        .await?;
        row.map(agent_operation_from_row).transpose()
    }

    /// Records one capability-scoped Agent mutation for audit and retry safety.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the insert fails.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_agent_operation(
        &self,
        caller_agent_id: Uuid,
        action: &str,
        idempotency_key: Option<&str>,
        request_fingerprint: &str,
        result_type: &str,
        result_id: &str,
        source_channel_id: Option<Uuid>,
        source_session_id: Option<&str>,
    ) -> Result<AgentOperation, StoreError> {
        let operation = AgentOperation {
            id: Uuid::new_v4(),
            caller_agent_id,
            action: action.to_owned(),
            idempotency_key: idempotency_key.map(str::to_owned),
            request_fingerprint: request_fingerprint.to_owned(),
            result_type: result_type.to_owned(),
            result_id: result_id.to_owned(),
            source_channel_id,
            source_session_id: source_session_id.map(str::to_owned),
            created_at: Utc::now(),
        };
        query(
            "INSERT INTO agent_operations \
             (id, caller_agent_id, action, idempotency_key, request_fingerprint, \
              result_type, result_id, source_channel_id, source_session_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(operation.id)
        .bind(operation.caller_agent_id)
        .bind(&operation.action)
        .bind(&operation.idempotency_key)
        .bind(&operation.request_fingerprint)
        .bind(&operation.result_type)
        .bind(&operation.result_id)
        .bind(operation.source_channel_id)
        .bind(&operation.source_session_id)
        .bind(operation.created_at)
        .execute(&self.pool)
        .await?;
        Ok(operation)
    }

    /// Lists audited capability-scoped mutations for an Agent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn list_agent_operations(
        &self,
        caller_agent_id: Uuid,
        limit: i64,
    ) -> Result<Vec<AgentOperation>, StoreError> {
        let rows = query(
            "SELECT id, caller_agent_id, action, idempotency_key, request_fingerprint, \
             result_type, result_id, source_channel_id, source_session_id, created_at \
             FROM agent_operations WHERE caller_agent_id = ? \
             ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(caller_agent_id)
        .bind(limit.clamp(1, 500))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(agent_operation_from_row).collect()
    }

    /// Lists all user-visible configured agents (excluding hidden workers).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or persisted enum decoding fails.
    pub async fn list_agents(&self) -> Result<Vec<Agent>, StoreError> {
        let rows = query(
            "SELECT id, channel_id, name, description, instructions, runtime, model, work_dir, permission_mode, is_worker, owner_agent_id, status, lifecycle_status, \
             created_by_agent_id, created_by_channel_id, created_at \
             FROM agents WHERE is_worker = 0 ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(agent_row_from_sqlite)
            .map(|row| row.and_then(Agent::try_from))
            .collect()
    }

    /// Lists user-visible agents attached to one channel (excluding hidden workers).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or persisted enum decoding fails.
    pub async fn list_channel_agents(&self, channel_id: Uuid) -> Result<Vec<Agent>, StoreError> {
        let rows = query(
            "SELECT agents.id, agents.channel_id, agents.name, agents.description, \
             agents.instructions, agents.runtime, agents.model, agents.work_dir, agents.permission_mode, \
             agents.is_worker, agents.owner_agent_id, \
             agents.status, agents.lifecycle_status, agents.created_by_agent_id, \
             agents.created_by_channel_id, agents.created_at \
             FROM agents INNER JOIN channel_agents ON channel_agents.agent_id = agents.id \
             WHERE channel_agents.channel_id = ? AND agents.is_worker = 0 ORDER BY channel_agents.joined_at, agents.id",
        )
        .bind(channel_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(agent_row_from_sqlite)
            .map(|row| row.and_then(Agent::try_from))
            .collect()
    }

    /// Joins an agent to a channel through the channel membership table.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the membership cannot be persisted.
    pub async fn add_agent_to_channel(
        &self,
        channel_id: Uuid,
        agent_id: Uuid,
        role: Option<&str>,
        delivery_policy: Option<&str>,
        created_by_agent_id: Option<Uuid>,
        created_by_channel_id: Option<Uuid>,
    ) -> Result<ChannelAgent, StoreError> {
        let now = Utc::now();
        let policy = delivery_policy.unwrap_or("subscribed");
        let mut transaction = self.pool.begin().await?;
        insert_channel_agent_membership(
            &mut transaction,
            MembershipInsert {
                channel_id,
                agent_id,
                role,
                delivery_policy: policy,
                joined_at: now,
                created_by_agent_id,
                created_by_channel_id,
            },
        )
        .await?;
        query("UPDATE agents SET channel_id = COALESCE(channel_id, ?) WHERE id = ?")
            .bind(channel_id)
            .bind(agent_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        self.get_channel_agent(channel_id, agent_id)
            .await?
            .ok_or(StoreError::InvalidValue {
                kind: "channel agent membership",
                value: format!("{channel_id}/{agent_id}"),
            })
    }

    /// Removes an agent from a channel without deleting the agent identity.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the delete fails.
    pub async fn remove_agent_from_channel(
        &self,
        channel_id: Uuid,
        agent_id: Uuid,
    ) -> Result<(), StoreError> {
        let mut transaction = self.pool.begin().await?;
        query("DELETE FROM channel_agents WHERE channel_id = ? AND agent_id = ?")
            .bind(channel_id)
            .bind(agent_id)
            .execute(&mut *transaction)
            .await?;
        let fallback: Option<Uuid> = query_scalar(
            "SELECT channel_id FROM channel_agents WHERE agent_id = ? ORDER BY joined_at, channel_id LIMIT 1",
        )
        .bind(agent_id)
        .fetch_optional(&mut *transaction)
        .await?;
        query("UPDATE agents SET channel_id = ? WHERE id = ? AND channel_id = ?")
            .bind(fallback)
            .bind(agent_id)
            .bind(channel_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Lists memberships for one agent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn list_agent_channels(&self, agent_id: Uuid) -> Result<Vec<Channel>, StoreError> {
        let rows = query(
            "SELECT channels.id, channels.name, channels.description, channels.goal, \
             channels.kind, channels.is_system, \
             channels.direct_agent_id, channels.created_by_agent_id, \
             channels.created_by_channel_id, channels.created_at \
             FROM channels INNER JOIN channel_agents ON channel_agents.channel_id = channels.id \
             WHERE channel_agents.agent_id = ? ORDER BY channel_agents.joined_at, channels.id",
        )
        .bind(agent_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(channel_from_row).collect()
    }

    /// Returns one channel membership.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn get_channel_agent(
        &self,
        channel_id: Uuid,
        agent_id: Uuid,
    ) -> Result<Option<ChannelAgent>, StoreError> {
        let row = query(
            "SELECT channel_id, agent_id, role, delivery_policy, joined_at, \
             created_by_agent_id, created_by_channel_id \
             FROM channel_agents WHERE channel_id = ? AND agent_id = ?",
        )
        .bind(channel_id)
        .bind(agent_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(channel_agent_from_row).transpose()
    }

    /// Deletes a channel and its channel-scoped state without deleting agents.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the delete fails.
    pub async fn delete_channel(&self, channel_id: Uuid) -> Result<(), StoreError> {
        let affected_agents: Vec<Uuid> =
            query_scalar("SELECT agent_id FROM channel_agents WHERE channel_id = ?")
                .bind(channel_id)
                .fetch_all(&self.pool)
                .await?;
        for agent_id in &affected_agents {
            let fallback: Option<Uuid> = query_scalar(
                "SELECT channel_id FROM channel_agents \
                 WHERE agent_id = ? AND channel_id != ? ORDER BY joined_at, channel_id LIMIT 1",
            )
            .bind(agent_id)
            .bind(channel_id)
            .fetch_optional(&self.pool)
            .await?;
            if fallback.is_none() {
                self.ensure_direct_channel_for_agent(*agent_id).await?;
            }
        }
        let mut transaction = self.pool.begin().await?;
        query("DELETE FROM subject_workspaces WHERE subject_type = 'channel' AND subject_id = ?")
            .bind(channel_id)
            .execute(&mut *transaction)
            .await?;
        for agent_id in affected_agents {
            let fallback: Option<Uuid> = query_scalar(
                "SELECT channel_id FROM channel_agents \
                 WHERE agent_id = ? AND channel_id != ? ORDER BY joined_at, channel_id LIMIT 1",
            )
            .bind(agent_id)
            .bind(channel_id)
            .fetch_optional(&mut *transaction)
            .await?;
            if let Some(fallback) = fallback {
                query("UPDATE agents SET channel_id = ? WHERE id = ? AND channel_id = ?")
                    .bind(fallback)
                    .bind(agent_id)
                    .bind(channel_id)
                    .execute(&mut *transaction)
                    .await?;
            }
        }
        query("DELETE FROM channels WHERE id = ?")
            .bind(channel_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Returns the system-managed direct channel for an agent, creating it on first use.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the channel or membership cannot be persisted.
    pub async fn ensure_direct_channel_for_agent(
        &self,
        agent_id: Uuid,
    ) -> Result<Channel, StoreError> {
        if let Some(channel) = self.get_direct_channel_for_agent(agent_id).await? {
            return Ok(channel);
        }
        let now = Utc::now();
        let channel = Channel {
            id: Uuid::new_v4(),
            name: format!("direct:{agent_id}"),
            description: None,
            goal: None,
            kind: "direct".to_owned(),
            is_system: true,
            direct_agent_id: Some(agent_id),
            created_by_agent_id: None,
            created_by_channel_id: None,
            created_at: now,
        };
        let mut transaction = self.pool.begin().await?;
        query(
            "INSERT INTO channels \
             (id, name, description, goal, kind, is_system, direct_agent_id, created_by_agent_id, \
              created_by_channel_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO NOTHING",
        )
        .bind(channel.id)
        .bind(&channel.name)
        .bind(&channel.description)
        .bind(&channel.goal)
        .bind(&channel.kind)
        .bind(channel.is_system)
        .bind(channel.direct_agent_id)
        .bind(channel.created_by_agent_id)
        .bind(channel.created_by_channel_id)
        .bind(channel.created_at)
        .execute(&mut *transaction)
        .await?;
        insert_channel_agent_membership(
            &mut transaction,
            MembershipInsert {
                channel_id: channel.id,
                agent_id,
                role: Some("direct"),
                delivery_policy: "subscribed",
                joined_at: now,
                created_by_agent_id: None,
                created_by_channel_id: Some(channel.id),
            },
        )
        .await?;
        query("UPDATE agents SET channel_id = COALESCE(channel_id, ?) WHERE id = ?")
            .bind(channel.id)
            .bind(agent_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(channel)
    }

    /// Returns the system-managed direct channel for an agent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn get_direct_channel_for_agent(
        &self,
        agent_id: Uuid,
    ) -> Result<Option<Channel>, StoreError> {
        let row = query(
            "SELECT id, name, description, goal, kind, is_system, direct_agent_id, created_by_agent_id, \
             created_by_channel_id, created_at FROM channels \
             WHERE kind = 'direct' AND direct_agent_id = ? ORDER BY created_at, id LIMIT 1",
        )
        .bind(agent_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(channel_from_row).transpose()
    }

    /// Creates and attaches a workspace through the legacy owner-scoped contract.
    ///
    /// The logical descriptor, subject attachment, and current-installation
    /// binding are persisted separately. A missing local resource is retained
    /// with a recoverable binding state rather than rejecting the attachment.
    pub async fn attach_workspace(
        &self,
        owner_type: &str,
        owner_id: Uuid,
        kind: &str,
        locator: Option<&str>,
        metadata: serde_json::Value,
    ) -> Result<LegacyWorkspace, StoreError> {
        let subject_type = SubjectType::parse(owner_type)?;
        let provider_key = WorkspaceProviderKey::new(kind)?;
        let display_name = metadata
            .get("label")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(kind)
            .to_owned();
        let portable_locator = (kind == "external").then_some(locator).flatten();
        let workspace = self
            .insert_workspace(provider_key, &display_name, portable_locator, metadata)
            .await?;
        self.attach_existing_workspace(workspace.id, subject_type, owner_id, None)
            .await?;
        if let Some(locator) = locator {
            self.bind_workspace(workspace.id, locator, None).await?;
        }
        self.get_contextual_workspace(workspace.id, subject_type, owner_id)
            .await?
            .ok_or(StoreError::WorkspaceNotFound(workspace.id))
    }

    /// Creates a portable logical workspace descriptor without attaching it.
    pub async fn create_workspace(
        &self,
        provider_key: WorkspaceProviderKey,
        display_name: &str,
        portable_locator: Option<&str>,
        metadata: serde_json::Value,
    ) -> Result<Workspace, StoreError> {
        workspace::validate_portable_locator(&provider_key, portable_locator)?;
        self.insert_workspace(provider_key, display_name, portable_locator, metadata)
            .await
    }

    async fn insert_workspace(
        &self,
        provider_key: WorkspaceProviderKey,
        display_name: &str,
        portable_locator: Option<&str>,
        metadata: serde_json::Value,
    ) -> Result<Workspace, StoreError> {
        let now = Utc::now();
        let workspace = Workspace {
            id: Uuid::new_v4(),
            provider_key: provider_key.clone(),
            descriptor_version: 1,
            display_name: display_name.to_owned(),
            portable_locator: portable_locator.map(str::trim).map(str::to_owned),
            metadata,
            created_at: now,
            updated_at: now,
        };
        query(
            "INSERT INTO workspaces \
             (id, provider_key, descriptor_version, display_name, portable_locator, \
              metadata_json, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(workspace.id)
        .bind(provider_key.as_str())
        .bind(workspace.descriptor_version)
        .bind(&workspace.display_name)
        .bind(&workspace.portable_locator)
        .bind(serde_json::to_string(&workspace.metadata)?)
        .bind(workspace.created_at)
        .bind(workspace.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(workspace)
    }

    /// Attaches an existing logical workspace to an Agent or Channel.
    pub async fn attach_existing_workspace(
        &self,
        workspace_id: Uuid,
        subject_type: SubjectType,
        subject_id: Uuid,
        role: Option<&str>,
    ) -> Result<SubjectWorkspace, StoreError> {
        let attached_at = Utc::now();
        let row = match subject_type {
            SubjectType::Agent => {
                query(
                    "INSERT INTO subject_workspaces \
                     (workspace_id, subject_type, subject_id, role, attached_at) \
                     SELECT w.id, 'agent', a.id, ?, ? FROM workspaces w \
                     JOIN agents a ON a.id = ? WHERE w.id = ? \
                     ON CONFLICT(workspace_id, subject_type, subject_id) \
                     DO UPDATE SET role = excluded.role \
                     RETURNING workspace_id, subject_type, subject_id, role, attached_at",
                )
                .bind(role)
                .bind(attached_at)
                .bind(subject_id)
                .bind(workspace_id)
                .fetch_optional(&self.pool)
                .await?
            }
            SubjectType::Channel => {
                query(
                    "INSERT INTO subject_workspaces \
                     (workspace_id, subject_type, subject_id, role, attached_at) \
                     SELECT w.id, 'channel', c.id, ?, ? FROM workspaces w \
                     JOIN channels c ON c.id = ? WHERE w.id = ? \
                     ON CONFLICT(workspace_id, subject_type, subject_id) \
                     DO UPDATE SET role = excluded.role \
                     RETURNING workspace_id, subject_type, subject_id, role, attached_at",
                )
                .bind(role)
                .bind(attached_at)
                .bind(subject_id)
                .bind(workspace_id)
                .fetch_optional(&self.pool)
                .await?
            }
        };
        let Some(row) = row else {
            if self.get_workspace(workspace_id).await?.is_none() {
                return Err(StoreError::WorkspaceNotFound(workspace_id));
            }
            return Err(StoreError::SubjectNotFound {
                subject_type: subject_type.as_str(),
                subject_id,
            });
        };
        subject_workspace_from_row(row)
    }

    /// Removes one subject attachment without deleting the workspace or external data.
    pub async fn detach_workspace(
        &self,
        workspace_id: Uuid,
        subject_type: SubjectType,
        subject_id: Uuid,
    ) -> Result<bool, StoreError> {
        let result = query(
            "DELETE FROM subject_workspaces \
             WHERE workspace_id = ? AND subject_type = ? AND subject_id = ?",
        )
        .bind(workspace_id)
        .bind(subject_type.as_str())
        .bind(subject_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Lists all Agent/Channel attachments for a logical workspace.
    pub async fn list_workspace_attachments(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<SubjectWorkspace>, StoreError> {
        let rows = query(
            "SELECT workspace_id, subject_type, subject_id, role, attached_at \
             FROM subject_workspaces WHERE workspace_id = ? \
             ORDER BY attached_at, subject_type, subject_id",
        )
        .bind(workspace_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(subject_workspace_from_row).collect()
    }

    /// Lists workspaces for one owner through the legacy compatibility contract.
    pub async fn list_workspaces(
        &self,
        owner_type: &str,
        owner_id: Uuid,
    ) -> Result<Vec<LegacyWorkspace>, StoreError> {
        let subject_type = SubjectType::parse(owner_type)?;
        let rows = query(
            "SELECT w.id, w.provider_key, w.descriptor_version, w.display_name, \
                    w.portable_locator, w.metadata_json, w.created_at, w.updated_at, \
                    sw.subject_type AS owner_type, sw.subject_id AS owner_id, \
                    w.provider_key AS kind, wb.local_locator AS locator \
             FROM subject_workspaces sw JOIN workspaces w ON w.id = sw.workspace_id \
             LEFT JOIN workspace_bindings wb ON wb.workspace_id = w.id AND wb.installation_id = ? \
             WHERE sw.subject_type = ? AND sw.subject_id = ? ORDER BY sw.attached_at, w.id",
        )
        .bind(&self.installation_id)
        .bind(subject_type.as_str())
        .bind(owner_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(legacy_workspace_from_row).collect()
    }

    /// Returns one portable logical workspace by identifier.
    pub async fn get_workspace(&self, workspace_id: Uuid) -> Result<Option<Workspace>, StoreError> {
        let row = query(
            "SELECT w.id, w.provider_key, w.descriptor_version, w.display_name, \
                    w.portable_locator, w.metadata_json, w.created_at, w.updated_at \
             FROM workspaces w WHERE w.id = ?",
        )
        .bind(workspace_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(workspace_from_row).transpose()
    }

    async fn get_contextual_workspace(
        &self,
        workspace_id: Uuid,
        subject_type: SubjectType,
        subject_id: Uuid,
    ) -> Result<Option<LegacyWorkspace>, StoreError> {
        let row = query(
            "SELECT w.id, w.provider_key, w.descriptor_version, w.display_name, \
                    w.portable_locator, w.metadata_json, w.created_at, w.updated_at, \
                    sw.subject_type AS owner_type, sw.subject_id AS owner_id, \
                    w.provider_key AS kind, wb.local_locator AS locator \
             FROM subject_workspaces sw JOIN workspaces w ON w.id = sw.workspace_id \
             LEFT JOIN workspace_bindings wb ON wb.workspace_id = w.id AND wb.installation_id = ? \
             WHERE w.id = ? AND sw.subject_type = ? AND sw.subject_id = ?",
        )
        .bind(&self.installation_id)
        .bind(workspace_id)
        .bind(subject_type.as_str())
        .bind(subject_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(legacy_workspace_from_row).transpose()
    }

    /// Updates portable descriptor fields without changing attachments or bindings.
    pub async fn update_workspace(
        &self,
        workspace_id: Uuid,
        display_name: &str,
        portable_locator: Option<&str>,
        metadata: serde_json::Value,
    ) -> Result<Option<Workspace>, StoreError> {
        let Some(existing) = self.get_workspace(workspace_id).await? else {
            return Ok(None);
        };
        workspace::validate_portable_locator(&existing.provider_key, portable_locator)?;
        let result = query(
            "UPDATE workspaces SET display_name = ?, portable_locator = ?, metadata_json = ?, \
             updated_at = ? WHERE id = ?",
        )
        .bind(display_name)
        .bind(portable_locator.map(str::trim))
        .bind(serde_json::to_string(&metadata)?)
        .bind(Utc::now())
        .bind(workspace_id)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Ok(None);
        }
        self.get_workspace(workspace_id).await
    }

    /// Deletes only cocli's logical record, attachments, and bindings.
    pub async fn delete_workspace(&self, workspace_id: Uuid) -> Result<bool, StoreError> {
        let result = query("DELETE FROM workspaces WHERE id = ?")
            .bind(workspace_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Creates or replaces the current installation's local binding and validates it.
    pub async fn bind_workspace(
        &self,
        workspace_id: Uuid,
        local_locator: &str,
        secret_ref: Option<&str>,
    ) -> Result<WorkspaceBinding, StoreError> {
        self.bind_workspace_for_installation(
            workspace_id,
            &self.installation_id,
            local_locator,
            secret_ref,
        )
        .await?;
        self.verify_workspace_binding(workspace_id).await
    }

    /// Persists a binding hint for an explicit installation without selecting it as current.
    pub async fn bind_workspace_for_installation(
        &self,
        workspace_id: Uuid,
        installation_id: &str,
        local_locator: &str,
        secret_ref: Option<&str>,
    ) -> Result<WorkspaceBinding, StoreError> {
        if self.get_workspace(workspace_id).await?.is_none() {
            return Err(StoreError::WorkspaceNotFound(workspace_id));
        }
        query(
            "INSERT INTO workspace_bindings \
             (workspace_id, installation_id, local_locator, state, capabilities_json, secret_ref, \
              last_verified_at, error_code, error_message) VALUES (?, ?, ?, 'resolving', '{}', ?, NULL, NULL, NULL) \
             ON CONFLICT(workspace_id, installation_id) DO UPDATE SET \
              local_locator = excluded.local_locator, state = 'resolving', secret_ref = excluded.secret_ref, \
              last_verified_at = NULL, error_code = NULL, error_message = NULL",
        )
        .bind(workspace_id)
        .bind(installation_id)
        .bind(local_locator)
        .bind(secret_ref)
        .execute(&self.pool)
        .await?;
        self.get_workspace_binding(workspace_id, installation_id)
            .await?
            .ok_or(StoreError::WorkspaceBindingNotFound(workspace_id))
    }

    /// Validates the current installation's binding through the built-in Provider boundary.
    pub async fn verify_workspace_binding(
        &self,
        workspace_id: Uuid,
    ) -> Result<WorkspaceBinding, StoreError> {
        let workspace = self
            .get_workspace(workspace_id)
            .await?
            .ok_or(StoreError::WorkspaceNotFound(workspace_id))?;
        let binding = self
            .current_workspace_binding(workspace_id)
            .await?
            .ok_or(StoreError::WorkspaceBindingNotFound(workspace_id))?;
        let validation = workspace::validate_workspace_binding(
            &workspace.provider_key,
            binding.local_locator.as_deref(),
        );
        let verified_at = Utc::now();
        query(
            "UPDATE workspace_bindings SET state = ?, capabilities_json = ?, last_verified_at = ?, \
             error_code = ?, error_message = ? WHERE workspace_id = ? AND installation_id = ?",
        )
        .bind(validation.state.as_str())
        .bind(serde_json::to_string(&validation.capabilities)?)
        .bind(verified_at)
        .bind(&validation.error_code)
        .bind(&validation.error_message)
        .bind(workspace_id)
        .bind(&self.installation_id)
        .execute(&self.pool)
        .await?;
        self.current_workspace_binding(workspace_id)
            .await?
            .ok_or(StoreError::WorkspaceBindingNotFound(workspace_id))
    }

    /// Resolves a ready current-machine binding to its local locator.
    pub async fn resolve_workspace(
        &self,
        workspace_id: Uuid,
    ) -> Result<Option<String>, StoreError> {
        let binding = self.verify_workspace_binding(workspace_id).await?;
        Ok((binding.state == WorkspaceBindingState::Ready)
            .then_some(binding.local_locator)
            .flatten())
    }

    /// Returns the current installation's binding only.
    pub async fn current_workspace_binding(
        &self,
        workspace_id: Uuid,
    ) -> Result<Option<WorkspaceBinding>, StoreError> {
        if let Some(binding) = self
            .get_workspace_binding(workspace_id, &self.installation_id)
            .await?
        {
            return Ok(Some(binding));
        }
        if self.get_workspace(workspace_id).await?.is_none() {
            return Ok(None);
        }
        Ok(Some(WorkspaceBinding {
            workspace_id,
            installation_id: self.installation_id.clone(),
            local_locator: None,
            state: WorkspaceBindingState::Unbound,
            capabilities: serde_json::json!({}),
            secret_ref: None,
            last_verified_at: None,
            error_code: Some("binding_missing".to_owned()),
            error_message: Some("workspace binding has no local locator".to_owned()),
        }))
    }

    /// Returns one installation-specific binding.
    pub async fn get_workspace_binding(
        &self,
        workspace_id: Uuid,
        installation_id: &str,
    ) -> Result<Option<WorkspaceBinding>, StoreError> {
        let row = query(
            "SELECT workspace_id, installation_id, local_locator, state, capabilities_json, \
                    secret_ref, last_verified_at, error_code, error_message \
             FROM workspace_bindings WHERE workspace_id = ? AND installation_id = ?",
        )
        .bind(workspace_id)
        .bind(installation_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(workspace_binding_from_row).transpose()
    }

    /// Lists all binding hints without treating a foreign installation as current.
    pub async fn list_workspace_bindings(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<WorkspaceBinding>, StoreError> {
        let rows = query(
            "SELECT workspace_id, installation_id, local_locator, state, capabilities_json, \
                    secret_ref, last_verified_at, error_code, error_message \
             FROM workspace_bindings WHERE workspace_id = ? ORDER BY installation_id",
        )
        .bind(workspace_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(workspace_binding_from_row).collect()
    }

    /// Updates an agent's delivery status.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the update or follow-up query fails.
    pub async fn set_agent_status(
        &self,
        agent_id: Uuid,
        status: AgentStatus,
    ) -> Result<Option<Agent>, StoreError> {
        query("UPDATE agents SET status = ? WHERE id = ?")
            .bind(status.as_str())
            .bind(agent_id)
            .execute(&self.pool)
            .await?;
        self.get_agent(agent_id).await
    }

    /// Updates an agent identity lifecycle status.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the update or follow-up query fails.
    pub async fn set_agent_lifecycle_status(
        &self,
        agent_id: Uuid,
        lifecycle_status: AgentLifecycleStatus,
    ) -> Result<Option<Agent>, StoreError> {
        query("UPDATE agents SET lifecycle_status = ? WHERE id = ?")
            .bind(lifecycle_status.as_str())
            .bind(agent_id)
            .execute(&self.pool)
            .await?;
        self.get_agent(agent_id).await
    }

    /// Returns one agent by identifier.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or persisted enum decoding fails.
    pub async fn get_agent(&self, agent_id: Uuid) -> Result<Option<Agent>, StoreError> {
        let row = query(
            "SELECT id, channel_id, name, description, instructions, runtime, model, work_dir, permission_mode, is_worker, owner_agent_id, status, lifecycle_status, \
             created_by_agent_id, created_by_channel_id, created_at \
             FROM agents WHERE id = ?",
        )
        .bind(agent_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(agent_row_from_sqlite)
            .transpose()?
            .map(Agent::try_from)
            .transpose()
    }

    /// Returns the compatibility/default channel for an agent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn default_channel_for_agent(
        &self,
        agent_id: Uuid,
    ) -> Result<Option<Uuid>, StoreError> {
        let channel_id: Option<Uuid> = query_scalar(
            "SELECT COALESCE( \
                (SELECT channel_id FROM agents WHERE id = ?), \
                (SELECT channel_id FROM channel_agents WHERE agent_id = ? ORDER BY joined_at, channel_id LIMIT 1) \
             )",
        )
        .bind(agent_id)
        .bind(agent_id)
        .fetch_optional(&self.pool)
        .await?
        .flatten();
        Ok(channel_id)
    }

    /// Deletes one agent and all dependent local state.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the delete fails.
    pub async fn delete_agent(&self, agent_id: Uuid) -> Result<(), StoreError> {
        let mut transaction = self.pool.begin().await?;
        query(
            "UPDATE cocli_installation SET assistant_agent_id = NULL WHERE assistant_agent_id = ?",
        )
        .bind(agent_id.to_string())
        .execute(&mut *transaction)
        .await?;
        query("DELETE FROM subject_workspaces WHERE subject_type = 'agent' AND subject_id = ?")
            .bind(agent_id)
            .execute(&mut *transaction)
            .await?;
        query("DELETE FROM agents WHERE id = ?")
            .bind(agent_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Returns the stable local capability token for one agent, creating it
    /// atomically on first use.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the token cannot be persisted or loaded.
    pub async fn ensure_agent_bridge_token(&self, agent_id: Uuid) -> Result<String, StoreError> {
        let now = Utc::now();
        let candidate = format!(
            "cocli_bridge_{}{}",
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple()
        );
        let mut transaction = self.pool.begin().await?;
        query(
            "INSERT INTO agent_bridge_tokens (agent_id, token, created_at, rotated_at) \
             VALUES (?, ?, ?, ?) ON CONFLICT(agent_id) DO NOTHING",
        )
        .bind(agent_id)
        .bind(candidate)
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await?;
        let token: String =
            query_scalar("SELECT token FROM agent_bridge_tokens WHERE agent_id = ?")
                .bind(agent_id)
                .fetch_one(&mut *transaction)
                .await?;
        transaction.commit().await?;
        Ok(token)
    }

    /// Loads one agent's bridge capability token.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn agent_bridge_token(&self, agent_id: Uuid) -> Result<Option<String>, StoreError> {
        query_scalar("SELECT token FROM agent_bridge_tokens WHERE agent_id = ?")
            .bind(agent_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(StoreError::from)
    }

    /// Appends a message with the next sequence number in its channel.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the transaction fails.
    pub async fn append_message(
        &self,
        channel_id: Uuid,
        agent_id: Option<Uuid>,
        role: MessageRole,
        content: &str,
    ) -> Result<Message, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let row = query(
            "INSERT INTO messages \
             (id, channel_id, seq, agent_id, role, content, created_at) \
             SELECT ?, ?, COALESCE(MAX(seq), 0) + 1, ?, ?, ?, ? \
             FROM messages WHERE channel_id = ? \
             RETURNING id, channel_id, seq, agent_id, role, content, created_at",
        )
        .bind(Uuid::new_v4())
        .bind(channel_id)
        .bind(agent_id)
        .bind(role.as_str())
        .bind(content)
        .bind(Utc::now())
        .bind(channel_id)
        .fetch_one(&mut *transaction)
        .await?;
        transaction.commit().await?;
        message_row_from_sqlite(row)?.try_into()
    }

    /// Atomically appends a user message and queues it for every running
    /// agent in the channel.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when either the message or any delivery cannot
    /// be persisted. The whole transaction is rolled back on failure.
    pub async fn append_user_message_with_deliveries(
        &self,
        channel_id: Uuid,
        content: &str,
    ) -> Result<Message, StoreError> {
        let now = Utc::now();
        let mut transaction = self.pool.begin().await?;
        let row = query(
            "INSERT INTO messages \
             (id, channel_id, seq, agent_id, role, content, created_at) \
             SELECT ?, ?, COALESCE(MAX(seq), 0) + 1, NULL, ?, ?, ? \
             FROM messages WHERE channel_id = ? \
             RETURNING id, channel_id, seq, agent_id, role, content, created_at",
        )
        .bind(Uuid::new_v4())
        .bind(channel_id)
        .bind(MessageRole::User.as_str())
        .bind(content)
        .bind(now)
        .bind(channel_id)
        .fetch_one(&mut *transaction)
        .await?;
        let message: Message = message_row_from_sqlite(row)?.try_into()?;
        let agent_ids: Vec<Uuid> = query_scalar(
            "SELECT agents.id FROM agents \
             INNER JOIN channel_agents ON channel_agents.agent_id = agents.id \
             WHERE channel_agents.channel_id = ? \
               AND agents.status = ? \
               AND agents.lifecycle_status = 'active' \
               AND channel_agents.delivery_policy = 'subscribed' \
             ORDER BY channel_agents.joined_at, agents.id",
        )
        .bind(channel_id)
        .bind(AgentStatus::Running.as_str())
        .fetch_all(&mut *transaction)
        .await?;
        for agent_id in agent_ids {
            query(
                "INSERT INTO delivery_queue \
                 (id, agent_id, channel_id, message_id, seq, state, attempts, \
                  next_attempt_at, last_error, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, 0, ?, NULL, ?, ?)",
            )
            .bind(Uuid::new_v4())
            .bind(agent_id)
            .bind(message.channel_id)
            .bind(message.id)
            .bind(message.seq)
            .bind(DeliveryState::Pending.as_str())
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(message)
    }

    /// Lists a channel's messages in sequence order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or persisted enum decoding fails.
    pub async fn list_messages(&self, channel_id: Uuid) -> Result<Vec<Message>, StoreError> {
        let rows = query(
            "SELECT id, channel_id, seq, agent_id, role, content, created_at \
             FROM messages WHERE channel_id = ? ORDER BY seq",
        )
        .bind(channel_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(message_row_from_sqlite)
            .map(|row| row.and_then(Message::try_from))
            .collect()
    }

    /// Lists a bounded message page in ascending sequence order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or persisted enum decoding fails.
    pub async fn list_message_page(
        &self,
        channel_id: Uuid,
        limit: i64,
        before: Option<i64>,
        after: Option<i64>,
    ) -> Result<Vec<Message>, StoreError> {
        let rows = query(
            "SELECT id, channel_id, seq, agent_id, role, content, created_at \
             FROM messages \
             WHERE channel_id = ? \
               AND (? IS NULL OR seq < ?) \
               AND (? IS NULL OR seq > ?) \
             ORDER BY seq DESC LIMIT ?",
        )
        .bind(channel_id)
        .bind(before)
        .bind(before)
        .bind(after)
        .bind(after)
        .bind(limit.clamp(1, 200))
        .fetch_all(&self.pool)
        .await?;
        let mut messages: Vec<Message> = rows
            .into_iter()
            .map(message_row_from_sqlite)
            .map(|row| row.and_then(Message::try_from))
            .collect::<Result<_, _>>()?;
        messages.reverse();
        Ok(messages)
    }

    /// Consumes unread channel messages for one agent and advances its cursor.
    ///
    /// Messages authored by the same agent are skipped. The cursor is also
    /// advanced when a durable delivery completes, so the source message does
    /// not reappear through `check_messages`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the transaction fails.
    pub async fn consume_agent_inbox(
        &self,
        agent_id: Uuid,
        limit: i64,
    ) -> Result<Vec<Message>, StoreError> {
        let channel_id = match self.default_channel_for_agent(agent_id).await? {
            Some(channel_id) => channel_id,
            None => return Ok(Vec::new()),
        };
        let mut transaction = self.pool.begin().await?;
        let cursor: i64 = query_scalar(
            "SELECT COALESCE( \
                 (SELECT last_read_seq FROM agent_inbox_state WHERE agent_id = ?), 0)",
        )
        .bind(agent_id)
        .fetch_one(&mut *transaction)
        .await?;
        let rows = query(
            "SELECT id, channel_id, seq, agent_id, role, content, created_at \
             FROM messages \
             WHERE channel_id = ? AND seq > ? \
               AND (agent_id IS NULL OR agent_id != ?) \
             ORDER BY seq LIMIT ?",
        )
        .bind(channel_id)
        .bind(cursor)
        .bind(agent_id)
        .bind(limit.clamp(1, 200))
        .fetch_all(&mut *transaction)
        .await?;
        let messages: Vec<Message> = rows
            .into_iter()
            .map(message_row_from_sqlite)
            .map(|row| row.and_then(Message::try_from))
            .collect::<Result<_, _>>()?;
        if let Some(last) = messages.last() {
            upsert_inbox_cursor(&mut transaction, agent_id, last.seq, Utc::now()).await?;
        }
        transaction.commit().await?;
        Ok(messages)
    }

    /// Stores or updates one agent's current-work anchor.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn set_working_state(
        &self,
        agent_id: Uuid,
        summary: &str,
        channel_name: Option<&str>,
        task_number: Option<i64>,
        next_step_hint: Option<&str>,
    ) -> Result<WorkingState, StoreError> {
        let now = Utc::now();
        query(
            "INSERT INTO agent_working_state \
             (agent_id, summary, channel_name, task_number, next_step_hint, started_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(agent_id) DO UPDATE SET \
               summary = excluded.summary, channel_name = excluded.channel_name, \
               task_number = excluded.task_number, next_step_hint = excluded.next_step_hint, \
               updated_at = excluded.updated_at",
        )
        .bind(agent_id)
        .bind(summary)
        .bind(channel_name)
        .bind(task_number)
        .bind(next_step_hint)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?;
        self.get_working_state(agent_id)
            .await?
            .ok_or(StoreError::InvalidValue {
                kind: "working state",
                value: agent_id.to_string(),
            })
    }

    /// Returns one agent's current-work anchor.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn get_working_state(
        &self,
        agent_id: Uuid,
    ) -> Result<Option<WorkingState>, StoreError> {
        let row = query(
            "SELECT agent_id, summary, channel_name, task_number, next_step_hint, \
             started_at, updated_at FROM agent_working_state WHERE agent_id = ?",
        )
        .bind(agent_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(working_state_from_row).transpose()
    }

    /// Clears one agent's current-work anchor.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn clear_working_state(&self, agent_id: Uuid) -> Result<bool, StoreError> {
        let result = query("DELETE FROM agent_working_state WHERE agent_id = ?")
            .bind(agent_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Creates a task with the next channel-local task number.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the insert or row decoding fails.
    pub async fn create_task(
        &self,
        channel_id: Uuid,
        title: &str,
        message_id: Option<Uuid>,
        created_by_agent_id: Option<Uuid>,
    ) -> Result<Task, StoreError> {
        let title = title.chars().take(100).collect::<String>();
        let now = Utc::now();
        let row = query(
            "INSERT INTO tasks \
             (id, channel_id, message_id, task_number, title, status, \
              created_by_agent_id, created_at, updated_at) \
             SELECT ?, ?, ?, COALESCE(MAX(task_number), 0) + 1, ?, 'todo', ?, ?, ? \
             FROM tasks WHERE channel_id = ? \
             RETURNING id",
        )
        .bind(Uuid::new_v4())
        .bind(channel_id)
        .bind(message_id)
        .bind(title)
        .bind(created_by_agent_id)
        .bind(now)
        .bind(now)
        .bind(channel_id)
        .fetch_one(&self.pool)
        .await?;
        let task_id: Uuid = row.try_get("id")?;
        self.get_task_by_id(task_id)
            .await?
            .ok_or(StoreError::InvalidValue {
                kind: "task",
                value: task_id.to_string(),
            })
    }

    /// Lists tasks for one channel in task-number order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or row decoding fails.
    pub async fn list_tasks(
        &self,
        channel_id: Uuid,
        status: Option<TaskStatus>,
    ) -> Result<Vec<Task>, StoreError> {
        let rows = if let Some(status) = status {
            query(
                "SELECT t.id, t.channel_id, t.message_id, t.task_number, t.title, \
                 t.status, t.progress, t.assignee_id, a.name AS assignee_name, \
                 t.created_by_agent_id, t.created_at, t.updated_at \
                 FROM tasks t LEFT JOIN agents a ON a.id = t.assignee_id \
                 WHERE t.channel_id = ? AND t.status = ? ORDER BY t.task_number",
            )
            .bind(channel_id)
            .bind(status.as_str())
            .fetch_all(&self.pool)
            .await?
        } else {
            query(
                "SELECT t.id, t.channel_id, t.message_id, t.task_number, t.title, \
                 t.status, t.progress, t.assignee_id, a.name AS assignee_name, \
                 t.created_by_agent_id, t.created_at, t.updated_at \
                 FROM tasks t LEFT JOIN agents a ON a.id = t.assignee_id \
                 WHERE t.channel_id = ? ORDER BY t.task_number",
            )
            .bind(channel_id)
            .fetch_all(&self.pool)
            .await?
        };
        rows.into_iter()
            .map(task_row_from_sqlite)
            .map(|row| row.and_then(Task::try_from))
            .collect()
    }

    /// Returns one task by channel-local number.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or row decoding fails.
    pub async fn get_task(
        &self,
        channel_id: Uuid,
        task_number: i64,
    ) -> Result<Option<Task>, StoreError> {
        let row = query(
            "SELECT t.id, t.channel_id, t.message_id, t.task_number, t.title, \
             t.status, t.progress, t.assignee_id, a.name AS assignee_name, \
             t.created_by_agent_id, t.created_at, t.updated_at \
             FROM tasks t LEFT JOIN agents a ON a.id = t.assignee_id \
             WHERE t.channel_id = ? AND t.task_number = ?",
        )
        .bind(channel_id)
        .bind(task_number)
        .fetch_optional(&self.pool)
        .await?;
        row.map(task_row_from_sqlite)
            .transpose()?
            .map(Task::try_from)
            .transpose()
    }

    /// Returns the task linked to one source message.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or row decoding fails.
    pub async fn get_task_by_message(
        &self,
        channel_id: Uuid,
        message_id: Uuid,
    ) -> Result<Option<Task>, StoreError> {
        let row = query(
            "SELECT t.id, t.channel_id, t.message_id, t.task_number, t.title, \
             t.status, t.progress, t.assignee_id, a.name AS assignee_name, \
             t.created_by_agent_id, t.created_at, t.updated_at \
             FROM tasks t LEFT JOIN agents a ON a.id = t.assignee_id \
             WHERE t.channel_id = ? AND t.message_id = ?",
        )
        .bind(channel_id)
        .bind(message_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(task_row_from_sqlite)
            .transpose()?
            .map(Task::try_from)
            .transpose()
    }

    /// Claims an unassigned task for one local agent.
    ///
    /// # Errors
    ///
    /// Returns a typed task error when the task is absent, assigned, or blocked.
    pub async fn claim_task(
        &self,
        channel_id: Uuid,
        task_number: i64,
        agent_id: Uuid,
    ) -> Result<Task, StoreError> {
        let existing = self
            .get_task(channel_id, task_number)
            .await?
            .ok_or(StoreError::TaskNotFound { task_number })?;
        if existing.assignee_id == Some(agent_id) {
            return Ok(existing);
        }
        if existing.assignee_id.is_some() {
            return Err(StoreError::TaskAlreadyClaimed { task_number });
        }
        if !self.dependencies_met(channel_id, task_number).await? {
            return Err(StoreError::TaskUnmetDependencies { task_number });
        }
        let now = Utc::now();
        let result = query(
            "UPDATE tasks SET assignee_id = ?, \
             status = CASE WHEN status = 'todo' THEN 'in_progress' ELSE status END, \
             updated_at = ? \
             WHERE channel_id = ? AND task_number = ? AND assignee_id IS NULL",
        )
        .bind(agent_id)
        .bind(now)
        .bind(channel_id)
        .bind(task_number)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::TaskAlreadyClaimed { task_number });
        }
        self.get_task(channel_id, task_number)
            .await?
            .ok_or(StoreError::TaskNotFound { task_number })
    }

    /// Clears a task's assignee, returning active work to `todo`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::TaskNotFound`] when the task is absent.
    pub async fn unclaim_task(
        &self,
        channel_id: Uuid,
        task_number: i64,
    ) -> Result<Task, StoreError> {
        let now = Utc::now();
        let result = query(
            "UPDATE tasks SET assignee_id = NULL, \
             status = CASE WHEN status = 'in_progress' THEN 'todo' ELSE status END, \
             updated_at = ? WHERE channel_id = ? AND task_number = ?",
        )
        .bind(now)
        .bind(channel_id)
        .bind(task_number)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::TaskNotFound { task_number });
        }
        self.get_task(channel_id, task_number)
            .await?
            .ok_or(StoreError::TaskNotFound { task_number })
    }

    /// Advances a task through the local lifecycle.
    ///
    /// # Errors
    ///
    /// Returns a typed error for absent tasks or invalid transitions.
    pub async fn update_task_status(
        &self,
        channel_id: Uuid,
        task_number: i64,
        status: TaskStatus,
        progress: Option<&str>,
    ) -> Result<Task, StoreError> {
        let existing = self
            .get_task(channel_id, task_number)
            .await?
            .ok_or(StoreError::TaskNotFound { task_number })?;
        if !existing.status.can_transition_to(status) {
            return Err(StoreError::InvalidTaskTransition {
                from: existing.status.as_str().to_owned(),
                to: status.as_str().to_owned(),
            });
        }
        if existing.status == status && progress.is_none() {
            return Ok(existing);
        }
        let now = Utc::now();
        if let Some(progress) = progress {
            query(
                "UPDATE tasks SET status = ?, progress = ?, updated_at = ? \
                 WHERE channel_id = ? AND task_number = ?",
            )
            .bind(status.as_str())
            .bind(progress)
            .bind(now)
            .bind(channel_id)
            .bind(task_number)
            .execute(&self.pool)
            .await?;
        } else {
            query(
                "UPDATE tasks SET status = ?, updated_at = ? \
                 WHERE channel_id = ? AND task_number = ?",
            )
            .bind(status.as_str())
            .bind(now)
            .bind(channel_id)
            .bind(task_number)
            .execute(&self.pool)
            .await?;
        }
        self.get_task(channel_id, task_number)
            .await?
            .ok_or(StoreError::TaskNotFound { task_number })
    }

    /// Adds an acyclic dependency between two tasks in the same channel.
    ///
    /// # Errors
    ///
    /// Returns a typed error for missing tasks, self-dependency, or a cycle.
    pub async fn add_task_dependency(
        &self,
        channel_id: Uuid,
        task_number: i64,
        depends_on: i64,
    ) -> Result<(), StoreError> {
        if task_number == depends_on {
            return Err(StoreError::TaskDependencySelf);
        }
        for number in [task_number, depends_on] {
            if self.get_task(channel_id, number).await?.is_none() {
                return Err(StoreError::TaskNotFound {
                    task_number: number,
                });
            }
        }
        let creates_cycle: i64 = query_scalar(
            "WITH RECURSIVE reachable(task_number) AS ( \
               SELECT depends_on FROM task_dependencies \
               WHERE channel_id = ? AND task_number = ? \
               UNION \
               SELECT dependency.depends_on FROM task_dependencies dependency \
               JOIN reachable ON dependency.task_number = reachable.task_number \
               WHERE dependency.channel_id = ? \
             ) \
             SELECT EXISTS(SELECT 1 FROM reachable WHERE task_number = ?)",
        )
        .bind(channel_id)
        .bind(depends_on)
        .bind(channel_id)
        .bind(task_number)
        .fetch_one(&self.pool)
        .await?;
        if creates_cycle != 0 {
            return Err(StoreError::TaskDependencyCycle);
        }
        query(
            "INSERT OR IGNORE INTO task_dependencies \
             (channel_id, task_number, depends_on, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(channel_id)
        .bind(task_number)
        .bind(depends_on)
        .bind(Utc::now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Removes one dependency edge.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the delete fails.
    pub async fn remove_task_dependency(
        &self,
        channel_id: Uuid,
        task_number: i64,
        depends_on: i64,
    ) -> Result<bool, StoreError> {
        let result = query(
            "DELETE FROM task_dependencies \
             WHERE channel_id = ? AND task_number = ? AND depends_on = ?",
        )
        .bind(channel_id)
        .bind(task_number)
        .bind(depends_on)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Returns the task numbers this task depends on.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn get_task_dependencies(
        &self,
        channel_id: Uuid,
        task_number: i64,
    ) -> Result<Vec<i64>, StoreError> {
        let rows = query(
            "SELECT depends_on FROM task_dependencies \
             WHERE channel_id = ? AND task_number = ? ORDER BY depends_on",
        )
        .bind(channel_id)
        .bind(task_number)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| row.try_get("depends_on").map_err(StoreError::from))
            .collect()
    }

    async fn dependencies_met(
        &self,
        channel_id: Uuid,
        task_number: i64,
    ) -> Result<bool, StoreError> {
        let count: i64 = query_scalar(
            "SELECT COUNT(*) FROM task_dependencies dependency \
             JOIN tasks prerequisite \
               ON prerequisite.channel_id = dependency.channel_id \
              AND prerequisite.task_number = dependency.depends_on \
             WHERE dependency.channel_id = ? AND dependency.task_number = ? \
               AND prerequisite.status != 'done'",
        )
        .bind(channel_id)
        .bind(task_number)
        .fetch_one(&self.pool)
        .await?;
        Ok(count == 0)
    }

    /// Returns one persisted message by identifier.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or persisted enum decoding fails.
    pub async fn get_message(&self, message_id: Uuid) -> Result<Option<Message>, StoreError> {
        let row = query(
            "SELECT id, channel_id, seq, agent_id, role, content, created_at \
             FROM messages WHERE id = ?",
        )
        .bind(message_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(message_row_from_sqlite)
            .transpose()?
            .map(Message::try_from)
            .transpose()
    }

    /// Enqueues one durable delivery per agent, ignoring duplicate message-agent pairs.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the transaction fails.
    pub async fn enqueue_deliveries(
        &self,
        message: &Message,
        agent_ids: &[Uuid],
    ) -> Result<Vec<Delivery>, StoreError> {
        let now = Utc::now();
        let mut transaction = self.pool.begin().await?;
        for agent_id in agent_ids {
            query(
                "INSERT OR IGNORE INTO delivery_queue \
                 (id, agent_id, channel_id, message_id, seq, state, attempts, \
                  next_attempt_at, last_error, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, 0, ?, NULL, ?, ?)",
            )
            .bind(Uuid::new_v4())
            .bind(agent_id)
            .bind(message.channel_id)
            .bind(message.id)
            .bind(message.seq)
            .bind(DeliveryState::Pending.as_str())
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        self.list_message_deliveries(message.id).await
    }

    /// Lists durable deliveries for one source message.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or persisted enum decoding fails.
    pub async fn list_message_deliveries(
        &self,
        message_id: Uuid,
    ) -> Result<Vec<Delivery>, StoreError> {
        let rows = query(
            "SELECT id, agent_id, channel_id, message_id, seq, state, attempts, \
             next_attempt_at, last_error, created_at, updated_at \
             FROM delivery_queue WHERE message_id = ? ORDER BY created_at, agent_id",
        )
        .bind(message_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(delivery_row_from_sqlite)
            .map(|row| row.and_then(Delivery::try_from))
            .collect()
    }

    /// Atomically reserves due deliveries and increments their attempt generation.
    ///
    /// This local implementation has one worker, so a transaction with guarded
    /// updates provides the same no-double-reserve invariant without
    /// `FOR UPDATE SKIP LOCKED`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the transaction fails.
    pub async fn reserve_due_deliveries(
        &self,
        limit: i64,
        max_attempts: i64,
        now: DateTime<Utc>,
    ) -> Result<Vec<Delivery>, StoreError> {
        let limit = limit.max(1);
        let max_attempts = max_attempts.max(1);
        let mut transaction = self.pool.begin().await?;
        let rows = query(
            "SELECT id, agent_id, channel_id, message_id, seq, state, attempts, \
             next_attempt_at, last_error, created_at, updated_at \
             FROM delivery_queue \
             WHERE state = 'pending' AND next_attempt_at <= ? AND attempts < ? \
               AND EXISTS (SELECT 1 FROM agents \
                           WHERE agents.id = delivery_queue.agent_id \
                             AND agents.status = 'running') \
             ORDER BY next_attempt_at, created_at, id LIMIT ?",
        )
        .bind(now)
        .bind(max_attempts)
        .bind(limit)
        .fetch_all(&mut *transaction)
        .await?;
        let candidates: Vec<Delivery> = rows
            .into_iter()
            .map(delivery_row_from_sqlite)
            .map(|row| row.and_then(Delivery::try_from))
            .collect::<Result<_, _>>()?;
        let mut reserved = Vec::with_capacity(candidates.len());
        for mut delivery in candidates {
            let result = query(
                "UPDATE delivery_queue \
                 SET state = 'in_flight', attempts = attempts + 1, \
                     last_error = NULL, accepted_at = NULL, updated_at = ? \
                 WHERE id = ? AND state = 'pending'",
            )
            .bind(now)
            .bind(delivery.id)
            .execute(&mut *transaction)
            .await?;
            if result.rows_affected() == 1 {
                delivery.state = DeliveryState::InFlight;
                delivery.attempts = delivery.attempts.saturating_add(1);
                delivery.last_error = None;
                delivery.updated_at = now;
                reserved.push(delivery);
            }
        }
        transaction.commit().await?;
        Ok(reserved)
    }

    /// Reserves one specific pending delivery when it is due.
    ///
    /// Returns `None` when another worker already reserved it, it is delayed,
    /// or its retry budget is exhausted.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the update or follow-up query fails.
    pub async fn reserve_delivery(
        &self,
        delivery_id: Uuid,
        max_attempts: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<Delivery>, StoreError> {
        let result = query(
            "UPDATE delivery_queue \
             SET state = 'in_flight', attempts = attempts + 1, \
                 last_error = NULL, accepted_at = NULL, updated_at = ? \
             WHERE id = ? AND state = 'pending' \
               AND next_attempt_at <= ? AND attempts < ? \
               AND EXISTS (SELECT 1 FROM agents \
                           WHERE agents.id = delivery_queue.agent_id \
                             AND agents.status = 'running')",
        )
        .bind(now)
        .bind(delivery_id)
        .bind(now)
        .bind(max_attempts.max(1))
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Ok(None);
        }
        self.get_delivery(delivery_id).await
    }

    /// Makes pending deliveries for a started agent immediately retryable.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the update fails.
    pub async fn nudge_agent_deliveries(&self, agent_id: Uuid) -> Result<u64, StoreError> {
        let now = Utc::now();
        let result = query(
            "UPDATE delivery_queue \
             SET next_attempt_at = ?, updated_at = ? \
             WHERE agent_id = ? AND state = 'pending'",
        )
        .bind(now)
        .bind(now)
        .bind(agent_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// Records that the Runtime took an in-flight delivery into a turn.
    ///
    /// A delivery that fails after this point is exhausted instead of being
    /// retried automatically, because the turn may already have side effects.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the update fails.
    pub async fn mark_delivery_accepted(&self, delivery_id: Uuid) -> Result<(), StoreError> {
        let now = Utc::now();
        query(
            "UPDATE delivery_queue SET accepted_at = ?, updated_at = ? \
             WHERE id = ? AND state = 'in_flight'",
        )
        .bind(now)
        .bind(now)
        .bind(delivery_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Requeues an exhausted delivery with a fresh retry budget.
    ///
    /// Returns `None` when the delivery does not exist or is not exhausted.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the update or follow-up query fails.
    pub async fn retry_delivery(&self, delivery_id: Uuid) -> Result<Option<Delivery>, StoreError> {
        let now = Utc::now();
        let row = query(
            "UPDATE delivery_queue \
             SET state = 'pending', attempts = 0, next_attempt_at = ?, \
                 last_error = NULL, accepted_at = NULL, updated_at = ? \
             WHERE id = ? AND state = 'exhausted' \
             RETURNING id, agent_id, channel_id, message_id, seq, state, attempts, \
             next_attempt_at, last_error, created_at, updated_at",
        )
        .bind(now)
        .bind(now)
        .bind(delivery_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(delivery_row_from_sqlite)
            .transpose()?
            .map(Delivery::try_from)
            .transpose()
    }

    /// Lists a channel's deliveries that have not completed yet.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or persisted enum decoding fails.
    pub async fn list_open_channel_deliveries(
        &self,
        channel_id: Uuid,
    ) -> Result<Vec<Delivery>, StoreError> {
        let rows = query(
            "SELECT id, agent_id, channel_id, message_id, seq, state, attempts, \
             next_attempt_at, last_error, created_at, updated_at \
             FROM delivery_queue WHERE channel_id = ? ORDER BY seq, created_at, agent_id",
        )
        .bind(channel_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(delivery_row_from_sqlite)
            .map(|row| row.and_then(Delivery::try_from))
            .collect()
    }

    /// Returns an in-flight delivery to the retry queue or exhausts it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the update fails.
    pub async fn defer_delivery(
        &self,
        delivery_id: Uuid,
        error: &str,
        next_attempt_at: DateTime<Utc>,
        max_attempts: i64,
    ) -> Result<Option<Delivery>, StoreError> {
        let now = Utc::now();
        query(
            "UPDATE delivery_queue \
             SET state = CASE WHEN attempts >= ? THEN 'exhausted' ELSE 'pending' END, \
                 next_attempt_at = ?, last_error = ?, updated_at = ? \
             WHERE id = ? AND state = 'in_flight'",
        )
        .bind(max_attempts.max(1))
        .bind(next_attempt_at)
        .bind(error)
        .bind(now)
        .bind(delivery_id)
        .execute(&self.pool)
        .await?;
        self.get_delivery(delivery_id).await
    }

    /// Releases all in-flight rows after a process restart.
    ///
    /// Rows the Runtime had not accepted go back to the queue. Rows it had
    /// accepted were interrupted mid-turn, so they are exhausted for the user
    /// to retry instead of being run again automatically.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the transaction fails.
    pub async fn release_in_flight_deliveries(&self) -> Result<u64, StoreError> {
        let now = Utc::now();
        let mut transaction = self.pool.begin().await?;
        let interrupted = query(
            "UPDATE delivery_queue \
             SET state = 'exhausted', last_error = ?, updated_at = ? \
             WHERE state = 'in_flight' AND accepted_at IS NOT NULL",
        )
        .bind(INTERRUPTED_BY_RESTART)
        .bind(now)
        .execute(&mut *transaction)
        .await?;
        let released = query(
            "UPDATE delivery_queue \
             SET state = 'pending', next_attempt_at = ?, updated_at = ? \
             WHERE state = 'in_flight'",
        )
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(interrupted.rows_affected() + released.rows_affected())
    }

    /// Persists an assistant reply and removes its delivery in one transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the transaction fails.
    pub async fn complete_delivery(
        &self,
        delivery: &Delivery,
        content: &str,
    ) -> Result<Message, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let deleted = query("DELETE FROM delivery_queue WHERE id = ? AND state = 'in_flight'")
            .bind(delivery.id)
            .execute(&mut *transaction)
            .await?;
        if deleted.rows_affected() != 1 {
            return Err(StoreError::DeliveryNotInFlight(delivery.id));
        }
        upsert_inbox_cursor(
            &mut transaction,
            delivery.agent_id,
            delivery.seq,
            Utc::now(),
        )
        .await?;
        let row = query(
            "INSERT INTO messages \
             (id, channel_id, seq, agent_id, role, content, created_at) \
             SELECT ?, ?, COALESCE(MAX(seq), 0) + 1, ?, ?, ?, ? \
             FROM messages WHERE channel_id = ? \
             RETURNING id, channel_id, seq, agent_id, role, content, created_at",
        )
        .bind(Uuid::new_v4())
        .bind(delivery.channel_id)
        .bind(delivery.agent_id)
        .bind(MessageRole::Assistant.as_str())
        .bind(content)
        .bind(Utc::now())
        .bind(delivery.channel_id)
        .fetch_one(&mut *transaction)
        .await?;
        transaction.commit().await?;
        message_row_from_sqlite(row)?.try_into()
    }

    /// Returns aggregate durable-delivery backlog state.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query fails.
    pub async fn delivery_stats(&self, now: DateTime<Utc>) -> Result<DeliveryStats, StoreError> {
        let row = query(
            "SELECT \
             SUM(CASE WHEN state = 'pending' THEN 1 ELSE 0 END) AS pending, \
             SUM(CASE WHEN state = 'in_flight' THEN 1 ELSE 0 END) AS in_flight, \
             SUM(CASE WHEN state = 'exhausted' THEN 1 ELSE 0 END) AS exhausted, \
             SUM(CASE WHEN state = 'pending' AND next_attempt_at <= ? THEN 1 ELSE 0 END) AS ready, \
             COALESCE(MAX(attempts), 0) AS max_attempts \
             FROM delivery_queue",
        )
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        Ok(DeliveryStats {
            pending: row
                .try_get::<Option<i64>, _>("pending")?
                .unwrap_or_default(),
            in_flight: row
                .try_get::<Option<i64>, _>("in_flight")?
                .unwrap_or_default(),
            exhausted: row
                .try_get::<Option<i64>, _>("exhausted")?
                .unwrap_or_default(),
            ready: row.try_get::<Option<i64>, _>("ready")?.unwrap_or_default(),
            max_attempts: row.try_get("max_attempts")?,
        })
    }

    /// Records one runtime session start.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the insert or row decoding fails.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_agent_session(
        &self,
        agent_id: Uuid,
        channel_id: Option<Uuid>,
        session_id: &str,
        launch_id: Option<&str>,
        parent_session_id: Option<Uuid>,
        session_type: &str,
        started_at: DateTime<Utc>,
    ) -> Result<AgentSession, StoreError> {
        let row = query(
            "INSERT INTO agent_sessions \
             (id, agent_id, session_id, launch_id, channel_id, parent_session_id, \
              session_type, started_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             RETURNING id, agent_id, session_id, launch_id, channel_id, parent_session_id, \
               end_reason, turn_count, input_tokens, output_tokens, cost_usd, context_window, \
               session_type, scope, parent_chat_session_id, task_summary, files_changed, \
               task_success, started_at, ended_at",
        )
        .bind(Uuid::new_v4())
        .bind(agent_id)
        .bind(session_id)
        .bind(launch_id)
        .bind(channel_id)
        .bind(parent_session_id)
        .bind(normalized_session_type(session_type))
        .bind(started_at)
        .fetch_one(&self.pool)
        .await?;
        agent_session_from_row(row)
    }

    /// Marks one launch's newest open session as ended.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when serialization or the update fails.
    pub async fn finish_agent_session(
        &self,
        agent_id: Uuid,
        launch_id: &str,
        finish: &AgentSessionFinish,
    ) -> Result<bool, StoreError> {
        let files_changed = finish
            .files_changed
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let result = query(
            "UPDATE agent_sessions SET end_reason = ?, turn_count = ?, input_tokens = ?, \
               output_tokens = ?, cost_usd = ?, context_window = ?, task_summary = ?, \
               files_changed = ?, task_success = ?, ended_at = ? \
             WHERE id = (SELECT id FROM agent_sessions \
               WHERE agent_id = ? AND launch_id = ? AND ended_at IS NULL \
               ORDER BY started_at DESC LIMIT 1)",
        )
        .bind(&finish.end_reason)
        .bind(finish.turn_count)
        .bind(finish.input_tokens)
        .bind(finish.output_tokens)
        .bind(finish.cost_usd)
        .bind(finish.context_window)
        .bind(&finish.task_summary)
        .bind(files_changed)
        .bind(finish.task_success.map(i64::from))
        .bind(finish.ended_at)
        .bind(agent_id)
        .bind(launch_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Closes every runtime session left open by a previous server process.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when reconciliation fails.
    pub async fn close_stale_agent_sessions(
        &self,
        reason: &str,
        ended_at: DateTime<Utc>,
    ) -> Result<u64, StoreError> {
        let result =
            query("UPDATE agent_sessions SET end_reason = ?, ended_at = ? WHERE ended_at IS NULL")
                .bind(reason)
                .bind(ended_at)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected())
    }

    /// Lists recent sessions for one agent, optionally filtered by type.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or row decoding fails.
    pub async fn list_agent_sessions(
        &self,
        agent_id: Uuid,
        limit: i64,
        session_type: Option<&str>,
    ) -> Result<Vec<AgentSession>, StoreError> {
        let rows = if let Some(session_type) = session_type.filter(|value| !value.is_empty()) {
            query(
                "SELECT id, agent_id, session_id, launch_id, channel_id, parent_session_id, \
                   end_reason, turn_count, input_tokens, output_tokens, cost_usd, context_window, \
                   session_type, scope, parent_chat_session_id, task_summary, files_changed, \
                   task_success, started_at, ended_at \
                 FROM agent_sessions WHERE agent_id = ? AND session_type = ? \
                 ORDER BY started_at DESC LIMIT ?",
            )
            .bind(agent_id)
            .bind(session_type)
            .bind(limit.clamp(1, 100))
            .fetch_all(&self.pool)
            .await?
        } else {
            query(
                "SELECT id, agent_id, session_id, launch_id, channel_id, parent_session_id, \
                   end_reason, turn_count, input_tokens, output_tokens, cost_usd, context_window, \
                   session_type, scope, parent_chat_session_id, task_summary, files_changed, \
                   task_success, started_at, ended_at \
                 FROM agent_sessions WHERE agent_id = ? \
                 ORDER BY started_at DESC LIMIT ?",
            )
            .bind(agent_id)
            .bind(limit.clamp(1, 100))
            .fetch_all(&self.pool)
            .await?
        };
        rows.into_iter().map(agent_session_from_row).collect()
    }

    /// Returns the newest active runtime session for one agent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or row decoding fails.
    pub async fn current_agent_session(
        &self,
        agent_id: Uuid,
    ) -> Result<Option<AgentSession>, StoreError> {
        let row = query(
            "SELECT id, agent_id, session_id, launch_id, channel_id, parent_session_id, \
               end_reason, turn_count, input_tokens, output_tokens, cost_usd, context_window, \
               session_type, scope, parent_chat_session_id, task_summary, files_changed, \
               task_success, started_at, ended_at \
             FROM agent_sessions WHERE agent_id = ? AND ended_at IS NULL \
             ORDER BY started_at DESC LIMIT 1",
        )
        .bind(agent_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(agent_session_from_row).transpose()
    }

    /// Inserts or replaces one completed turn and refreshes its session aggregates.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when serialization or the transaction fails.
    pub async fn upsert_agent_turn(&self, turn: &NewAgentTurn) -> Result<AgentTurn, StoreError> {
        let id = Uuid::new_v4();
        let entries = serde_json::to_string(&turn.entries)?;
        let mut transaction = self.pool.begin().await?;
        query(
            "INSERT INTO agent_turns \
             (id, agent_id, session_id, launch_id, turn_number, started_at, ended_at, \
              input_tokens, output_tokens, cost_usd, context_window, entries, session_type, \
              channel_id, source_message_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(agent_id, launch_id, turn_number) DO UPDATE SET \
               session_id = excluded.session_id, started_at = excluded.started_at, \
               ended_at = excluded.ended_at, input_tokens = excluded.input_tokens, \
               output_tokens = excluded.output_tokens, cost_usd = excluded.cost_usd, \
               context_window = excluded.context_window, entries = excluded.entries, \
               session_type = excluded.session_type, channel_id = excluded.channel_id, \
               source_message_id = excluded.source_message_id",
        )
        .bind(id)
        .bind(turn.agent_id)
        .bind(&turn.session_id)
        .bind(&turn.launch_id)
        .bind(turn.turn_number)
        .bind(turn.started_at)
        .bind(turn.ended_at)
        .bind(turn.input_tokens)
        .bind(turn.output_tokens)
        .bind(turn.cost_usd)
        .bind(turn.context_window)
        .bind(entries)
        .bind(normalized_session_type(&turn.session_type))
        .bind(turn.channel_id)
        .bind(turn.source_message_id)
        .execute(&mut *transaction)
        .await?;
        if let Some(launch_id) = turn.launch_id.as_deref() {
            query(
                "UPDATE agent_sessions SET \
                   turn_count = (SELECT COUNT(*) FROM agent_turns \
                     WHERE agent_id = ? AND launch_id = ?), \
                   input_tokens = (SELECT COALESCE(SUM(input_tokens), 0) FROM agent_turns \
                     WHERE agent_id = ? AND launch_id = ?), \
                   output_tokens = (SELECT COALESCE(SUM(output_tokens), 0) FROM agent_turns \
                     WHERE agent_id = ? AND launch_id = ?), \
                   cost_usd = (SELECT COALESCE(SUM(cost_usd), 0) FROM agent_turns \
                     WHERE agent_id = ? AND launch_id = ?), \
                   context_window = (SELECT COALESCE(MAX(context_window), 0) FROM agent_turns \
                     WHERE agent_id = ? AND launch_id = ?) \
                 WHERE id = (SELECT id FROM agent_sessions \
                   WHERE agent_id = ? AND launch_id = ? ORDER BY started_at DESC LIMIT 1)",
            )
            .bind(turn.agent_id)
            .bind(launch_id)
            .bind(turn.agent_id)
            .bind(launch_id)
            .bind(turn.agent_id)
            .bind(launch_id)
            .bind(turn.agent_id)
            .bind(launch_id)
            .bind(turn.agent_id)
            .bind(launch_id)
            .bind(turn.agent_id)
            .bind(launch_id)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        self.get_agent_turn_by_generation(
            turn.agent_id,
            turn.launch_id.as_deref(),
            turn.turn_number,
        )
        .await?
        .ok_or(StoreError::InvalidValue {
            kind: "agent turn",
            value: format!("{}:{}", turn.agent_id, turn.turn_number),
        })
    }

    /// Lists an agent's turns, optionally filtered by runtime session id.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or row decoding fails.
    pub async fn list_agent_turns(
        &self,
        agent_id: Uuid,
        session_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<AgentTurn>, StoreError> {
        let rows = if let Some(session_id) = session_id.filter(|value| !value.is_empty()) {
            let statement = agent_turn_select(
                "WHERE turn.agent_id = ? AND turn.session_id = ? \
                 ORDER BY turn.turn_number ASC LIMIT ? OFFSET ?",
            );
            query(&statement)
                .bind(agent_id)
                .bind(session_id)
                .bind(limit.clamp(1, 200))
                .bind(offset.max(0))
                .fetch_all(&self.pool)
                .await?
        } else {
            let statement = agent_turn_select(
                "WHERE turn.agent_id = ? ORDER BY turn.started_at DESC LIMIT ? OFFSET ?",
            );
            query(&statement)
                .bind(agent_id)
                .bind(limit.clamp(1, 200))
                .bind(offset.max(0))
                .fetch_all(&self.pool)
                .await?
        };
        rows.into_iter().map(agent_turn_from_row).collect()
    }

    /// Returns one turn owned by an agent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or row decoding fails.
    pub async fn get_agent_turn(
        &self,
        agent_id: Uuid,
        turn_id: Uuid,
    ) -> Result<Option<AgentTurn>, StoreError> {
        let statement = agent_turn_select("WHERE turn.agent_id = ? AND turn.id = ? LIMIT 1");
        let row = query(&statement)
            .bind(agent_id)
            .bind(turn_id)
            .fetch_optional(&self.pool)
            .await?;
        row.map(agent_turn_from_row).transpose()
    }

    /// Inserts one runtime activity marker.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when serialization or insertion fails.
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_agent_activity(
        &self,
        agent_id: Uuid,
        session_row_id: Option<Uuid>,
        session_id: Option<&str>,
        activity: &str,
        detail: Option<&str>,
        trajectory: &[String],
        launch_id: Option<&str>,
        created_at: DateTime<Utc>,
    ) -> Result<AgentActivity, StoreError> {
        let id = Uuid::new_v4();
        query(
            "INSERT INTO agent_activity \
             (id, agent_id, session_row_id, session_id, activity, detail, trajectory, \
              launch_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(agent_id)
        .bind(session_row_id)
        .bind(session_id)
        .bind(activity)
        .bind(detail)
        .bind(serde_json::to_string(trajectory)?)
        .bind(launch_id)
        .bind(created_at)
        .execute(&self.pool)
        .await?;
        Ok(AgentActivity {
            id,
            agent_id,
            activity: activity.to_owned(),
            detail: detail.map(str::to_owned),
            trajectory: trajectory.to_vec(),
            launch_id: launch_id.map(str::to_owned),
            created_at,
            session_row_id,
            session_id: session_id.map(str::to_owned),
        })
    }

    /// Lists recent activity for one agent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the query or row decoding fails.
    pub async fn list_agent_activity(
        &self,
        agent_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<AgentActivity>, StoreError> {
        let rows = query(
            "SELECT id, agent_id, activity, detail, trajectory, launch_id, created_at, \
               session_row_id, session_id FROM agent_activity \
             WHERE agent_id = ? ORDER BY created_at DESC LIMIT ? OFFSET ?",
        )
        .bind(agent_id)
        .bind(limit.clamp(1, 100))
        .bind(offset.max(0))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(agent_activity_from_row).collect()
    }

    async fn get_delivery(&self, delivery_id: Uuid) -> Result<Option<Delivery>, StoreError> {
        let row = query(
            "SELECT id, agent_id, channel_id, message_id, seq, state, attempts, \
             next_attempt_at, last_error, created_at, updated_at \
             FROM delivery_queue WHERE id = ?",
        )
        .bind(delivery_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(delivery_row_from_sqlite)
            .transpose()?
            .map(Delivery::try_from)
            .transpose()
    }

    async fn get_task_by_id(&self, task_id: Uuid) -> Result<Option<Task>, StoreError> {
        let row = query(
            "SELECT t.id, t.channel_id, t.message_id, t.task_number, t.title, \
             t.status, t.progress, t.assignee_id, a.name AS assignee_name, \
             t.created_by_agent_id, t.created_at, t.updated_at \
             FROM tasks t LEFT JOIN agents a ON a.id = t.assignee_id \
             WHERE t.id = ?",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(task_row_from_sqlite)
            .transpose()?
            .map(Task::try_from)
            .transpose()
    }

    async fn get_agent_turn_by_generation(
        &self,
        agent_id: Uuid,
        launch_id: Option<&str>,
        turn_number: i64,
    ) -> Result<Option<AgentTurn>, StoreError> {
        let statement = agent_turn_select(
            "WHERE turn.agent_id = ? AND turn.launch_id IS ? AND turn.turn_number = ? LIMIT 1",
        );
        let row = query(&statement)
            .bind(agent_id)
            .bind(launch_id)
            .bind(turn_number)
            .fetch_optional(&self.pool)
            .await?;
        row.map(agent_turn_from_row).transpose()
    }
}

async fn apply_schema(pool: &SqlitePool) -> Result<(), sqlx_core::Error> {
    query(
        "CREATE TABLE IF NOT EXISTS cocli_schema_migrations (\
            version INTEGER PRIMARY KEY NOT NULL,\
            name TEXT NOT NULL,\
            applied_at TEXT NOT NULL\
        )",
    )
    .execute(pool)
    .await?;

    reconcile_skill_development_lineage(pool).await?;

    for (version, name, migration) in [
        (
            1_i64,
            "local_loop",
            include_str!("../migrations/0001_local_loop.sql"),
        ),
        (
            2,
            "delivery_queue",
            include_str!("../migrations/0002_delivery_queue.sql"),
        ),
        (
            3,
            "agent_bridge_state",
            include_str!("../migrations/0003_agent_bridge_state.sql"),
        ),
        (4, "tasks", include_str!("../migrations/0004_tasks.sql")),
        (
            5,
            "runtime_history",
            include_str!("../migrations/0005_runtime_history.sql"),
        ),
        // Version 6 preserves compatibility with databases created before Wiki
        // moved out of the core product. No core API or Rust module exposes it.
        (
            6,
            "legacy_wiki_storage",
            include_str!("../migrations/0006_wiki.sql"),
        ),
        (7, "skills", include_str!("../migrations/0007_skills.sql")),
        (
            8,
            "bridge_security",
            include_str!("../migrations/0008_bridge_security.sql"),
        ),
        (
            9,
            "agent_channel_ontology",
            include_str!("../migrations/0009_agent_channel_ontology.sql"),
        ),
        (
            10,
            "subject_profiles_and_operations",
            include_str!("../migrations/0010_subject_profiles_and_operations.sql"),
        ),
        (
            11,
            "memory_documents",
            include_str!("../migrations/0011_memory_documents.sql"),
        ),
        (
            12,
            "portable_workspace_foundation",
            include_str!("../migrations/0012_portable_workspace_foundation.sql"),
        ),
        (
            13,
            "mcp_governance_phase_2a",
            include_str!("../migrations/0013_mcp_governance_phase_2a.sql"),
        ),
        (
            14,
            "mcp_governance_phase_2b",
            include_str!("../migrations/0014_mcp_governance_phase_2b.sql"),
        ),
        (
            15,
            "mcp_governance_phase_2c",
            include_str!("../migrations/0015_mcp_governance_phase_2c.sql"),
        ),
        (
            16,
            "mcp_governance_phase_3a",
            include_str!("../migrations/0016_mcp_governance_phase_3a.sql"),
        ),
        (
            17,
            "skill_governance",
            include_str!("../migrations/0017_skill_governance.sql"),
        ),
        (
            18,
            "skill_governance_apply_state",
            include_str!("../migrations/0018_skill_governance_apply_state.sql"),
        ),
        (
            19,
            "skill_governance_managed_scopes",
            include_str!("../migrations/0019_skill_governance_managed_scopes.sql"),
        ),
        (
            20,
            "product_mode",
            include_str!("../migrations/0020_product_mode.sql"),
        ),
        (
            21,
            "delivery_accepted",
            include_str!("../migrations/0021_delivery_accepted.sql"),
        ),
        (
            22,
            "agent_work_dir_and_permission_mode",
            include_str!("../migrations/0022_agent_work_dir_and_permission_mode.sql"),
        ),
        (
            23,
            "work_dispatches_and_assistant",
            include_str!("../migrations/0023_work_dispatches_and_assistant.sql"),
        ),
        (
            24,
            "agent_session_bindings",
            include_str!("../migrations/0024_agent_session_bindings.sql"),
        ),
    ] {
        let applied_name: Option<String> =
            query_scalar("SELECT name FROM cocli_schema_migrations WHERE version = ?")
                .bind(version)
                .fetch_optional(pool)
                .await?;
        if let Some(applied_name) = applied_name {
            if version >= 13 && applied_name != name {
                return Err(sqlx_core::Error::Protocol(format!(
                    "migration version {version} is recorded as `{applied_name}`, expected `{name}`"
                )));
            }
            continue;
        }

        let mut transaction = pool.begin().await?;
        for statement in migration.split(';') {
            let statement = statement.trim();
            if !statement.is_empty() {
                query(statement).execute(&mut *transaction).await?;
            }
        }
        query("INSERT INTO cocli_schema_migrations (version, name, applied_at) VALUES (?, ?, ?)")
            .bind(version)
            .bind(name)
            .bind(Utc::now())
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
    }
    Ok(())
}

/// Skill governance migrations were briefly numbered 13-15 on their isolated
/// development branch. Remap only those exact names before the integrated
/// sequence claims 13-16 for MCP governance. The transaction makes the
/// reconciliation restart-safe and preserves the original applied timestamps.
async fn reconcile_skill_development_lineage(pool: &SqlitePool) -> Result<(), sqlx_core::Error> {
    let mut transaction = pool.begin().await?;
    for (legacy_version, integrated_version, name) in [
        (13_i64, 17_i64, "skill_governance"),
        (14, 18, "skill_governance_apply_state"),
        (15, 19, "skill_governance_managed_scopes"),
    ] {
        let legacy_name: Option<String> =
            query_scalar("SELECT name FROM cocli_schema_migrations WHERE version = ?")
                .bind(legacy_version)
                .fetch_optional(&mut *transaction)
                .await?;
        if legacy_name.as_deref() != Some(name) {
            continue;
        }

        let integrated_name: Option<String> =
            query_scalar("SELECT name FROM cocli_schema_migrations WHERE version = ?")
                .bind(integrated_version)
                .fetch_optional(&mut *transaction)
                .await?;
        match integrated_name {
            None => {
                query(
                    "UPDATE cocli_schema_migrations SET version = ? WHERE version = ? AND name = ?",
                )
                .bind(integrated_version)
                .bind(legacy_version)
                .bind(name)
                .execute(&mut *transaction)
                .await?;
            }
            Some(integrated_name) if integrated_name == name => {
                query("DELETE FROM cocli_schema_migrations WHERE version = ? AND name = ?")
                    .bind(legacy_version)
                    .bind(name)
                    .execute(&mut *transaction)
                    .await?;
            }
            Some(integrated_name) => {
                return Err(sqlx_core::Error::Protocol(format!(
                    "cannot reconcile legacy migration `{name}` from version {legacy_version}: version {integrated_version} is recorded as `{integrated_name}`"
                )));
            }
        }
    }
    transaction.commit().await
}

async fn ensure_installation_id(pool: &SqlitePool) -> Result<String, sqlx_core::Error> {
    if let Some(installation_id) =
        query_scalar("SELECT installation_id FROM cocli_installation LIMIT 1")
            .fetch_optional(pool)
            .await?
    {
        return Ok(installation_id);
    }

    let installation_id = Uuid::new_v4().to_string();
    let product_mode = default_product_mode(pool).await?;
    query(
        "INSERT INTO cocli_installation (singleton, installation_id, created_at, product_mode) \
         VALUES (1, ?, ?, ?)",
    )
    .bind(&installation_id)
    .bind(Utc::now())
    .bind(product_mode)
    .execute(pool)
    .await?;
    Ok(installation_id)
}

async fn default_product_mode(pool: &SqlitePool) -> Result<&'static str, sqlx_core::Error> {
    let has_governance: i64 = query_scalar(
        "SELECT CASE WHEN \
            EXISTS (SELECT 1 FROM skill_profiles LIMIT 1) \
            OR EXISTS (SELECT 1 FROM mcp_profiles LIMIT 1) \
         THEN 1 ELSE 0 END",
    )
    .fetch_one(pool)
    .await?;
    Ok(if has_governance == 1 {
        ProductMode::Customize.as_str()
    } else {
        ProductMode::Task.as_str()
    })
}

async fn sanitize_portable_state(
    pool: &SqlitePool,
    remove_installation: bool,
) -> Result<(), sqlx_core::Error> {
    let now = Utc::now();
    let mut transaction = pool.begin().await?;
    if remove_installation {
        query("DELETE FROM cocli_installation")
            .execute(&mut *transaction)
            .await?;
    }
    query("DELETE FROM agent_bridge_tokens")
        .execute(&mut *transaction)
        .await?;
    query("DELETE FROM agent_working_state")
        .execute(&mut *transaction)
        .await?;
    query("DELETE FROM agent_session_bindings")
        .execute(&mut *transaction)
        .await?;
    query("UPDATE agents SET status = 'stopped' WHERE status = 'running'")
        .execute(&mut *transaction)
        .await?;
    query(
        "UPDATE agent_sessions SET end_reason = 'portable_restore', ended_at = ? \
         WHERE ended_at IS NULL",
    )
    .bind(now)
    .execute(&mut *transaction)
    .await?;
    query(
        "UPDATE delivery_queue SET state = 'pending', next_attempt_at = ?, \
         last_error = 'released by portable backup', updated_at = ? \
         WHERE state = 'in_flight'",
    )
    .bind(now)
    .bind(now)
    .execute(&mut *transaction)
    .await?;
    query("UPDATE workspace_bindings SET secret_ref = NULL")
        .execute(&mut *transaction)
        .await?;
    query(
        "DELETE FROM mcp_apply_runs WHERE status IN \
         ('pending', 'running', 'preflight', 'locked', 'backed_up', 'written', \
          'reload_pending', 'reloaded', 'rolling_back', 'recovery_required')",
    )
    .execute(&mut *transaction)
    .await?;
    query(
        "DELETE FROM mcp_plan_decisions WHERE id NOT IN (SELECT approval_id FROM mcp_apply_runs)",
    )
    .execute(&mut *transaction)
    .await?;
    query(
        "DELETE FROM skill_governance_apply_runs WHERE status IN \
         ('pending', 'running', 'rolling_back', 'recovery_required')",
    )
    .execute(&mut *transaction)
    .await?;
    // Skill approvals live on the plan row; MCP approvals are decision rows.
    query("DELETE FROM skill_governance_plans WHERE status = 'approved'")
        .execute(&mut *transaction)
        .await?;
    query(
        "UPDATE work_dispatches \
         SET status = 'failed', error_detail = 'interrupted by portable backup', finished_at = ? \
         WHERE status = 'running'",
    )
    .bind(now)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(())
}

async fn portable_inventory_from_pool(
    pool: &SqlitePool,
) -> Result<PortableInventory, sqlx_core::Error> {
    Ok(PortableInventory {
        schema_version: query_scalar(
            "SELECT COALESCE(MAX(version), 0) FROM cocli_schema_migrations",
        )
        .fetch_one(pool)
        .await?,
        channels: query_scalar("SELECT COUNT(*) FROM channels")
            .fetch_one(pool)
            .await?,
        agents: query_scalar("SELECT COUNT(*) FROM agents")
            .fetch_one(pool)
            .await?,
        tasks: query_scalar("SELECT COUNT(*) FROM tasks")
            .fetch_one(pool)
            .await?,
        workspaces: query_scalar("SELECT COUNT(*) FROM workspaces")
            .fetch_one(pool)
            .await?,
        workspace_attachments: query_scalar("SELECT COUNT(*) FROM subject_workspaces")
            .fetch_one(pool)
            .await?,
        workspace_binding_hints: query_scalar("SELECT COUNT(*) FROM workspace_bindings")
            .fetch_one(pool)
            .await?,
        required_provider_keys: query_scalar(
            "SELECT DISTINCT provider_key FROM workspaces ORDER BY provider_key",
        )
        .fetch_all(pool)
        .await?,
        required_runtime_keys: query_scalar("SELECT DISTINCT runtime FROM agents ORDER BY runtime")
            .fetch_all(pool)
            .await?,
    })
}

fn channel_from_row(row: SqliteRow) -> Result<Channel, StoreError> {
    Ok(Channel {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        goal: row.try_get("goal")?,
        kind: row.try_get("kind")?,
        is_system: row.try_get("is_system")?,
        direct_agent_id: row.try_get("direct_agent_id")?,
        created_by_agent_id: row.try_get("created_by_agent_id")?,
        created_by_channel_id: row.try_get("created_by_channel_id")?,
        created_at: row.try_get("created_at")?,
    })
}

fn agent_row_from_sqlite(row: SqliteRow) -> Result<AgentRow, StoreError> {
    let is_worker_int: i64 = row.try_get("is_worker")?;
    Ok(AgentRow {
        id: row.try_get("id")?,
        channel_id: row.try_get("channel_id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        instructions: row.try_get("instructions")?,
        runtime: row.try_get("runtime")?,
        model: row.try_get("model")?,
        work_dir: row.try_get("work_dir")?,
        permission_mode: row.try_get("permission_mode")?,
        is_worker: is_worker_int != 0,
        owner_agent_id: row.try_get("owner_agent_id")?,
        status: row.try_get("status")?,
        lifecycle_status: row.try_get("lifecycle_status")?,
        created_by_agent_id: row.try_get("created_by_agent_id")?,
        created_by_channel_id: row.try_get("created_by_channel_id")?,
        created_at: row.try_get("created_at")?,
    })
}

fn channel_agent_from_row(row: SqliteRow) -> Result<ChannelAgent, StoreError> {
    Ok(ChannelAgent {
        channel_id: row.try_get("channel_id")?,
        agent_id: row.try_get("agent_id")?,
        role: row.try_get("role")?,
        delivery_policy: row.try_get("delivery_policy")?,
        joined_at: row.try_get("joined_at")?,
        created_by_agent_id: row.try_get("created_by_agent_id")?,
        created_by_channel_id: row.try_get("created_by_channel_id")?,
    })
}

fn agent_operation_from_row(row: SqliteRow) -> Result<AgentOperation, StoreError> {
    Ok(AgentOperation {
        id: row.try_get("id")?,
        caller_agent_id: row.try_get("caller_agent_id")?,
        action: row.try_get("action")?,
        idempotency_key: row.try_get("idempotency_key")?,
        request_fingerprint: row.try_get("request_fingerprint")?,
        result_type: row.try_get("result_type")?,
        result_id: row.try_get("result_id")?,
        source_channel_id: row.try_get("source_channel_id")?,
        source_session_id: row.try_get("source_session_id")?,
        created_at: row.try_get("created_at")?,
    })
}

fn workspace_from_row(row: SqliteRow) -> Result<Workspace, StoreError> {
    let metadata_json: String = row.try_get("metadata_json")?;
    let provider_key: String = row.try_get("provider_key")?;
    Ok(Workspace {
        id: row.try_get("id")?,
        provider_key: WorkspaceProviderKey::new(provider_key)?,
        descriptor_version: row.try_get("descriptor_version")?,
        display_name: row.try_get("display_name")?,
        portable_locator: row.try_get("portable_locator")?,
        metadata: serde_json::from_str(&metadata_json)?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn legacy_workspace_from_row(row: SqliteRow) -> Result<LegacyWorkspace, StoreError> {
    let metadata_json: String = row.try_get("metadata_json")?;
    let provider_key: String = row.try_get("provider_key")?;
    let descriptor = Workspace {
        id: row.try_get("id")?,
        provider_key: WorkspaceProviderKey::new(provider_key)?,
        descriptor_version: row.try_get("descriptor_version")?,
        display_name: row.try_get("display_name")?,
        portable_locator: row.try_get("portable_locator")?,
        metadata: serde_json::from_str(&metadata_json)?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    };
    Ok(LegacyWorkspace {
        kind: descriptor.provider_key.as_str().to_owned(),
        descriptor,
        owner_type: row.try_get("owner_type")?,
        owner_id: row.try_get("owner_id")?,
        locator: row.try_get("locator")?,
    })
}

fn subject_workspace_from_row(row: SqliteRow) -> Result<SubjectWorkspace, StoreError> {
    let subject_type: String = row.try_get("subject_type")?;
    Ok(SubjectWorkspace {
        workspace_id: row.try_get("workspace_id")?,
        subject_type: SubjectType::parse(&subject_type)?,
        subject_id: row.try_get("subject_id")?,
        role: row.try_get("role")?,
        attached_at: row.try_get("attached_at")?,
    })
}

fn workspace_binding_from_row(row: SqliteRow) -> Result<WorkspaceBinding, StoreError> {
    let state: String = row.try_get("state")?;
    let capabilities_json: String = row.try_get("capabilities_json")?;
    Ok(WorkspaceBinding {
        workspace_id: row.try_get("workspace_id")?,
        installation_id: row.try_get("installation_id")?,
        local_locator: row.try_get("local_locator")?,
        state: WorkspaceBindingState::parse(&state)?,
        capabilities: serde_json::from_str(&capabilities_json)?,
        secret_ref: row.try_get("secret_ref")?,
        last_verified_at: row.try_get("last_verified_at")?,
        error_code: row.try_get("error_code")?,
        error_message: row.try_get("error_message")?,
    })
}

const INTERRUPTED_BY_RESTART: &str =
    "cocli restarted while the runtime was working on this message; not retried automatically";

fn delivery_policy_for_status(status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::Running => "subscribed",
        AgentStatus::Stopped => "muted",
    }
}

struct MembershipInsert<'a> {
    channel_id: Uuid,
    agent_id: Uuid,
    role: Option<&'a str>,
    delivery_policy: &'a str,
    joined_at: DateTime<Utc>,
    created_by_agent_id: Option<Uuid>,
    created_by_channel_id: Option<Uuid>,
}

async fn insert_channel_agent_membership(
    transaction: &mut Transaction<'_, Sqlite>,
    membership: MembershipInsert<'_>,
) -> Result<(), sqlx_core::Error> {
    query(
        "INSERT INTO channel_agents \
         (channel_id, agent_id, role, delivery_policy, joined_at, \
          created_by_agent_id, created_by_channel_id) \
         VALUES (?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(channel_id, agent_id) DO UPDATE SET \
           role = COALESCE(excluded.role, channel_agents.role), \
           delivery_policy = excluded.delivery_policy",
    )
    .bind(membership.channel_id)
    .bind(membership.agent_id)
    .bind(membership.role)
    .bind(membership.delivery_policy)
    .bind(membership.joined_at)
    .bind(membership.created_by_agent_id)
    .bind(membership.created_by_channel_id)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

fn message_row_from_sqlite(row: SqliteRow) -> Result<MessageRow, StoreError> {
    Ok(MessageRow {
        id: row.try_get("id")?,
        channel_id: row.try_get("channel_id")?,
        seq: row.try_get("seq")?,
        agent_id: row.try_get("agent_id")?,
        role: row.try_get("role")?,
        content: row.try_get("content")?,
        created_at: row.try_get("created_at")?,
    })
}

fn delivery_row_from_sqlite(row: SqliteRow) -> Result<DeliveryRow, StoreError> {
    Ok(DeliveryRow {
        id: row.try_get("id")?,
        agent_id: row.try_get("agent_id")?,
        channel_id: row.try_get("channel_id")?,
        message_id: row.try_get("message_id")?,
        seq: row.try_get("seq")?,
        state: row.try_get("state")?,
        attempts: row.try_get("attempts")?,
        next_attempt_at: row.try_get("next_attempt_at")?,
        last_error: row.try_get("last_error")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn working_state_from_row(row: SqliteRow) -> Result<WorkingState, StoreError> {
    Ok(WorkingState {
        agent_id: row.try_get("agent_id")?,
        summary: row.try_get("summary")?,
        channel_name: row.try_get("channel_name")?,
        task_number: row.try_get("task_number")?,
        next_step_hint: row.try_get("next_step_hint")?,
        started_at: row.try_get("started_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn task_row_from_sqlite(row: SqliteRow) -> Result<TaskRow, StoreError> {
    Ok(TaskRow {
        id: row.try_get("id")?,
        channel_id: row.try_get("channel_id")?,
        message_id: row.try_get("message_id")?,
        task_number: row.try_get("task_number")?,
        title: row.try_get("title")?,
        status: row.try_get("status")?,
        progress: row.try_get("progress")?,
        assignee_id: row.try_get("assignee_id")?,
        assignee_name: row.try_get("assignee_name")?,
        created_by_agent_id: row.try_get("created_by_agent_id")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn agent_session_from_row(row: SqliteRow) -> Result<AgentSession, StoreError> {
    let files_changed = row
        .try_get::<Option<String>, _>("files_changed")?
        .map(|value| serde_json::from_str(&value))
        .transpose()?;
    Ok(AgentSession {
        id: row.try_get("id")?,
        agent_id: row.try_get("agent_id")?,
        session_id: row.try_get("session_id")?,
        launch_id: row.try_get("launch_id")?,
        channel_id: row.try_get("channel_id")?,
        parent_session_id: row.try_get("parent_session_id")?,
        end_reason: row.try_get("end_reason")?,
        turn_count: row.try_get("turn_count")?,
        input_tokens: row.try_get("input_tokens")?,
        output_tokens: row.try_get("output_tokens")?,
        cost_usd: row.try_get("cost_usd")?,
        context_window: row.try_get("context_window")?,
        session_type: row.try_get("session_type")?,
        scope: row.try_get("scope")?,
        parent_chat_session_id: row.try_get("parent_chat_session_id")?,
        task_summary: row.try_get("task_summary")?,
        files_changed,
        task_success: row
            .try_get::<Option<i64>, _>("task_success")?
            .map(|value| value != 0),
        started_at: row.try_get("started_at")?,
        ended_at: row.try_get("ended_at")?,
    })
}

fn agent_turn_select(suffix: &str) -> String {
    format!(
        "SELECT turn.id, turn.agent_id, turn.session_id, turn.launch_id, turn.turn_number, \
           turn.started_at, turn.ended_at, turn.input_tokens, turn.output_tokens, turn.cost_usd, \
           turn.context_window, turn.entries, turn.session_type, turn.channel_id, \
           turn.source_message_id, message.seq AS message_seq, message.created_at AS message_created_at \
         FROM agent_turns turn LEFT JOIN messages message ON message.id = turn.source_message_id \
         {suffix}"
    )
}

fn agent_turn_from_row(row: SqliteRow) -> Result<AgentTurn, StoreError> {
    let started_at: DateTime<Utc> = row.try_get("started_at")?;
    let ended_at: Option<DateTime<Utc>> = row.try_get("ended_at")?;
    let channel_id: Option<Uuid> = row.try_get("channel_id")?;
    let source_message_id: Option<Uuid> = row.try_get("source_message_id")?;
    let message_ref = channel_id
        .zip(source_message_id)
        .map(|(channel_id, message_id)| TurnMessageRef {
            channel_id,
            message_id,
            seq: row.try_get("message_seq").ok().flatten(),
            created_at: row.try_get("message_created_at").ok().flatten(),
        });
    Ok(AgentTurn {
        id: row.try_get("id")?,
        agent_id: row.try_get("agent_id")?,
        session_id: row.try_get("session_id")?,
        launch_id: row.try_get("launch_id")?,
        turn_number: row.try_get("turn_number")?,
        started_at,
        ended_at,
        input_tokens: row.try_get("input_tokens")?,
        output_tokens: row.try_get("output_tokens")?,
        cost_usd: row.try_get("cost_usd")?,
        context_window: row.try_get("context_window")?,
        entries: serde_json::from_str(&row.try_get::<String, _>("entries")?)?,
        session_type: row.try_get("session_type")?,
        duration_ms: ended_at.map(|ended_at| {
            ended_at
                .signed_duration_since(started_at)
                .num_milliseconds()
                .max(0)
        }),
        message_ref,
    })
}

fn agent_activity_from_row(row: SqliteRow) -> Result<AgentActivity, StoreError> {
    Ok(AgentActivity {
        id: row.try_get("id")?,
        agent_id: row.try_get("agent_id")?,
        activity: row.try_get("activity")?,
        detail: row.try_get("detail")?,
        trajectory: serde_json::from_str(&row.try_get::<String, _>("trajectory")?)?,
        launch_id: row.try_get("launch_id")?,
        created_at: row.try_get("created_at")?,
        session_row_id: row.try_get("session_row_id")?,
        session_id: row.try_get("session_id")?,
    })
}

fn normalized_session_type(session_type: &str) -> &str {
    let session_type = session_type.trim();
    if session_type.is_empty() {
        "chat"
    } else {
        session_type
    }
}

async fn upsert_inbox_cursor(
    transaction: &mut sqlx_core::transaction::Transaction<'_, sqlx_sqlite::Sqlite>,
    agent_id: Uuid,
    seq: i64,
    now: DateTime<Utc>,
) -> Result<(), sqlx_core::Error> {
    query(
        "INSERT INTO agent_inbox_state (agent_id, last_read_seq, updated_at) \
         VALUES (?, ?, ?) \
         ON CONFLICT(agent_id) DO UPDATE SET \
           last_read_seq = MAX(agent_inbox_state.last_read_seq, excluded.last_read_seq), \
           updated_at = excluded.updated_at",
    )
    .bind(agent_id)
    .bind(seq)
    .bind(now)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}
