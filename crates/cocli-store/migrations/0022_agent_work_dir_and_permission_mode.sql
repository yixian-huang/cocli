ALTER TABLE agents ADD COLUMN work_dir TEXT;
ALTER TABLE agents ADD COLUMN permission_mode TEXT NOT NULL DEFAULT 'accept_edits';
