ALTER TABLE gateway_groups ADD COLUMN can_manage_system_tokens INTEGER NOT NULL DEFAULT 0 CHECK (can_manage_system_tokens IN (0, 1));

ALTER TABLE system_tokens ADD COLUMN priority TEXT CHECK (priority IN ('low', 'medium', 'high'));
ALTER TABLE system_tokens ADD COLUMN tools_enabled INTEGER NOT NULL DEFAULT 1 CHECK (tools_enabled IN (0, 1));

CREATE TABLE system_token_tool_prefs (
    token_id   TEXT NOT NULL,
    tool_key   TEXT NOT NULL,
    enabled    INTEGER NOT NULL CHECK (enabled IN (0, 1, 2)),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (token_id, tool_key),
    FOREIGN KEY (token_id) REFERENCES system_tokens(id) ON DELETE CASCADE
) STRICT;
