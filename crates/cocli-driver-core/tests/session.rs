use std::path::{Path, PathBuf};

use async_trait::async_trait;
use cocli_driver_core::session::{
    classify_common_session_error, compute_runtime_config_digest, evaluate_session_lifecycle,
    render_handoff_prompt, HandoffMode, HandoffTurn, RotationReason, RuntimeConfigDigest,
    RuntimeConfigFingerprintInput, SessionEndKind, SessionErrorClass, SessionHandoff,
    SessionHealthSnapshot, SessionLifecycleDecision, SessionLifecycleEvent, SessionPolicy,
    SessionScopeKind,
};
use cocli_driver_core::types::{
    BusyDeliveryMode, DriverAgentConfig, EnvPropagation, MessageMode, PlatformActionTransport,
    SkillCompatibility, SpawnConfig,
};
use cocli_driver_core::{Driver, DriverError, DriverEvent};

const MIN_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MIN_MS;

fn base_snapshot() -> SessionHealthSnapshot {
    SessionHealthSnapshot {
        cli_session_id: Some("sess-123".to_string()),
        config_digest: Some("digest-abc".to_string()),
        current_config_digest: "digest-abc".to_string(),
        host_matches: true,
        last_scope_tag: Some("task-1".to_string()),
        current_scope_tag: Some("task-1".to_string()),
        turn_count: 1,
        last_context_pct: Some(25),
        consecutive_failures: 0,
        tainted: false,
        created_at_ms: 1_000,
        last_active_at_ms: 1_000,
        now_ms: 2_000,
    }
}

#[test]
fn session_end_kind_as_str_and_preserves_cli_session() {
    let cases = [
        (SessionEndKind::IdleHibernate, "idle_hibernate", true),
        (
            SessionEndKind::Rotated(RotationReason::ContextPressure),
            "rotated",
            false,
        ),
        (SessionEndKind::ContextReset, "context_reset", false),
        (
            SessionEndKind::SessionIncompatible,
            "session_incompatible",
            false,
        ),
        (SessionEndKind::FatalError, "fatal_error", false),
        (SessionEndKind::ManualStop, "manual_stop", false),
        (SessionEndKind::DaemonShutdown, "daemon_shutdown", true),
    ];

    for (kind, expected_str, expected_preserves) in cases {
        assert_eq!(kind.as_str(), expected_str);
        assert_eq!(kind.preserves_cli_session(), expected_preserves);
    }
}

#[test]
fn policy_defaults_match_spec() {
    let conv = SessionPolicy::conversation_default();
    assert_eq!(conv.scope_kind, SessionScopeKind::Conversation);
    assert_eq!(conv.idle_hibernate_after_ms, Some(20 * MIN_MS));
    assert_eq!(conv.max_idle_before_rotate_ms, Some(48 * HOUR_MS));
    assert_eq!(conv.max_session_age_ms, None);
    assert_eq!(conv.max_turns, Some(50));
    assert_eq!(conv.rotate_context_pct, Some(90));
    assert_eq!(conv.max_consecutive_failures, 2);
    assert!(conv.rotate_on_config_drift);
    assert!(!conv.rotate_on_scope_switch);

    let ws_sourced = SessionPolicy::work_slot_default(true);
    assert_eq!(ws_sourced.scope_kind, SessionScopeKind::WorkSlot);
    assert_eq!(ws_sourced.idle_hibernate_after_ms, Some(5 * MIN_MS));
    assert_eq!(ws_sourced.max_idle_before_rotate_ms, Some(2 * HOUR_MS));
    assert_eq!(ws_sourced.max_turns, Some(8));
    assert_eq!(ws_sourced.rotate_context_pct, Some(70));
    assert_eq!(ws_sourced.max_consecutive_failures, 1);
    assert!(ws_sourced.rotate_on_config_drift);
    assert!(ws_sourced.rotate_on_scope_switch);

    let ws_default = SessionPolicy::work_slot_default(false);
    assert_eq!(ws_default.scope_kind, SessionScopeKind::WorkSlot);
    assert_eq!(ws_default.idle_hibernate_after_ms, Some(5 * MIN_MS));
    assert_eq!(ws_default.max_idle_before_rotate_ms, Some(20 * MIN_MS));
    assert_eq!(ws_default.max_turns, Some(5));
    assert_eq!(ws_default.rotate_context_pct, Some(70));
    assert_eq!(ws_default.max_consecutive_failures, 1);
    assert!(ws_default.rotate_on_config_drift);
    assert!(ws_default.rotate_on_scope_switch);
}

