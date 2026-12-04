//! Driver implementation for OpenCode CLI.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use cocli_driver_core::session::{classify_common_session_error, SessionErrorClass};
use cocli_driver_core::types::{
    BusyDeliveryMode, DriverAgentConfig, EnvPropagation, MessageMode, SkillCompatibility,
    SpawnConfig,
};
use cocli_driver_core::{Driver, DriverError, DriverEvent};

use crate::events::parse_line;
use crate::spawn::{spawn_opencode, SpawnContext};

pub struct OpenCodeDriver {
    opencode_binary: PathBuf,
    bridge_binary: PathBuf,
}

impl OpenCodeDriver {
    pub fn new(opencode_binary: PathBuf, bridge_binary: PathBuf) -> Self {
        Self {
            opencode_binary,
            bridge_binary,
        }
    }
}

#[async_trait]
impl Driver for OpenCodeDriver {
    fn name(&self) -> &str {
        "opencode"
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
        _work_dir: &Path,
        _config: &DriverAgentConfig,
        _agent_id: &str,
        _system_prompt: &str,
    ) -> Result<(), DriverError> {
        Ok(())
    }

    fn spawn(&self, cfg: &SpawnConfig) -> Result<tokio::process::Child, DriverError> {
        spawn_opencode(&SpawnContext {
            opencode_binary: &self.opencode_binary,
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
        vec![workspace.join(".opencode").join("skills")]
    }

    fn classify_session_error(&self, message: &str) -> Option<SessionErrorClass> {
        let lower = message.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }

        if lower.contains("session not found") {
            return Some(SessionErrorClass::InvalidOrExpiredSession);
        }

        if lower.contains("provider not found") || lower.contains("model not found") {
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
    fn opencode_classify_session_error_recognizes_opencode_and_common_errors() {
        let drv = OpenCodeDriver::new(PathBuf::from("opencode"), PathBuf::from("bridge"));
        assert_eq!(
            drv.classify_session_error("Session not found: oc-1"),
            Some(SessionErrorClass::InvalidOrExpiredSession)
        );
        assert_eq!(
            drv.classify_session_error("Provider not found: anthropic"),
            Some(SessionErrorClass::IncompatibleModelOrAgent)
        );
        assert_eq!(
            drv.classify_session_error("Model not found: claude-x"),
            Some(SessionErrorClass::IncompatibleModelOrAgent)
        );
        assert_eq!(
            drv.classify_session_error("Context limit reached"),
            Some(SessionErrorClass::ContextOverflow)
        );
        assert_eq!(
            drv.classify_session_error("Quota / rate limit exceeded"),
            Some(SessionErrorClass::RateLimitOrQuota)
        );
        assert_eq!(drv.classify_session_error("normal output"), None);
    }

    #[test]
    fn opencode_classify_session_error_falls_back_to_common() {
        let drv = OpenCodeDriver::new(PathBuf::from("opencode"), PathBuf::from("bridge"));
        assert_eq!(
            drv.classify_session_error("Failed to resume session"),
            Some(SessionErrorClass::InvalidOrExpiredSession)
        );
    }
}
