//! Pure, runtime-neutral agent session lifecycle state machine, policy,
//! configuration fingerprinting, error classification, and handoff rendering.
//!
//! This module is intentionally zero-I/O, zero-DB, and clock-free: all
//! timestamps are passed explicitly as `u64` milliseconds.

use std::fmt::{self, Write as _};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::types::PlatformActionTransport;

const MS_PER_MINUTE: u64 = 60_000;
const MS_PER_HOUR: u64 = 60 * MS_PER_MINUTE;
const CONFIG_DIGEST_DOMAIN: &[u8] = b"cocli.session.config_digest.v1\0";
const MAX_TURN_SNIPPET_CHARS: usize = 500;
const MAX_WORKING_STATE_CHARS: usize = 2_000;
const MAX_MEMORY_HINT_CHARS: usize = 1_500;

/// Coarse lifecycle category for a session binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionScopeKind {
    Conversation,
    WorkSlot,
}

/// Runtime-neutral classification of session-affecting errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionErrorClass {
    InvalidOrExpiredSession,
    IncompatibleModelOrAgent,
    ContextOverflow,
    RateLimitOrQuota,
}

/// Reason a live CLI session was rotated to a fresh underlying session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RotationReason {
    ScopeSwitched,
    ExplicitFresh,
    ContextPressure,
    TurnLimitReached,
    IdleExpired,
    SessionAgeExpired,
    ConfigDrift,
    ConsecutiveFailures,
    Tainted,
    HostMigrated,
    ResumeRejected,
    ExplicitReset,
}

impl RotationReason {
    /// Canonical snake_case identifier for diagnostics and handoff rendering.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ScopeSwitched => "scope_switched",
            Self::ExplicitFresh => "explicit_fresh",
            Self::ContextPressure => "context_pressure",
            Self::TurnLimitReached => "turn_limit_reached",
            Self::IdleExpired => "idle_expired",
            Self::SessionAgeExpired => "session_age_expired",
            Self::ConfigDrift => "config_drift",
            Self::ConsecutiveFailures => "consecutive_failures",
            Self::Tainted => "tainted",
            Self::HostMigrated => "host_migrated",
            Self::ResumeRejected => "resume_rejected",
            Self::ExplicitReset => "explicit_reset",
        }
    }
}

/// How an underlying runtime process/session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEndKind {
    IdleHibernate,
    Rotated(RotationReason),
    ContextReset,
    SessionIncompatible,
    FatalError,
    ManualStop,
    DaemonShutdown,
}

impl SessionEndKind {
    /// Canonical snake_case label for telemetry and persistence.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::IdleHibernate => "idle_hibernate",
            Self::Rotated(_) => "rotated",
            Self::ContextReset => "context_reset",
            Self::SessionIncompatible => "session_incompatible",
            Self::FatalError => "fatal_error",
            Self::ManualStop => "manual_stop",
            Self::DaemonShutdown => "daemon_shutdown",
        }
    }

    /// Whether the underlying CLI session remains valid for future `--resume`.
    pub fn preserves_cli_session(&self) -> bool {
        matches!(self, Self::IdleHibernate | Self::DaemonShutdown)
    }
}

/// Lifecycle policy governing hibernation and rotation thresholds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPolicy {
    pub scope_kind: SessionScopeKind,
    pub idle_hibernate_after_ms: Option<u64>,
    pub max_idle_before_rotate_ms: Option<u64>,
    pub max_session_age_ms: Option<u64>,
    pub max_turns: Option<u32>,
    pub rotate_context_pct: Option<u8>,
    pub max_consecutive_failures: u32,
    pub rotate_on_config_drift: bool,
    pub rotate_on_scope_switch: bool,
}

impl SessionPolicy {
    /// Default policy for long-lived conversational agents.
    pub fn conversation_default() -> Self {
        Self {
            scope_kind: SessionScopeKind::Conversation,
            idle_hibernate_after_ms: Some(20 * MS_PER_MINUTE),
            max_idle_before_rotate_ms: Some(48 * MS_PER_HOUR),
            max_session_age_ms: None,
            max_turns: Some(50),
            rotate_context_pct: Some(90),
            max_consecutive_failures: 2,
            rotate_on_config_drift: true,
            rotate_on_scope_switch: false,
        }
    }