#[test]
fn runtime_config_digest_is_deterministic_64_hex_and_boundary_safe() {
    let a = RuntimeConfigFingerprintInput {
        runtime: "claude",
        model: "sonnet",
        working_dir: "/repo/a",
        permission_mode: "accept_edits",
        mcp_hash: "mcp-1",
        prompt_fingerprint: "prompt-1",
    };
    let d1 = compute_runtime_config_digest(&a);
    let d2 = compute_runtime_config_digest(&a);
    assert_eq!(d1, d2);
    assert_eq!(d1.len(), 64);
    assert!(d1
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    assert_eq!(RuntimeConfigDigest::compute(&a).as_str(), d1);

    let mut b = a;
    b.model = "opus";
    assert_ne!(compute_runtime_config_digest(&b), d1);

    let mut c = a;
    c.permission_mode = "read_only";
    assert_ne!(compute_runtime_config_digest(&c), d1);

    let mut d = a;
    d.mcp_hash = "mcp-2";
    assert_ne!(compute_runtime_config_digest(&d), d1);

    let mut e = a;
    e.prompt_fingerprint = "prompt-2";
    assert_ne!(compute_runtime_config_digest(&e), d1);

    // Length-prefixed framing prevents concatenation ambiguity.
    let split1 = RuntimeConfigFingerprintInput {
        runtime: "ab",
        model: "c",
        ..a
    };
    let split2 = RuntimeConfigFingerprintInput {
        runtime: "a",
        model: "bc",
        ..a
    };
    assert_ne!(
        compute_runtime_config_digest(&split1),
        compute_runtime_config_digest(&split2)
    );
}

#[test]
fn lifecycle_cold_start_keeps_live_unless_explicit_reset_or_fresh() {
    let policy = SessionPolicy::conversation_default();
    let mut cold = base_snapshot();
    cold.cli_session_id = None;
    cold.host_matches = false;
    cold.tainted = true;
    cold.turn_count = 999;

    assert_eq!(
        evaluate_session_lifecycle(
            &cold,
            &policy,
            SessionLifecycleEvent::BeforeDeliver { force_fresh: false }
        ),
        SessionLifecycleDecision::KeepLive
    );
    assert_eq!(
        evaluate_session_lifecycle(&cold, &policy, SessionLifecycleEvent::IdleTick),
        SessionLifecycleDecision::KeepLive
    );
    assert_eq!(
        evaluate_session_lifecycle(
            &cold,
            &policy,
            SessionLifecycleEvent::BeforeDeliver { force_fresh: true }
        ),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::ExplicitFresh
        }
    );
    assert_eq!(
        evaluate_session_lifecycle(&cold, &policy, SessionLifecycleEvent::ExplicitReset),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::ExplicitReset
        }
    );
    assert_eq!(
        evaluate_session_lifecycle(&cold, &policy, SessionLifecycleEvent::ResumeRejected),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::ResumeRejected
        }
    );
}

