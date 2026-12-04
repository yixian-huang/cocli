CREATE TABLE IF NOT EXISTS agent_session_bindings (
    agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    scope_key TEXT NOT NULL,
    active_session_row_id TEXT,
    cli_session_id TEXT,
    config_digest TEXT,
    last_scope_tag TEXT,
    status TEXT NOT NULL DEFAULT 'active',
    turn_count INTEGER NOT NULL DEFAULT 0,
    last_context_pct INTEGER,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    tainted INTEGER NOT NULL DEFAULT 0,
    pending_rotate_reason TEXT,
    created_at TEXT NOT NULL,
    last_active_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (agent_id, scope_key)
);

CREATE INDEX IF NOT EXISTS idx_agent_session_bindings_status
    ON agent_session_bindings(status, last_active_at DESC);

ALTER TABLE work_dispatches ADD COLUMN session_mode TEXT NOT NULL DEFAULT 'auto';