    /// Default policy for `work.dispatch` worker slots.
    pub fn work_slot_default(has_source: bool) -> Self {
        Self {
            scope_kind: SessionScopeKind::WorkSlot,
            idle_hibernate_after_ms: Some(5 * MS_PER_MINUTE),
            max_idle_before_rotate_ms: Some(if has_source {
                2 * MS_PER_HOUR
            } else {
                20 * MS_PER_MINUTE
            }),
            max_session_age_ms: None,
            max_turns: Some(if has_source { 8 } else { 5 }),
            rotate_context_pct: Some(70),
            max_consecutive_failures: 1,
            rotate_on_config_drift: true,
            rotate_on_scope_switch: true,
        }
    }
}

/// Inputs used to compute a deterministic runtime configuration digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeConfigFingerprintInput<'a> {
    pub runtime: &'a str,
    pub model: &'a str,
    pub working_dir: &'a str,
    pub permission_mode: &'a str,
    pub mcp_hash: &'a str,
    pub prompt_fingerprint: &'a str,
}

/// Deterministic 64-char hex digest of a session's effective runtime config.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RuntimeConfigDigest(pub String);

impl RuntimeConfigDigest {
    /// Compute a deterministic digest from configuration fingerprint inputs.
    pub fn compute(input: &RuntimeConfigFingerprintInput<'_>) -> Self {
        Self(compute_runtime_config_digest(input))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl AsRef<str> for RuntimeConfigDigest {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<RuntimeConfigDigest> for String {
    fn from(value: RuntimeConfigDigest) -> Self {
        value.0
    }
}

impl fmt::Display for RuntimeConfigDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Compute a deterministic 64-character lowercase hex SHA-256 digest over the
/// runtime configuration inputs using length-prefixed framing.
pub fn compute_runtime_config_digest(input: &RuntimeConfigFingerprintInput<'_>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(CONFIG_DIGEST_DOMAIN);
    for field in [
        input.runtime,
        input.model,
        input.working_dir,
        input.permission_mode,
        input.mcp_hash,
        input.prompt_fingerprint,
    ] {
        let len = field.len() as u64;
        hasher.update(len.to_le_bytes());
        hasher.update(field.as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Point-in-time health snapshot evaluated by [`evaluate_session_lifecycle`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHealthSnapshot {
    pub cli_session_id: Option<String>,
    pub config_digest: Option<String>,
    pub current_config_digest: String,
    pub host_matches: bool,
    pub last_scope_tag: Option<String>,
    pub current_scope_tag: Option<String>,
    pub turn_count: u32,
    pub last_context_pct: Option<u8>,
    pub consecutive_failures: u32,
    pub tainted: bool,
    pub created_at_ms: u64,
    pub last_active_at_ms: u64,
    pub now_ms: u64,
}

impl Default for SessionHealthSnapshot {
    fn default() -> Self {
        Self {
            cli_session_id: None,
            config_digest: None,
            current_config_digest: String::new(),
            host_matches: true,
            last_scope_tag: None,
            current_scope_tag: None,
            turn_count: 0,
            last_context_pct: None,
            consecutive_failures: 0,
            tainted: false,
            created_at_ms: 0,
            last_active_at_ms: 0,
            now_ms: 0,
        }
    }
}

/// Lifecycle trigger fed into [`evaluate_session_lifecycle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLifecycleEvent {
    BeforeDeliver {
        force_fresh: bool,
    },
    TurnFinished {
        failed: bool,
        context_pct: Option<u8>,
    },
    IdleTick,
    ResumeRejected,
    ExplicitReset,
}

/// Pure lifecycle decision produced by [`evaluate_session_lifecycle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLifecycleDecision {
    KeepLive,
    HibernateProcess,
    RotateFresh { reason: RotationReason },
}

/// Evaluate whether an active/parked session should stay live, hibernate its
/// OS child process, or rotate to a fresh underlying CLI session.
pub fn evaluate_session_lifecycle(
    snapshot: &SessionHealthSnapshot,
    policy: &SessionPolicy,
    event: SessionLifecycleEvent,
) -> SessionLifecycleDecision {
    match event {
        SessionLifecycleEvent::ExplicitReset => {
            return SessionLifecycleDecision::RotateFresh {
                reason: RotationReason::ExplicitReset,
            };
        }
        SessionLifecycleEvent::ResumeRejected => {
            return SessionLifecycleDecision::RotateFresh {
                reason: RotationReason::ResumeRejected,
            };
        }
        SessionLifecycleEvent::BeforeDeliver { force_fresh: true } => {
            return SessionLifecycleDecision::RotateFresh {
                reason: RotationReason::ExplicitFresh,
            };
        }
        SessionLifecycleEvent::BeforeDeliver { force_fresh: false }
        | SessionLifecycleEvent::TurnFinished { .. }
        | SessionLifecycleEvent::IdleTick => {}
    }

    let has_session = snapshot
        .cli_session_id
        .as_deref()
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    if !has_session {
        return SessionLifecycleDecision::KeepLive;
    }

    if !snapshot.host_matches {
        return SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::HostMigrated,
        };
    }

    if snapshot.tainted {
        return SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::Tainted,
        };
    }

    let (effective_failures, effective_context_pct) = match event {
        SessionLifecycleEvent::TurnFinished {
            failed,
            context_pct,
        } => {
            let failures = if failed {
                snapshot.consecutive_failures.saturating_add(1)
            } else {
                0
            };
            (failures, context_pct.or(snapshot.last_context_pct))
        }
        _ => (snapshot.consecutive_failures, snapshot.last_context_pct),
    };

    if policy.max_consecutive_failures > 0 && effective_failures >= policy.max_consecutive_failures
    {
        return SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::ConsecutiveFailures,
        };
    }

    if policy.rotate_on_config_drift {
        if let Some(recorded_digest) = snapshot.config_digest.as_deref() {
            if recorded_digest != snapshot.current_config_digest {
                return SessionLifecycleDecision::RotateFresh {
                    reason: RotationReason::ConfigDrift,
                };
            }
        }
    }

    if policy.rotate_on_scope_switch && snapshot.last_scope_tag != snapshot.current_scope_tag {
        return SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::ScopeSwitched,
        };
    }

    if let Some(max_turns) = policy.max_turns {
        if snapshot.turn_count >= max_turns {
            return SessionLifecycleDecision::RotateFresh {
                reason: RotationReason::TurnLimitReached,
            };
        }
    }

    if let (Some(threshold), Some(pct)) = (policy.rotate_context_pct, effective_context_pct) {
        if pct >= threshold {
            return SessionLifecycleDecision::RotateFresh {
                reason: RotationReason::ContextPressure,
            };
        }
    }

    let idle_ms = snapshot.now_ms.saturating_sub(snapshot.last_active_at_ms);
    if let Some(max_idle) = policy.max_idle_before_rotate_ms {
        if idle_ms >= max_idle {
            return SessionLifecycleDecision::RotateFresh {
                reason: RotationReason::IdleExpired,
            };
        }
    }

    let age_ms = snapshot.now_ms.saturating_sub(snapshot.created_at_ms);
    if let Some(max_age) = policy.max_session_age_ms {
        if age_ms >= max_age {
            return SessionLifecycleDecision::RotateFresh {
                reason: RotationReason::SessionAgeExpired,
            };
        }
    }

    if matches!(event, SessionLifecycleEvent::IdleTick) {
        if let Some(hibernate_after) = policy.idle_hibernate_after_ms {
            if idle_ms >= hibernate_after {
                return SessionLifecycleDecision::HibernateProcess;
            }
        }
    }

    SessionLifecycleDecision::KeepLive
}

/// Mode controlling how cold-start handoff context is framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffMode {
    ConversationResume,
    WorkRecap,
}