#[test]
fn lifecycle_priority_order_is_deterministic() {
    let mut policy = SessionPolicy::work_slot_default(true);
    policy.max_session_age_ms = Some(10 * HOUR_MS);

    let mut snap = base_snapshot();
    snap.host_matches = false;
    snap.tainted = true;
    snap.consecutive_failures = 5;
    snap.config_digest = Some("old".to_string());
    snap.current_config_digest = "new".to_string();
    snap.last_scope_tag = Some("pr-1".to_string());
    snap.current_scope_tag = Some("pr-2".to_string());
    snap.turn_count = 100;
    snap.last_context_pct = Some(99);
    snap.created_at_ms = 0;
    snap.last_active_at_ms = 0;
    snap.now_ms = 100 * HOUR_MS;

    let ev = SessionLifecycleEvent::BeforeDeliver { force_fresh: false };

    assert_eq!(
        evaluate_session_lifecycle(&snap, &policy, ev),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::HostMigrated
        }
    );
    snap.host_matches = true;
    assert_eq!(
        evaluate_session_lifecycle(&snap, &policy, ev),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::Tainted
        }
    );
    snap.tainted = false;
    assert_eq!(
        evaluate_session_lifecycle(&snap, &policy, ev),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::ConsecutiveFailures
        }
    );
    snap.consecutive_failures = 0;
    assert_eq!(
        evaluate_session_lifecycle(&snap, &policy, ev),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::ConfigDrift
        }
    );
    snap.config_digest = Some("new".to_string());
    assert_eq!(
        evaluate_session_lifecycle(&snap, &policy, ev),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::ScopeSwitched
        }
    );
    snap.last_scope_tag = snap.current_scope_tag.clone();
    assert_eq!(
        evaluate_session_lifecycle(&snap, &policy, ev),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::TurnLimitReached
        }
    );
    snap.turn_count = 1;
    assert_eq!(
        evaluate_session_lifecycle(&snap, &policy, ev),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::ContextPressure
        }
    );
    snap.last_context_pct = Some(10);
    assert_eq!(
        evaluate_session_lifecycle(&snap, &policy, ev),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::IdleExpired
        }
    );
    snap.last_active_at_ms = snap.now_ms - MIN_MS;
    assert_eq!(
        evaluate_session_lifecycle(&snap, &policy, ev),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::SessionAgeExpired
        }
    );
    snap.created_at_ms = snap.now_ms - MIN_MS;
    assert_eq!(
        evaluate_session_lifecycle(&snap, &policy, ev),
        SessionLifecycleDecision::KeepLive
    );
}

#[test]
fn lifecycle_idle_hibernate_vs_rotate_expired() {
    let conv = SessionPolicy::conversation_default();
    let mut snap = base_snapshot();
    snap.last_active_at_ms = 0;

    // 10m idle: stay live.
    snap.now_ms = 10 * MIN_MS;
    assert_eq!(
        evaluate_session_lifecycle(&snap, &conv, SessionLifecycleEvent::IdleTick),
        SessionLifecycleDecision::KeepLive
    );

    // 25m idle: IdleTick hibernates, BeforeDeliver wakes and keeps session.
    snap.now_ms = 25 * MIN_MS;
    assert_eq!(
        evaluate_session_lifecycle(&snap, &conv, SessionLifecycleEvent::IdleTick),
        SessionLifecycleDecision::HibernateProcess
    );
    assert_eq!(
        evaluate_session_lifecycle(
            &snap,
            &conv,
            SessionLifecycleEvent::BeforeDeliver { force_fresh: false }
        ),
        SessionLifecycleDecision::KeepLive
    );

    // 48h idle: IdleExpired takes precedence over HibernateProcess.
    snap.now_ms = 48 * HOUR_MS;
    assert_eq!(
        evaluate_session_lifecycle(&snap, &conv, SessionLifecycleEvent::IdleTick),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::IdleExpired
        }
    );

    // WorkSlot: 5m hibernates, 20m (no source) rotates, 2h (sourced) rotates.
    let ws_no_src = SessionPolicy::work_slot_default(false);
    snap.now_ms = 5 * MIN_MS;
    assert_eq!(
        evaluate_session_lifecycle(&snap, &ws_no_src, SessionLifecycleEvent::IdleTick),
        SessionLifecycleDecision::HibernateProcess
    );
    snap.now_ms = 20 * MIN_MS;
    assert_eq!(
        evaluate_session_lifecycle(&snap, &ws_no_src, SessionLifecycleEvent::IdleTick),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::IdleExpired
        }
    );
}

