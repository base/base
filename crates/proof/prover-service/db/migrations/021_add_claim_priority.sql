-- Migration 021: Add an explicit worker claim priority to proof_requests.
--
-- Workers claim every claimable normal job (0) of a proof type before any
-- backfill job (1). Requests written before this migration, and requests from
-- clients that do not send a priority, are normal.
--
-- A constant default makes this a catalog-only change; existing rows are not
-- rewritten. The CHECK constraint keeps the column to the known ranks, so a bad
-- write cannot insert a rank that outranks normal jobs. It is added NOT VALID
-- so Postgres does not scan proof_requests under this statement's ACCESS
-- EXCLUSIVE lock; it is still enforced on every insert and update, and every
-- existing row holds the default 0. Migration 022 adds the index that serves
-- the claim ordering, and migration 023 validates the constraint.
ALTER TABLE proof_requests
ADD COLUMN claim_priority SMALLINT NOT NULL DEFAULT 0,
ADD CONSTRAINT proof_requests_claim_priority_check CHECK (claim_priority IN (0, 1)) NOT VALID;

COMMENT ON COLUMN proof_requests.claim_priority IS 'Worker claim priority: 0 = normal, 1 = backfill. Lower values are claimed first.';
