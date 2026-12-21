ALTER TABLE gateway_groups ADD COLUMN can_manage_system_tokens INTEGER NOT NULL DEFAULT 0 CHECK (can_manage_system_tokens IN (0, 1));