impl HandoffMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::ConversationResume => "conversation_resume",
            Self::WorkRecap => "work_recap",
        }
    }
}

/// One recent turn included in a deterministic handoff tail window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffTurn {
    pub sender: String,
    pub text: String,
}

/// Deterministic cold-start handoff payload rendered on session rotation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHandoff {
    pub mode: HandoffMode,
    pub reason: RotationReason,
    pub working_state: Option<String>,
    pub active_dispatches: Vec<String>,
    pub recent_turns: Vec<HandoffTurn>,
    pub memory_hint: Option<String>,
}

/// Render a deterministic `<session_handoff>` context block bounded strictly
/// to `max_chars` Unicode scalar values (UTF-8 char-safe).
pub fn render_handoff_prompt(
    handoff: &SessionHandoff,
    transport: PlatformActionTransport,
    max_chars: usize,
) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let mut body = String::new();
    let _ = writeln!(
        &mut body,
        "<session_handoff mode=\"{}\" reason=\"{}\">",
        handoff.mode.as_str(),
        handoff.reason.as_str()
    );
    match handoff.mode {
        HandoffMode::ConversationResume => {
            body.push_str("Session rotated; resuming conversation in a fresh runtime session.\n");
        }
        HandoffMode::WorkRecap => {
            body.push_str("Session rotated; continuing work slot in a fresh runtime session.\n");
        }
    }

    if let Some(state) = handoff
        .working_state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        body.push_str("\nWorking state:\n");
        body.push_str(&truncate_chars(state, MAX_WORKING_STATE_CHARS));
        body.push('\n');
    }

    if !handoff.active_dispatches.is_empty() {
        body.push_str("\nActive dispatches:\n");
        for item in &handoff.active_dispatches {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                let _ = writeln!(&mut body, "- {}", truncate_chars(trimmed, 300));
            }
        }
    }

    if !handoff.recent_turns.is_empty() {
        body.push_str("\nRecent turns:\n");
        for turn in &handoff.recent_turns {
            let sender = turn.sender.trim();
            let sender_label = if sender.is_empty() { "unknown" } else { sender };
            let snippet = truncate_chars(turn.text.trim(), MAX_TURN_SNIPPET_CHARS);
            let _ = writeln!(&mut body, "- [{sender_label}]: {snippet}");
        }
    }

    if let Some(memory) = handoff
        .memory_hint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        body.push_str("\nMemory index:\n");
        body.push_str(&truncate_chars(memory, MAX_MEMORY_HINT_CHARS));
        body.push('\n');
    }

    body.push_str("\nMemory & history access:\n");
    body.push_str(transport_memory_guidance(transport));
    body.push_str("\n</session_handoff>");

    truncate_handoff_budget(&body, max_chars)
}

