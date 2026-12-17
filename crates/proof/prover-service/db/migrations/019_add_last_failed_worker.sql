-- Migration 019: Remember which worker last abandoned a proof job.
--
-- When a worker abandons a job it is requeued at once. Without these columns the
-- claim query would hand the job straight back to the worker that just failed it,
-- ahead of healthy workers, letting one failing worker burn the whole reclaim
-- budget. The claim query keeps the last failing worker away from the job for a
-- cooldown that grows with `attempt`; every other worker can claim it immediately.
ALTER TABLE proof_requests ADD COLUMN IF NOT EXISTS last_failed_worker_id TEXT;
ALTER TABLE proof_requests ADD COLUMN IF NOT EXISTS last_failed_at TIMESTAMP WITH TIME ZONE;

COMMENT ON COLUMN proof_requests.last_failed_worker_id IS 'Worker that most recently abandoned this job; NULL if it was never abandoned.';
COMMENT ON COLUMN proof_requests.last_failed_at IS 'Time of the most recent abandon; starts the cooldown for last_failed_worker_id.';