#[test]
fn lifecycle_turn_finished_merges_failures_and_context_pct() {
    let conv = SessionPolicy::conversation_default();
    let mut snap = base_snapshot();

    // First failure in Conversation (max_consecutive_failures = 2) -> KeepLive.
    assert_eq!(
        evaluate_session_lifecycle(
            &snap,
            &conv,
            SessionLifecycleEvent::TurnFinished {
                failed: true,
                context_pct: Some(40),
            }
        ),
        SessionLifecycleDecision::KeepLive
    );

    // Second consecutive failure -> RotateFresh.
    snap.consecutive_failures = 1;
    assert_eq!(
        evaluate_session_lifecycle(
            &snap,
            &conv,
            SessionLifecycleEvent::TurnFinished {
                failed: true,
                context_pct: Some(40),
            }
        ),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::ConsecutiveFailures
        }
    );

    // A successful turn resets consecutive failure count for this evaluation.
    assert_eq!(
        evaluate_session_lifecycle(
            &snap,
            &conv,
            SessionLifecycleEvent::TurnFinished {
                failed: false,
                context_pct: Some(40),
            }
        ),
        SessionLifecycleDecision::KeepLive
    );

    // Context pressure threshold on TurnFinished.
    assert_eq!(
        evaluate_session_lifecycle(
            &snap,
            &conv,
            SessionLifecycleEvent::TurnFinished {
                failed: false,
                context_pct: Some(90),
            }
        ),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::ContextPressure
        }
    );

    // WorkSlot rotates on first failure (max_consecutive_failures = 1).
    let ws = SessionPolicy::work_slot_default(true);
    let ws_snap = base_snapshot();
    assert_eq!(
        evaluate_session_lifecycle(
            &ws_snap,
            &ws,
            SessionLifecycleEvent::TurnFinished {
                failed: true,
                context_pct: Some(15),
            }
        ),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::ConsecutiveFailures
        }
    );
}

#[test]
fn lifecycle_scope_switch_and_config_drift_policies() {
    let conv = SessionPolicy::conversation_default();
    let ws = SessionPolicy::work_slot_default(true);
    let mut snap = base_snapshot();
    snap.last_scope_tag = Some("pr-10".to_string());
    snap.current_scope_tag = Some("pr-11".to_string());

    // Conversation ignores scope switch.
    assert_eq!(
        evaluate_session_lifecycle(
            &snap,
            &conv,
            SessionLifecycleEvent::BeforeDeliver { force_fresh: false }
        ),
        SessionLifecycleDecision::KeepLive
    );
    // WorkSlot rotates on scope switch.
    assert_eq!(
        evaluate_session_lifecycle(
            &snap,
            &ws,
            SessionLifecycleEvent::BeforeDeliver { force_fresh: false }
        ),
        SessionLifecycleDecision::RotateFresh {
            reason: RotationReason::ScopeSwitched
        }
    );

    // Missing prior config_digest does not falsely drift.
    let mut no_digest = base_snapshot();
    no_digest.config_digest = None;
    no_digest.current_config_digest = "abc".to_string();
    assert_eq!(
        evaluate_session_lifecycle(
            &no_digest,
            &conv,
            SessionLifecycleEvent::BeforeDeliver { force_fresh: false }
        ),
        SessionLifecycleDecision::KeepLive
    );
}

