-- Migration 023: Validate the claim_priority CHECK constraint added NOT VALID in 021.
--
-- VALIDATE CONSTRAINT scans proof_requests under a SHARE UPDATE EXCLUSIVE lock,
-- which does not block reads, inserts or updates, so the scan that 021 deferred
-- runs without stalling the service. Every row written before 020 holds the
-- default 0 and every later write is already checked, so it cannot fail.
ALTER TABLE proof_requests VALIDATE CONSTRAINT proof_requests_claim_priority_check;