fn transport_memory_guidance(transport: PlatformActionTransport) -> &'static str {
    match transport {
        PlatformActionTransport::Mcp => {
            "Read MEMORY.md in your workspace and use MCP tools if you need earlier conversation or dispatch context."
        }
        PlatformActionTransport::Cli => {
            "Read MEMORY.md in your workspace and use the cocli CLI if you need earlier conversation or dispatch context."
        }
        PlatformActionTransport::Hybrid => {
            "Read MEMORY.md in your workspace and use MCP tools or the cocli CLI if you need earlier conversation or dispatch context."
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let mut out: String = text.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

fn truncate_handoff_budget(rendered: &str, max_chars: usize) -> String {
    let total = rendered.chars().count();
    if total <= max_chars {
        return rendered.to_string();
    }
    const CLOSING_SUFFIX: &str = "\n...[truncated]\n</session_handoff>";
    let suffix_chars = CLOSING_SUFFIX.chars().count();
    if max_chars > suffix_chars + 16 {
        let mut out: String = rendered.chars().take(max_chars - suffix_chars).collect();
        out.push_str(CLOSING_SUFFIX);
        return out;
    }
    truncate_chars(rendered, max_chars)
}

/// Common runtime-neutral fallback error classifier for CLI stderr / error
/// messages. Drivers may run runtime-specific rules first and fall back here.
pub fn classify_common_session_error(message: &str) -> Option<SessionErrorClass> {
    let lower = message.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }

    if contains_any(
        &lower,
        &[
            "context_length_exceeded",
            "context length exceeded",
            "maximum context length",
            "context window exceeded",
            "exceeded the context window",
            "prompt is too long",
            "prompt too long",
            "input is too long",
            "too many tokens",
            "token limit exceeded",
            "exceeded token limit",
            "exceeds the maximum number of tokens",
            "request too large",
            "payload too large",
        ],
    ) {
        return Some(SessionErrorClass::ContextOverflow);
    }

    if contains_any(
        &lower,
        &[
            "session not found",
            "no conversation found",
            "invalid session",
            "expired session",
            "session expired",
            "session has expired",
            "unknown session",
            "session does not exist",
            "could not resume",
            "unable to resume",
            "failed to resume",
        ],
    ) {
        return Some(SessionErrorClass::InvalidOrExpiredSession);
    }

    if contains_any(
        &lower,
        &[
            "incompatible model",
            "model mismatch",
            "unsupported model",
            "invalid model",
            "model not found",
            "unknown model",
            "incompatible agent",
            "agent mismatch",
            "cannot resume with different model",
        ],
    ) {
        return Some(SessionErrorClass::IncompatibleModelOrAgent);
    }

    if contains_any(
        &lower,
        &[
            "rate limit",
            "rate_limit",
            "ratelimit",
            "too many requests",
            "status 429",
            "http 429",
            "error 429",
            "quota exceeded",
            "exceeded your current quota",
            "insufficient_quota",
            "usage limit",
            "credit balance is too low",
        ],
    ) {
        return Some(SessionErrorClass::RateLimitOrQuota);
    }

    None
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}
