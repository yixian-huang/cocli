ALTER TABLE agents ADD COLUMN is_worker INTEGER NOT NULL DEFAULT 0;
ALTER TABLE agents ADD COLUMN owner_agent_id TEXT;
ALTER TABLE cocli_installation ADD COLUMN assistant_agent_id TEXT;

CREATE INDEX IF NOT EXISTS idx_agents_worker_lookup
    ON agents(is_worker, owner_agent_id, runtime, work_dir);

CREATE TABLE IF NOT EXISTS work_dispatches (
    id TEXT PRIMARY KEY NOT NULL,
    assistant_agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    worker_agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    runtime TEXT NOT NULL,
    dir TEXT NOT NULL,
    brief TEXT NOT NULL,
    source TEXT,
    permission_mode TEXT NOT NULL DEFAULT 'accept_edits',
    status TEXT NOT NULL,
    result_summary TEXT,
    result_message_id TEXT,
    error_detail TEXT,
    created_at TEXT NOT NULL,
    started_at TEXT,
    finished_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_work_dispatches_assistant_created
    ON work_dispatches(assistant_agent_id, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_work_dispatches_status_created
    ON work_dispatches(status, created_at ASC);

CREATE INDEX IF NOT EXISTS idx_work_dispatches_dir_status
    ON work_dispatches(dir, status);
