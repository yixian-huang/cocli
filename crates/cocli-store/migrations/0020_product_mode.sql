-- Installation-wide product shell. Task is the default for new installs.
-- Existing installs that already have Skill or MCP desired-state profiles
-- keep Customize until the user switches. Governance tables are not modified.
ALTER TABLE cocli_installation ADD COLUMN product_mode TEXT NOT NULL DEFAULT 'task';

UPDATE cocli_installation
SET product_mode = 'customize'
WHERE EXISTS (SELECT 1 FROM skill_profiles LIMIT 1)
   OR EXISTS (SELECT 1 FROM mcp_profiles LIMIT 1);
