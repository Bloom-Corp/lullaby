-- GET /organizations/:org_id/members reads a page at a time in join order; this serves the order and
-- the position after the last row, so a page does not sort the whole organization.
-- Roll back: DROP INDEX IF EXISTS idx_orgmember_org_joined;
CREATE INDEX IF NOT EXISTS idx_orgmember_org_joined
    ON organization_members (organization_id, joined_at, user_id);
