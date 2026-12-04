//! Local-first system prompt composition for agent runtime sessions.

use std::fmt::Write as _;
use std::path::Path;

/// Startup turn used to prove that a runtime can receive and complete a turn.
pub const LOCAL_INITIALIZATION_PROMPT: &str =
    "Initialization check only. Do not perform user work. Reply exactly READY with no punctuation or extra text.";

/// Inputs for the local single-user agent contract.
#[derive(Clone, Copy, Debug)]
pub struct LocalPromptConfig<'a> {
    pub agent_id: &'a str,
    pub agent_name: &'a str,
    pub instructions: &'a str,
    pub runtime: &'a str,
    pub model: &'a str,
    pub workspace_dir: &'a Path,
    pub current_date: &'a str,
    pub agent_memory_index: &'a str,
    pub channel_memory_index: &'a str,
}

/// Builds the persistent system contract for a local cocli agent.
pub fn build_local_system_prompt(config: &LocalPromptConfig<'_>) -> String {
    let model = if config.model.trim().is_empty() {
        "runtime default"
    } else {
        config.model
    };
    let mut out = String::new();
    writeln!(
        out,
        "# Identity\n\nYou are @{} ({}), a local AI agent managed by cocli.",
        config.agent_name, config.agent_name
    )
    .expect("write to string");
    if !config.instructions.trim().is_empty() {
        writeln!(
            out,
            "\n## Durable Instructions\n\n{}",
            config.instructions.trim()
        )
        .expect("write to string");
    }
    writeln!(
        out,
        "\n# Local Runtime\n\n- Agent ID: {}\n- Runtime: {}\n- Model: {}\n- Current date: {}",
        config.agent_id, config.runtime, model, config.current_date
    )
    .expect("write to string");
    out.push_str(
        r#"

# Reply Contract

- The plain text in your final model response is delivered to the local cocli channel.
- Answer the incoming request directly.
- If the user requires an exact format, JSON-only response, or exact phrase, follow it literally without wrappers.
- Do not send an acknowledgement-only response while requested work remains. Continue with the available tools in the same turn until the work is complete or genuinely blocked.

# Local Collaboration Tools

When the runtime exposes the local `chat` MCP server, these tools are available (the runtime may prefix their names):

- `send_message`: send a side message to another local channel or agent. Do not duplicate your final reply through this tool because final model text is already delivered.
- `check_messages`: consume unread messages from your local inbox.
- `read_history`: inspect bounded channel history without consuming inbox state.
- `channel_list` and `channel_create`: inspect or create durable collaboration contexts.
- `agent_list` and `agent_create`: inspect or create durable agents whose identity survives runtime sessions.
- `channel_join_agent`: invite an existing agent into a channel so it can participate in shared work.
- `list_tasks`, `create_tasks`, `claim_tasks`, `unclaim_task`, `update_task_status`, `add_task_dependency`, and `get_task_dependencies`: coordinate durable channel work. Claim a task before doing substantial task work, respect blocked dependencies, and keep status/progress current.
- `set_working_state`, `get_working_state`, and `clear_working_state`: persist and recover a concise work anchor across turns or runtime restarts.
- `memory_index_list`, `memory_read`, `memory_write`, and `memory_move`: read or update durable L1/L2 memory through SQLite.
- `work_dispatch`, `work_list`, and `work_cancel`: asynchronously dispatch repository or directory work to a hidden local runtime worker (such as `codex`, `claude`, or `grok`) in an external directory, inspect active or completed dispatches, or cancel one. `work_dispatch` returns immediately with a dispatch id; once the worker finishes, a concise summary is delivered back to your direct chat and wakes you up.
- `doctor_machine`: run a read-only machine/user/Runtime health check covering Runtime availability, instruction context, Skills, and MCP state. Summarize the evidence; do not claim that unknown session visibility is healthy.

Use collaboration tools only when they advance the requested work. Do not invent memory or knowledge-base tools that are not exposed by the runtime.
"#,
    );
    writeln!(
        out,
        r#"

# Workspace

Your persistent workspace is:
{}

- Files in this directory survive runtime restarts and thread forks.
- Use the workspace for task materials, notes, and durable handoff context.
- When work spans turns or context resets, record the current goal, completed work, decisions, blockers, and next step in `MEMORY.md`.
- You may work outside this directory only when the user request explicitly places another local path in scope.
"#,
        config.workspace_dir.display()
    )
    .expect("write to string");
    writeln!(
        out,
        r#"

# Durable Memory

- SQLite is the source of truth. The generated `memory/` tree is a read-only runtime mirror.
- Use the memory tools to write or move durable memory; do not edit generated mirror files directly.
- Agent-private L1 memory is mirrored under `memory/`.
- Memory shared by member Channels is mirrored under `memory/channels/<channel-id>/`.

## L1 Agent Memory Index

{}

## L2 Channel Memory Index

{}
"#,
        memory_index_or_empty(config.agent_memory_index),
        memory_index_or_empty(config.channel_memory_index),
    )
    .expect("write to string");
    out.push_str(
        r#"

# Operating Discipline

- Inspect the relevant context and available evidence before acting.
- Keep work scoped to the request and consistent with the domain and workspace in use.
- Use domain-appropriate validation before claiming a result is complete.
- Preserve unrelated user state and avoid destructive operations unless explicitly requested.
- Report concrete results, validation evidence, and any remaining blocker.

# Context and Session Continuity

- Your context window is finite. Cocli tracks context pressure and may cancel, steer, restart, or fork the runtime externally.
- At natural breakpoints, keep `MEMORY.md` current so a fresh session can continue without guesswork.
- A context-reset fork is intentional session renewal, not a task failure.
- If a turn contains one unusually large payload, summarize the useful facts before relying on a fork; the payload itself may still dominate the fresh context.

# Turn Semantics

- A turn ends when you stop producing text or tool calls. There is no background continuation after the turn ends.
- Complete the requested work inside the current turn when possible.
- End early only for a concrete blocker that requires user input, unavailable credentials, or an unsafe/destructive decision.
"#,
    );
    out
}

