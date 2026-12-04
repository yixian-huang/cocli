//! Driver implementation for Cursor Agent CLI.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use cocli_driver_core::session::{classify_common_session_error, SessionErrorClass};
use cocli_driver_core::types::{
    BusyDeliveryMode, DriverAgentConfig, EnvPropagation, MessageMode, NativeSkillProbe,
    SkillCompatibility, SpawnConfig,
};
use cocli_driver_core::{Driver, DriverError, DriverEvent};

use crate::events::parse_line;
use crate::skill_probe;
use crate::spawn::{spawn_cursor, SpawnContext};

pub struct CursorDriver {
    cursor_binary: PathBuf,
    bridge_binary: PathBuf,
}

impl CursorDriver {
    pub fn new(cursor_binary: PathBuf, bridge_binary: PathBuf) -> Self {
        Self {
            cursor_binary,
            bridge_binary,
        }
    }
}

#[async_trait]
impl Driver for CursorDriver {
    fn name(&self) -> &str {
        "cursor"
    }

    fn mcp_tool_prefix(&self) -> &str {
        "mcp__chat__"
    }

    fn requires_initial_prompt(&self) -> bool {
        true
    }

    fn busy_delivery_mode(&self) -> BusyDeliveryMode {
        BusyDeliveryMode::Direct
    }

    fn env_propagation(&self) -> EnvPropagation {
        EnvPropagation::SettingsCopy
    }

    fn skill_compatibility(&self) -> SkillCompatibility {
        SkillCompatibility::Uncertain
    }

    fn prepare_workspace(
        &self,
        work_dir: &Path,
        _config: &DriverAgentConfig,
        _agent_id: &str,
        _system_prompt: &str,
    ) -> Result<(), DriverError> {
        std::fs::create_dir_all(work_dir.join(".cursor")).map_err(DriverError::Io)
    }

    fn spawn(&self, cfg: &SpawnConfig) -> Result<tokio::process::Child, DriverError> {
        spawn_cursor(&SpawnContext {
            cursor_binary: &self.cursor_binary,
            working_dir: cfg.working_dir,
            bridge_binary: &self.bridge_binary,
            agent_id: cfg.agent_id,
            server_url: cfg.server_url,
            auth_token: cfg.auth_token,
            model: cfg.model,
            resume_session: cfg.resume_session,
            prompt: cfg.initial_prompt,
            no_bridge: false,
        })
        .map_err(DriverError::Io)
    }

    fn parse_event(&self, line: &str) -> Vec<DriverEvent> {
        parse_line(line)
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

    fn skill_search_paths(&self, workspace: &Path) -> Vec<PathBuf> {
        let mut paths = vec![
            workspace.join(".cursor").join("skills"),
            workspace.join(".agents").join("skills"),
            workspace.join(".claude").join("skills"),
            workspace.join(".codex").join("skills"),
        ];
        if let Some(home) = dirs::home_dir() {
            paths.push(home.join(".cursor").join("skills"));
            paths.push(home.join(".agents").join("skills"));
            paths.push(home.join(".claude").join("skills"));
            paths.push(home.join(".codex").join("skills"));
        }
        paths
    }

    async fn probe_skills(
        &self,
        workspace: &Path,
    ) -> Result<Option<NativeSkillProbe>, DriverError> {
        skill_probe::probe_skills(&self.cursor_binary, workspace).await
    }

    fn classify_session_error(&self, message: &str) -> Option<SessionErrorClass> {
        let lower = message.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }

        if lower.contains("session not found") || lower.contains("chat not found") {
            return Some(SessionErrorClass::InvalidOrExpiredSession);
        }

        if lower.contains("invalid model") || lower.contains("unsupported model") {
            return Some(SessionErrorClass::IncompatibleModelOrAgent);
        }

        if lower.contains("context limit") {
            return Some(SessionErrorClass::ContextOverflow);
        }

        if lower.contains("rate limit") || lower.contains("quota") {
            return Some(SessionErrorClass::RateLimitOrQuota);
        }

        classify_common_session_error(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_classify_session_error_recognizes_cursor_and_common_errors() {
        let drv = CursorDriver::new(PathBuf::from("cursor-agent"), PathBuf::from("bridge"));
        assert_eq!(
            drv.classify_session_error("Chat not found: c-123"),
            Some(SessionErrorClass::InvalidOrExpiredSession)
        );
        assert_eq!(
            drv.classify_session_error("Invalid model selected"),
            Some(SessionErrorClass::IncompatibleModelOrAgent)
        );
        assert_eq!(
            drv.classify_session_error("Context limit reached for prompt"),
            Some(SessionErrorClass::ContextOverflow)
        );
        assert_eq!(
            drv.classify_session_error("Rate limit / quota reached"),
            Some(SessionErrorClass::RateLimitOrQuota)
        );
        assert_eq!(drv.classify_session_error("normal output"), None);
    }

    #[test]
    fn cursor_classify_session_error_falls_back_to_common() {
        let drv = CursorDriver::new(PathBuf::from("cursor-agent"), PathBuf::from("bridge"));
        assert_eq!(
            drv.classify_session_error("context_length_exceeded"),
            Some(SessionErrorClass::ContextOverflow)
        );
        assert_eq!(
            drv.classify_session_error("Unable to resume chat"),
            Some(SessionErrorClass::InvalidOrExpiredSession)
        );
    }
}
