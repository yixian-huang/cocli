//! Spawn-args tests for Claude Code persistent stream-json driver.

use std::path::Path;

use cocli_driver_claude::spawn::build_spawn_args;
use cocli_driver_claude::SpawnContext;
use cocli_driver_core::types::PermissionMode;

fn ctx<'a>(
    resume_session: Option<&'a str>,
    model: &'a str,
    permission_mode: PermissionMode,
) -> SpawnContext<'a> {
    SpawnContext {
        claude_binary: Path::new("/bin/claude"),
        working_dir: Path::new("/tmp/ws"),
        private_dir: Path::new("/tmp/ws"),
        settings_file: None,
        model,
        mcp_config: Some(Path::new("/tmp/ws/.mcp-config.json")),
        resume_session,
        system_prompt: "PLATFORM CONTRACT",
        initial_prompt: "BOOTSTRAP TURN",
        env_vars: &[],
        permission_mode,
    }
}

#[test]
fn spawn_args_use_persistent_stream_json_stdin() {
    let args = build_spawn_args(&ctx(None, "", PermissionMode::AcceptEdits));
    assert_eq!(args[0], "--print");
    assert!(args.contains(&"--output-format".to_string()));
    assert!(args.contains(&"stream-json".to_string()));
    assert!(args.contains(&"--input-format".to_string()));
    assert!(!args.contains(&"BOOTSTRAP TURN".to_string()));
}

#[test]
fn spawn_args_includes_resume_session() {
    let args = build_spawn_args(&ctx(Some("sess_123"), "", PermissionMode::AcceptEdits));
    let idx = args.iter().position(|a| a == "--resume").unwrap();
    assert_eq!(args[idx + 1], "sess_123");
}

#[test]
fn spawn_args_includes_model_when_present() {
    let args = build_spawn_args(&ctx(None, "sonnet", PermissionMode::AcceptEdits));
    let idx = args.iter().position(|a| a == "--model").unwrap();
    assert_eq!(args[idx + 1], "sonnet");
}

#[test]
fn spawn_args_accept_edits_omits_bypass_flags() {
    let args = build_spawn_args(&ctx(Some("sid"), "sonnet", PermissionMode::AcceptEdits));
    assert!(
        !args.contains(&"--dangerously-skip-permissions".to_string()),
        "acceptEdits must never pass --dangerously-skip-permissions"
    );
    assert!(
        !args.contains(&"--allow-dangerously-skip-permissions".to_string()),
        "acceptEdits must never pass --allow-dangerously-skip-permissions"
    );
    let idx = args.iter().position(|a| a == "--permission-mode").unwrap();
    assert_eq!(args[idx + 1], "acceptEdits");
}

#[test]
fn spawn_args_read_only_uses_plan_mode() {
    let args = build_spawn_args(&ctx(None, "", PermissionMode::ReadOnly));
    assert!(!args.contains(&"--dangerously-skip-permissions".to_string()));
    let idx = args.iter().position(|a| a == "--permission-mode").unwrap();
    assert_eq!(args[idx + 1], "plan");
}

#[test]
fn spawn_args_work_dir_passes_add_dir_settings_and_append_system_prompt() {
    let mut c = ctx(None, "sonnet", PermissionMode::AcceptEdits);
    c.working_dir = Path::new("/tmp/repo");
    c.private_dir = Path::new("/tmp/private-agent");
    c.settings_file = Some(Path::new("/tmp/private-agent/.claude/settings.dispatch.json"));
    let args = build_spawn_args(&c);
    assert!(args
        .windows(2)
        .any(|w| w == ["--append-system-prompt", "PLATFORM CONTRACT"]));
    assert!(args
        .windows(2)
        .any(|w| w == ["--add-dir", "/tmp/private-agent"]));
    assert!(args
        .windows(2)
        .any(|w| w == ["--settings", "/tmp/private-agent/.claude/settings.dispatch.json"]));
}

#[test]
fn spawn_args_canonical_order_for_bypass_mode() {
    let args = build_spawn_args(&ctx(Some("sid"), "sonnet", PermissionMode::Bypass));
    let expected: Vec<String> = [
        "--print",
        "--allow-dangerously-skip-permissions",
        "--dangerously-skip-permissions",
        "--verbose",
        "--permission-mode",
        "bypassPermissions",
        "--output-format",
        "stream-json",
        "--input-format",
        "stream-json",
        "--include-partial-messages",
        "--append-system-prompt",
        "PLATFORM CONTRACT",
        "--model",
        "sonnet",
        "--mcp-config",
        "/tmp/ws/.mcp-config.json",
        "--resume",
        "sid",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(args, expected);
}