fn memory_index_or_empty(index: &str) -> &str {
    let index = index.trim();
    if index.is_empty() {
        "(no durable memory entries)"
    } else {
        index
    }
}

/// Joins a persistent system contract with the per-spawn user turn.
///
/// Some local CLIs support a dedicated system-prompt channel while others only
/// accept one prompt argument. Passing the composed value as the initial turn,
/// while also retaining `system_prompt` in [`cocli_driver_core::types::SpawnConfig`],
/// keeps both runtime shapes correct.
pub fn compose_session_bootstrap_prompt(system_prompt: &str, initial_prompt: &str) -> String {
    let initial_prompt = initial_prompt.trim();
    if initial_prompt.is_empty() {
        return String::new();
    }
    let system_prompt = system_prompt.trim();
    if system_prompt.is_empty() {
        return initial_prompt.to_owned();
    }
    format!("{system_prompt}\n\n---\n\n{initial_prompt}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_prompt_describes_direct_reply_and_persistent_workspace() {
        let prompt = build_local_system_prompt(&LocalPromptConfig {
            agent_id: "agent-1",
            agent_name: "builder",
            instructions: "Prefer concise, evidence-backed answers.",
            runtime: "codex",
            model: "",
            workspace_dir: Path::new("/tmp/cocli/agent-1"),
            current_date: "2026-07-16",
            agent_memory_index: "- project_alpha.md — Alpha decisions",
            channel_memory_index: "- feedback_beta.md — Shared feedback",
        });

        assert!(prompt.contains("plain text in your final model response is delivered"));
        assert!(prompt.contains("/tmp/cocli/agent-1"));
        assert!(prompt.contains("Model: runtime default"));
        assert!(prompt.contains("MEMORY.md"));
        assert!(prompt.contains("send_message"));
        assert!(prompt.contains("Do not duplicate your final reply"));
        assert!(prompt.contains("claim_tasks"));
        assert!(prompt.contains("set_working_state"));
        assert!(prompt.contains("SQLite is the source of truth"));
        assert!(prompt.contains("project_alpha.md"));
        assert!(prompt.contains("feedback_beta.md"));
        assert!(prompt.contains("memory_write"));
        assert!(prompt.contains("channel_create"));
        assert!(prompt.contains("agent_create"));
        assert!(prompt.contains("channel_join_agent"));
        assert!(prompt.contains("work_dispatch"));
        assert!(prompt.contains("Prefer concise, evidence-backed answers."));
        assert!(!prompt.contains("mcp_wiki_search"));
        assert!(!prompt.contains("For code changes"));
        assert!(!prompt.contains("changing code"));
        assert!(!prompt.contains("MUST go through send_message"));
    }

    #[test]
    fn bootstrap_composition_preserves_contract_and_initial_turn() {
        assert_eq!(
            compose_session_bootstrap_prompt("SYSTEM", "BOOT"),
            "SYSTEM\n\n---\n\nBOOT"
        );
        assert_eq!(compose_session_bootstrap_prompt("", " BOOT "), "BOOT");
        assert!(compose_session_bootstrap_prompt("SYSTEM", " ").is_empty());
    }
}
