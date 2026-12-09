-- A personal agent's persistent environment (docs/agents-environment.md).
-- A row means the owner turned the environment on; whether its actor runs
-- or is suspended comes live from the runner, never from this table.
CREATE TABLE agent_environments (
    agent_id    TEXT PRIMARY KEY NOT NULL REFERENCES agents(principal_id) ON DELETE CASCADE,
    state       TEXT NOT NULL,
    error       TEXT,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
) STRICT;

ALTER TABLE gateway_groups ADD COLUMN can_use_agent_environment INTEGER NOT NULL DEFAULT 0 CHECK (can_use_agent_environment IN (0, 1));
