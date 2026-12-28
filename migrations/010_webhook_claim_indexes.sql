-- Claiming an organization's webhook delivery looks up, per webhook, its oldest waiting delivery
-- and whether one is already in flight. Neither had an index: both read the webhook's delivery
-- history, and with statistics older than a burst of events the in-flight check scanned the whole
-- table once per waiting row, for tens of seconds per claim while no webhook was delivered.
--
-- Both indexes are partial, so they hold only waiting rows and rows with a lease, not history.
-- `next_attempt_at > '-infinity'` excludes no time: it keeps the index of waiting rows to the
-- organization claim, which says the same, and away from the platform claim.
--
-- Building them reads `webhook_deliveries` twice (well under a second per million rows on a
-- laptop) and blocks writes to it, not reads, until this migration commits; audit events that
-- queue a delivery wait that long. On a very large table, create both by hand with
-- CREATE INDEX CONCURRENTLY and these names before upgrading; this file then does nothing.
--
-- Roll back by hand: DROP INDEX idx_webhook_deliveries_hook_pending,
-- idx_webhook_deliveries_leased; then delete version 10 from _sqlx_migrations.

CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_hook_pending
    ON webhook_deliveries (webhook_id, next_attempt_at, id)
    WHERE status = 'pending' AND next_attempt_at > '-infinity';
CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_leased
    ON webhook_deliveries (webhook_id) WHERE leased_until IS NOT NULL;
