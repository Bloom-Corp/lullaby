-- The worker's platform claim starts from the platform's webhooks (`organization_id IS NULL`) and
-- runs after every batch of attempts. With no index on them it read every organization's webhook
-- each time to find the platform's few.
--
-- `webhooks` is small (five per organization), so building this takes moments; writes to the table
-- wait meanwhile.
--
-- Roll back by hand: DROP INDEX idx_webhooks_platform; then delete version 12 from
-- _sqlx_migrations.

CREATE INDEX IF NOT EXISTS idx_webhooks_platform
    ON webhooks (id) WHERE organization_id IS NULL;
