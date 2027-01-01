-- The settings document (0061) also owns pools, tool servers and prompt
-- classes. Rules need no mark: they hang on a frontend model that has one.
ALTER TABLE model_pools    ADD COLUMN from_settings boolean NOT NULL DEFAULT false;
ALTER TABLE mcp_servers    ADD COLUMN from_settings boolean NOT NULL DEFAULT false;
ALTER TABLE prompt_classes ADD COLUMN from_settings boolean NOT NULL DEFAULT false;