#[test]
fn render_handoff_prompt_respects_utf8_and_max_chars_budget() {
    let handoff = SessionHandoff {
        mode: HandoffMode::ConversationResume,
        reason: RotationReason::ContextPressure,
        working_state: Some("当前正在重构会话生命周期状态机，已完成 Phase 1A 设计。".to_string()),
        active_dispatches: vec!["dispatch-42: 修复缓存 token 统计并补齐单测".to_string()],
        recent_turns: vec![
            HandoffTurn {
                sender: "user".to_string(),
                text: "请帮我把状态机和上下文交接逻辑一起落地，注意中文截断不要 panic。".repeat(20),
            },
            HandoffTurn {
                sender: "assistant".to_string(),
                text: "好的，正在处理 Phase 1A：cocli-driver-core 与 cocli-driver-claude。"
                    .to_string(),
            },
        ],
        memory_hint: Some("MEMORY.md 中记录了关键架构约束与端口分配。".to_string()),
    };

    let full = render_handoff_prompt(&handoff, PlatformActionTransport::Hybrid, 8_192);
    assert!(full.starts_with("<session_handoff "));
    assert!(full.ends_with("</session_handoff>"));
    assert!(full.contains("context_pressure"));
    assert!(full.contains("Working state:"));
    assert!(full.contains("Active dispatches:"));
    assert!(full.contains("Recent turns:"));
    assert!(full.contains("MCP tools or the cocli CLI"));

    let mcp_only = render_handoff_prompt(&handoff, PlatformActionTransport::Mcp, 8_192);
    assert!(mcp_only.contains("use MCP tools"));

    let cli_only = render_handoff_prompt(&handoff, PlatformActionTransport::Cli, 8_192);
    assert!(cli_only.contains("use the cocli CLI"));

    // Stress-test every small and medium UTF-8 char budget including multi-byte Chinese boundaries.
    for budget in [0, 1, 2, 3, 10, 32, 48, 64, 95, 120, 250, 500] {
        let out = render_handoff_prompt(&handoff, PlatformActionTransport::Mcp, budget);
        assert!(
            out.chars().count() <= budget,
            "budget {budget} exceeded: got {} chars",
            out.chars().count()
        );
        assert!(std::str::from_utf8(out.as_bytes()).is_ok());
        if budget >= 64 {
            assert!(
                out.ends_with("</session_handoff>"),
                "budget {budget} should preserve closing tag: {out}"
            );
        }
    }
}

#[test]
fn classify_common_session_error_covers_all_classes() {
    assert_eq!(
        classify_common_session_error("Session not found for id xyz"),
        Some(SessionErrorClass::InvalidOrExpiredSession)
    );
    assert_eq!(
        classify_common_session_error("Failed to resume: session expired"),
        Some(SessionErrorClass::InvalidOrExpiredSession)
    );
    assert_eq!(
        classify_common_session_error("Cannot resume with different model: incompatible model"),
        Some(SessionErrorClass::IncompatibleModelOrAgent)
    );
    assert_eq!(
        classify_common_session_error("API error: prompt is too long (210000 tokens)"),
        Some(SessionErrorClass::ContextOverflow)
    );
    assert_eq!(
        classify_common_session_error("HTTP 429 too many requests: rate limit exceeded"),
        Some(SessionErrorClass::RateLimitOrQuota)
    );
    assert_eq!(
        classify_common_session_error("everything completed normally on port 4290"),
        None
    );
    assert_eq!(classify_common_session_error("   "), None);
}

#[test]
fn session_types_roundtrip_serde() {
    let policy = SessionPolicy::conversation_default();
    let json = serde_json::to_string(&policy).unwrap();
    let decoded: SessionPolicy = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, policy);

    let decision = SessionLifecycleDecision::RotateFresh {
        reason: RotationReason::IdleExpired,
    };
    let json = serde_json::to_string(&decision).unwrap();
    let decoded: SessionLifecycleDecision = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, decision);
}

struct DummyDriver;

#[async_trait]
impl Driver for DummyDriver {
    fn name(&self) -> &str {
        "dummy"
    }
    fn mcp_tool_prefix(&self) -> &str {
        "mcp__"
    }
    fn busy_delivery_mode(&self) -> BusyDeliveryMode {
        BusyDeliveryMode::Gated
    }
    fn env_propagation(&self) -> EnvPropagation {
        EnvPropagation::Inherit
    }
    fn skill_compatibility(&self) -> SkillCompatibility {
        SkillCompatibility::Unsupported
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
        Err(DriverError::Unsupported)
    }
    fn parse_event(&self, _line: &str) -> Vec<DriverEvent> {
        Vec::new()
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
        false
    }
    fn skill_search_paths(&self, _workspace: &Path) -> Vec<PathBuf> {
        Vec::new()
    }
}

#[test]
fn driver_default_session_methods_work_on_trait_object() {
    let drv: Box<dyn Driver> = Box::new(DummyDriver);
    assert_eq!(drv.context_occupancy_tokens(1_000, 500, 2_000), 1_000);
    assert_eq!(
        drv.classify_session_error("context length exceeded"),
        Some(SessionErrorClass::ContextOverflow)
    );
    assert!(!drv.supports_in_place_reset());
    assert!(drv.supports_cross_turn_resume());
}
