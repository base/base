use base_prover_service_protocol::{
    PROOF_REQUEST_CANCELLED_MESSAGE, ProofResult as ProtocolProofResult, ZkBackend,
};
use chrono::{TimeDelta, Utc};
use sqlx::{FromRow, PgPool, Result, Row};
use uuid::Uuid;

use crate::{
    AbandonProofJob, AbandonProofOutcome, ApiProofType, CancelProofRequestOutcome, ClaimAuth,
    ClaimProofJob, CompleteClaimedProofJob, CreateProofRequest, CreateProofRequestError,
    CreateProofRequestOutcome, CreateProofRequestValidationError, DeleteProofRequestOutcome,
    FailExpiredProofJobs, HeartbeatOutcome, HeartbeatProofJob, JobLockState, ProofJob,
    ProofJobStatus, ProofRequest, ProofRequestListItem, ProofRequestPage, ProofSession,
    ProofStatus, ProofType, ProofTypeQueueStats, PruneTerminalProofRequests, RecordSessionOutcome,
    SessionStatus, SessionType, SubmitProofOutcome, TeeKind, WorkerSessionUpsert, ZkVmKind,
    canonical_session_id,
};

/// Repository for proof request database operations
#[derive(Clone, Debug)]
pub struct ProofRequestRepo {
    pool: PgPool,
}

impl ProofRequestRepo {
    /// Create a new repository instance with the given database pool
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Atomically create or replay a proof request, requeueing a failed row
    /// only when `retry_failed` explicitly allows it.
    pub async fn create_for_worker_queue(
        &self,
        req: CreateProofRequest,
        max_retries: i32,
        retry_failed: bool,
    ) -> std::result::Result<CreateProofRequestOutcome, CreateProofRequestError> {
        let prepared = PreparedProofRequest::try_from(req)?;
        let mut tx = self.pool.begin().await?;

        let insert_result = sqlx::query(
            r#"
            INSERT INTO proof_requests (
                id, session_id, request_payload, api_proof_type, zk_vm, tee_kind, zk_backend,
                start_block_number, number_of_blocks_to_prove, sequence_window, proof_type, status,
                prover_address, l1_head
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
            ON CONFLICT ((COALESCE(session_id, id::text))) DO NOTHING
            "#,
        )
        .bind(prepared.id)
        .bind(&prepared.session_id)
        .bind(&prepared.request_payload)
        .bind(prepared.api_proof_type)
        .bind(prepared.zk_vm)
        .bind(prepared.tee_kind)
        .bind(prepared.zk_backend.map(|zk_backend| zk_backend.as_str()))
        .bind(prepared.start_block_number)
        .bind(prepared.number_of_blocks_to_prove)
        .bind(prepared.sequence_window)
        .bind(prepared.proof_type)
        .bind(ProofStatus::Created)
        .bind(&prepared.prover_address)
        .bind(&prepared.l1_head)
        .execute(&mut *tx)
        .await?;

        if insert_result.rows_affected() > 0 {
            tx.commit().await?;
            return Ok(CreateProofRequestOutcome::Created(prepared.id));
        }

        // Conflict path: `FOR UPDATE` serializes with retries and workers.
        let row = sqlx::query(
            r#"
            SELECT id, COALESCE(session_id, id::text) AS session_id,
                   request_payload, api_proof_type, zk_vm, tee_kind, zk_backend,
                   start_block_number, number_of_blocks_to_prove, sequence_window,
                   proof_type, status, error_message, prover_address, l1_head,
                   retry_count
            FROM proof_requests
            WHERE COALESCE(session_id, id::text) = $1
            FOR UPDATE
            "#,
        )
        .bind(&prepared.session_id)
        .fetch_optional(&mut *tx)
        .await?;

        let Some(row) = row else {
            tx.rollback().await?;
            return Err(CreateProofRequestError::SessionRowMissingAfterConflict {
                id: prepared.id,
            });
        };

        let existing_id: Uuid = row.get("id");
        let params = CreateRequestParams {
            request_payload: &prepared.request_payload,
            api_proof_type: prepared.api_proof_type.as_str(),
            zk_vm: prepared.zk_vm.map(ZkVmKind::as_str),
            tee_kind: prepared.tee_kind.map(TeeKind::as_str),
            zk_backend: prepared.zk_backend.map(|zk_backend| zk_backend.as_str()),
            start_block_number: prepared.start_block_number,
            number_of_blocks_to_prove: prepared.number_of_blocks_to_prove,
            sequence_window: prepared.sequence_window,
            proof_type: prepared.proof_type.map(Into::into),
            prover_address: prepared.prover_address.as_deref(),
            l1_head: prepared.l1_head.as_deref(),
        };
        let status: ProofStatus = row.try_get("status")?;

        let mismatch = match status {
            ProofStatus::Failed => params.first_mismatch_allowing_l1_head_replacement(&row),
            // Non-failed existing requests are replay-only; l1_head replacement is only for failed retries.
            ProofStatus::Created
            | ProofStatus::Pending
            | ProofStatus::Running
            | ProofStatus::Succeeded => params.first_mismatch(&row),
        };
        if let Some(field) = mismatch {
            tx.rollback().await?;
            return Err(CreateProofRequestError::IdCollision { id: existing_id, field });
        }

        match status {
            ProofStatus::Created
            | ProofStatus::Pending
            | ProofStatus::Running
            | ProofStatus::Succeeded => {
                tx.rollback().await?;
                Ok(CreateProofRequestOutcome::Replayed(existing_id))
            }
            ProofStatus::Failed => {
                if row.get::<Option<&str>, _>("error_message")
                    == Some(PROOF_REQUEST_CANCELLED_MESSAGE)
                {
                    tx.rollback().await?;
                    return Ok(CreateProofRequestOutcome::Cancelled(existing_id));
                }
                if !retry_failed {
                    tx.rollback().await?;
                    return Ok(CreateProofRequestOutcome::RetryNotAllowed(existing_id));
                }

                let retry_count: i32 = row.get("retry_count");
                if retry_count >= max_retries {
                    tx.rollback().await?;
                    return Ok(CreateProofRequestOutcome::RetryExhausted(existing_id));
                }

                sqlx::query(
                    r#"
                    UPDATE proof_sessions
                    SET status = $1,
                        error_message = COALESCE(error_message, $2),
                        completed_at = NOW()
                    WHERE proof_request_id = $3 AND status IN ($4, $5, $6)
                    "#,
                )
                .bind(SessionStatus::Failed)
                .bind("cleared during worker-queue requeue")
                .bind(existing_id)
                .bind(SessionStatus::Submitting)
                .bind(SessionStatus::Running)
                .bind(SessionStatus::Completed)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    r#"
                    UPDATE proof_requests
                    SET status = $1,
                        request_payload = $2,
                        l1_head = $3,
                        zk_backend = $4,
                        job_status = 'PENDING',
                        retry_count = retry_count + 1,
                        error_message = NULL,
                        stark_receipt = NULL,
                        snark_receipt = NULL,
                        result_payload = NULL,
                        tee_signer = NULL,
                        submitted_by_worker_id = NULL,
                        submitted_lock_id = NULL,
                        completed_at = NULL,
                        worker_id = NULL,
                        lock_id = NULL,
                        lock_expires_at = NULL,
                        claimed_at = NULL,
                        last_heartbeat_at = NULL,
                        attempt = 0
                    WHERE id = $5
                    "#,
                )
                .bind(ProofStatus::Created)
                .bind(&prepared.request_payload)
                .bind(&prepared.l1_head)
                .bind(prepared.zk_backend.map(|backend| backend.as_str()))
                .bind(existing_id)
                .execute(&mut *tx)
                .await?;

                tx.commit().await?;
                Ok(CreateProofRequestOutcome::Requeued(existing_id))
            }
        }
    }

    /// Cancel a non-terminal Cluster or Network proof request by public session id.
    ///
    /// The request is failed with [`PROOF_REQUEST_CANCELLED_MESSAGE`] and its worker
    /// claim is cleared, so a late submit from the previous owner is rejected.
    pub async fn cancel_proof_request_by_session_id(
        &self,
        session_id: &str,
    ) -> Result<CancelProofRequestOutcome> {
        let session_id = canonical_session_id(session_id)
            .map_err(|e| sqlx::Error::InvalidArgument(e.to_string()))?;
        let mut tx = self.pool.begin().await?;

        // `zk_backend` is NULL for TEE rows and for ZK rows written before
        // migration 014, which the claim query treats as `cluster`.
        let row = sqlx::query(
            r#"
            SELECT status, error_message,
                   api_proof_type IS DISTINCT FROM 'tee'
                       AND COALESCE(zk_backend, 'cluster') IN ('cluster', 'network')
                       AS cancellable
            FROM proof_requests
            WHERE COALESCE(session_id, id::text) = $1
            FOR UPDATE
            "#,
        )
        .bind(&session_id)
        .fetch_optional(&mut *tx)
        .await?;

        let Some(row) = row else {
            tx.rollback().await?;
            return Ok(CancelProofRequestOutcome::NotFound);
        };

        if !row.get::<bool, _>("cancellable") {
            tx.rollback().await?;
            return Ok(CancelProofRequestOutcome::UnsupportedBackend);
        }

        let status: ProofStatus = row.try_get("status")?;
        if status == ProofStatus::Failed
            && row.get::<Option<&str>, _>("error_message") == Some(PROOF_REQUEST_CANCELLED_MESSAGE)
        {
            tx.rollback().await?;
            return Ok(CancelProofRequestOutcome::AlreadyCancelled);
        }
        if matches!(status, ProofStatus::Succeeded | ProofStatus::Failed) {
            tx.rollback().await?;
            return Ok(CancelProofRequestOutcome::AlreadyTerminal(status));
        }

        let columns = PROOF_JOB_RETURNING_COLUMNS;
        let sql = format!(
            r#"
            UPDATE proof_requests
            SET status = 'FAILED',
                job_status = 'FAILED',
                error_message = $2,
                completed_at = NOW(),
                worker_id = NULL,
                lock_id = NULL,
                lock_expires_at = NULL,
                claimed_at = NULL,
                last_heartbeat_at = NULL
            WHERE COALESCE(session_id, id::text) = $1
            RETURNING {columns}
            "#
        );
        let row = sqlx::query(&sql)
            .bind(&session_id)
            .bind(PROOF_REQUEST_CANCELLED_MESSAGE)
            .fetch_one(&mut *tx)
            .await?;
        let job = row_to_proof_job(&row)?;

        tx.commit().await?;
        Ok(CancelProofRequestOutcome::Cancelled(Box::new(job)))
    }

    /// Delete a terminal proof request by public session id.
    pub async fn delete_proof_request_by_session_id(
        &self,
        session_id: &str,
    ) -> Result<DeleteProofRequestOutcome> {
        let session_id = canonical_session_id(session_id)
            .map_err(|e| sqlx::Error::InvalidArgument(e.to_string()))?;
        let mut tx = self.pool.begin().await?;

        let row = sqlx::query(
            r#"
            SELECT id, status
            FROM proof_requests
            WHERE COALESCE(session_id, id::text) = $1
            FOR UPDATE
            "#,
        )
        .bind(&session_id)
        .fetch_optional(&mut *tx)
        .await?;

        let Some(row) = row else {
            tx.rollback().await?;
            return Ok(DeleteProofRequestOutcome::NotFound);
        };

        let status: ProofStatus = row.try_get("status")?;
        if !matches!(status, ProofStatus::Succeeded | ProofStatus::Failed) {
            tx.rollback().await?;
            return Ok(DeleteProofRequestOutcome::NotCompleted(status));
        }

        let id: Uuid = row.get("id");
        sqlx::query("DELETE FROM proof_request_outbox WHERE proof_request_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM proof_requests WHERE id = $1").bind(id).execute(&mut *tx).await?;

        tx.commit().await?;
        Ok(DeleteProofRequestOutcome::Deleted)
    }

    /// Delete completed TEE proof requests produced by one reported signer.
    ///
    /// The `tee_signer` column is stored as lowercase `0x`-prefixed hex (via
    /// `format!("{addr:#x}")`). The lookup lowercases its argument to match that
    /// contract, so a differently-cased caller string still matches stored rows.
    pub async fn delete_proof_requests_by_tee_signer(&self, tee_signer: &str) -> Result<u64> {
        let tee_signer = tee_signer.to_lowercase();
        let mut tx = self.pool.begin().await?;
        let ids = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM proof_requests \
             WHERE tee_signer = $1 AND status = 'SUCCEEDED' FOR UPDATE",
        )
        .bind(&tee_signer)
        .fetch_all(&mut *tx)
        .await?;

        if ids.is_empty() {
            return Ok(0);
        }

        sqlx::query("DELETE FROM proof_request_outbox WHERE proof_request_id = ANY($1)")
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
        let deleted = sqlx::query("DELETE FROM proof_requests WHERE id = ANY($1)")
            .bind(&ids)
            .execute(&mut *tx)
            .await?
            .rows_affected();

        tx.commit().await?;
        Ok(deleted)
    }

    /// Get a proof request by public protocol session ID.
    pub async fn get_by_session_id(&self, session_id: &str) -> Result<Option<ProofRequest>> {
        let session_id = canonical_session_id(session_id)
            .map_err(|e| sqlx::Error::InvalidArgument(e.to_string()))?;
        let row = sqlx::query(
            r#"
            SELECT
                id, COALESCE(session_id, id::text) AS session_id,
                request_payload, api_proof_type, zk_vm, tee_kind, zk_backend,
                start_block_number, number_of_blocks_to_prove, sequence_window, proof_type,
                stark_receipt, snark_receipt, result_payload,
                submitted_by_worker_id, submitted_lock_id,
                status, error_message,
                prover_address, l1_head,
                created_at, updated_at, completed_at, retry_count
            FROM proof_requests
            WHERE COALESCE(session_id, id::text) = $1
            "#,
        )
        .bind(&session_id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(|r| row_to_proof_request(&r)).transpose()
    }

    // ========== Worker Job API Methods ==========

    /// Atomically claim the next eligible worker proof job (`getNextProof`).
    ///
    /// Expired claims are reclaimable while `attempt < max_attempts`. The worker
    /// that last abandoned a job skips it until its abandon cooldown has elapsed
    /// (see [`ClaimProofJob::abandon_cooldown_base_seconds`]). Rows are locked with
    /// `FOR UPDATE SKIP LOCKED` so concurrent workers do not double-claim.
    pub async fn claim_next_proof_job(&self, req: ClaimProofJob) -> Result<Option<ProofJob>> {
        let lock_id = Uuid::new_v4();
        let sql = claim_query(req.api_proof_type);

        let row = match req.api_proof_type {
            ApiProofType::Tee => {
                sqlx::query(&sql)
                    .bind(&req.worker_id)
                    .bind(lock_id)
                    .bind(i64::from(req.lock_duration_seconds))
                    .bind(req.api_proof_type)
                    .bind(&req.tee_kinds)
                    .bind(i64::from(req.max_attempts))
                    .bind(i64::from(req.abandon_cooldown_base_seconds))
                    .bind(i64::from(ClaimProofJob::MAX_ABANDON_COOLDOWN_SECONDS))
                    .bind(ABANDON_COOLDOWN_MAX_DOUBLINGS)
                    .fetch_optional(&self.pool)
                    .await?
            }
            ApiProofType::Compressed | ApiProofType::SnarkPlonk => {
                let zk_backends: Vec<String> = req
                    .zk_backends
                    .iter()
                    .copied()
                    .chain(req.zk_backends.is_empty().then_some(ZkBackend::Cluster))
                    .map(|backend| backend.as_str().to_owned())
                    .collect();
                sqlx::query(&sql)
                    .bind(&req.worker_id)
                    .bind(lock_id)
                    .bind(i64::from(req.lock_duration_seconds))
                    .bind(req.api_proof_type)
                    .bind(&req.zk_vms)
                    .bind(&zk_backends)
                    .bind(i64::from(req.max_attempts))
                    .bind(i64::from(req.abandon_cooldown_base_seconds))
                    .bind(i64::from(ClaimProofJob::MAX_ABANDON_COOLDOWN_SECONDS))
                    .bind(ABANDON_COOLDOWN_MAX_DOUBLINGS)
                    .fetch_optional(&self.pool)
                    .await?
            }
        };

        row.as_ref().map(row_to_proof_job).transpose()
    }

    async fn lock_proof_job_for_update(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        session_id: &str,
    ) -> Result<Option<(ProofJob, chrono::DateTime<Utc>)>> {
        let columns = PROOF_JOB_RETURNING_COLUMNS;
        let sql = format!(
            r#"
            SELECT {columns}, NOW() AS database_now
            FROM proof_requests
            WHERE COALESCE(session_id, id::text) = $1
            FOR UPDATE
            "#
        );

        let Some(row) = sqlx::query(&sql).bind(session_id).fetch_optional(&mut **tx).await? else {
            return Ok(None);
        };
        let job = row_to_proof_job(&row)?;
        let now: chrono::DateTime<Utc> = row.get("database_now");
        Ok(Some((job, now)))
    }

    /// Extend the lock for the currently owned worker proof job (`heartbeat`).
    ///
    /// The maximum claim age is chosen by the job's proof type: the TEE cap for TEE jobs,
    /// the ZK cap for every other job. A claim younger than that age renews to `NOW()`
    /// plus the lock duration. The first heartbeat after the claim reaches that age ends
    /// it instead: the lease is set to `claimed_at` plus the maximum age, which is already
    /// past, so the job is reclaimable at once. Renewing in full until then keeps the
    /// worker's heartbeat cadence steady; a worker that stops heartbeating still loses the
    /// job when its ordinary lease lapses.
    pub async fn heartbeat_proof_job(&self, req: HeartbeatProofJob) -> Result<HeartbeatOutcome> {
        let session_id = canonical_session_id(&req.session_id)
            .map_err(|e| sqlx::Error::InvalidArgument(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let Some((job, now)) = Self::lock_proof_job_for_update(&mut tx, &session_id).await? else {
            return Ok(HeartbeatOutcome::NotFound);
        };

        let max_claim_age_seconds = match job.api_proof_type {
            ApiProofType::Tee => req.max_tee_claim_age_seconds,
            ApiProofType::Compressed | ApiProofType::SnarkPlonk => req.max_zk_claim_age_seconds,
        };
        let max_claim_age = TimeDelta::seconds(i64::from(max_claim_age_seconds));

        match ClaimAuth::classify(
            JobLockState {
                status: job.job_status,
                lock_id: job.lock_id,
                worker_id: job.worker_id.as_deref(),
                lock_expires_at: job.lock_expires_at,
            },
            req.lock_id,
            &req.worker_id,
            now,
        ) {
            ClaimAuth::Authorized => {}
            ClaimAuth::Terminal => return Ok(HeartbeatOutcome::Terminal(job)),
            ClaimAuth::NotClaimed => return Ok(HeartbeatOutcome::NotClaimed(job)),
            ClaimAuth::StaleLock => return Ok(HeartbeatOutcome::StaleLock(job)),
            // A lease that ended at exactly `claimed_at` plus the maximum age ended at the age
            // bound: a heartbeat set it there, or the first lease was as long as the bound.
            // Any other lapsed lease was ended by a missed heartbeat.
            ClaimAuth::Expired => {
                let ended_by_age = job.claimed_at.zip(job.lock_expires_at).is_some_and(
                    |(claimed_at, expires_at)| expires_at == claimed_at + max_claim_age,
                );
                return Ok(if ended_by_age {
                    HeartbeatOutcome::ClaimAgeAlreadyExceeded(job)
                } else {
                    HeartbeatOutcome::Expired(job)
                });
            }
        }

        let columns = PROOF_JOB_RETURNING_COLUMNS;
        let claim_deadline = job.claimed_at.map(|claimed_at| claimed_at + max_claim_age);
        let within_claim_age = claim_deadline.is_none_or(|deadline| deadline > now);

        let row = if within_claim_age {
            let sql = format!(
                r#"
                UPDATE proof_requests
                SET last_heartbeat_at = NOW(),
                    lock_expires_at = NOW() + ($2)::double precision * INTERVAL '1 second'
                WHERE id = $1
                RETURNING {columns}
                "#
            );
            sqlx::query(&sql)
                .bind(job.id)
                .bind(i64::from(req.lock_duration_seconds))
                .fetch_one(&mut *tx)
                .await?
        } else {
            let sql = format!(
                r#"
                UPDATE proof_requests
                SET lock_expires_at = $2
                WHERE id = $1
                RETURNING {columns}
                "#
            );
            sqlx::query(&sql).bind(job.id).bind(claim_deadline).fetch_one(&mut *tx).await?
        };

        let updated = row_to_proof_job(&row)?;
        tx.commit().await?;

        Ok(if within_claim_age {
            HeartbeatOutcome::Updated(updated)
        } else {
            HeartbeatOutcome::ClaimAgeExceeded(updated)
        })
    }

    /// Abandon the currently owned proof job, requeueing it while attempts remain.
    ///
    /// A requeued job records the abandoning worker and time. Every other worker
    /// can claim it immediately, while the abandoning worker must wait out a
    /// cooldown that doubles with each attempt (see
    /// [`ClaimProofJob::abandon_cooldown_base_seconds`]), so a worker that keeps
    /// failing cannot burn the job's attempts ahead of healthy workers. Worker ids
    /// change on every process start, so this does not hold back a crash-looping
    /// worker. Once attempts are exhausted the job fails terminally.
    pub async fn abandon_proof_job(&self, req: AbandonProofJob) -> Result<AbandonProofOutcome> {
        let session_id = canonical_session_id(&req.session_id)
            .map_err(|e| sqlx::Error::InvalidArgument(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let Some((job, now)) = Self::lock_proof_job_for_update(&mut tx, &session_id).await? else {
            return Ok(AbandonProofOutcome::NotFound);
        };

        match ClaimAuth::classify(
            JobLockState {
                status: job.job_status,
                lock_id: job.lock_id,
                worker_id: job.worker_id.as_deref(),
                lock_expires_at: job.lock_expires_at,
            },
            req.lock_id,
            &req.worker_id,
            now,
        ) {
            ClaimAuth::Authorized => {}
            ClaimAuth::Terminal => return Ok(AbandonProofOutcome::Terminal(job)),
            ClaimAuth::NotClaimed => return Ok(AbandonProofOutcome::NotClaimed(job)),
            ClaimAuth::StaleLock => return Ok(AbandonProofOutcome::StaleLock(job)),
            ClaimAuth::Expired => return Ok(AbandonProofOutcome::Expired(job)),
        }

        let exhausted = job.attempt >= i32::try_from(req.max_attempts).unwrap_or(i32::MAX);
        if exhausted {
            sqlx::query(
                r#"
                UPDATE proof_sessions
                SET status = 'FAILED', error_message = $2, completed_at = NOW()
                WHERE proof_request_id = $1 AND status IN ('SUBMITTING', 'RUNNING')
                "#,
            )
            .bind(job.id)
            .bind(&req.error_message)
            .execute(&mut *tx)
            .await?;
        }

        let columns = PROOF_JOB_RETURNING_COLUMNS;
        let sql = format!(
            r#"
            UPDATE proof_requests
            SET job_status = $2,
                status = $3,
                error_message = $4,
                completed_at = CASE WHEN $2 = 'FAILED' THEN NOW() ELSE NULL END,
                worker_id = NULL,
                lock_id = NULL,
                lock_expires_at = NULL,
                claimed_at = NULL,
                last_heartbeat_at = NULL,
                last_failed_worker_id = $5,
                last_failed_at = NOW()
            WHERE id = $1
            RETURNING {columns}
            "#
        );
        let row = sqlx::query(&sql)
            .bind(job.id)
            .bind(if exhausted { "FAILED" } else { "PENDING" })
            .bind(if exhausted { ProofStatus::Failed } else { ProofStatus::Created })
            .bind(exhausted.then_some(req.error_message.as_str()))
            .bind(&req.worker_id)
            .fetch_one(&mut *tx)
            .await?;
        let job = row_to_proof_job(&row)?;
        tx.commit().await?;

        Ok(if exhausted {
            AbandonProofOutcome::Failed(job)
        } else {
            AbandonProofOutcome::Requeued(job)
        })
    }

    /// Complete the currently owned worker proof job (`submitProof`).
    pub async fn complete_claimed_proof_job(
        &self,
        req: CompleteClaimedProofJob,
    ) -> Result<SubmitProofOutcome> {
        let session_id = canonical_session_id(&req.session_id)
            .map_err(|e| sqlx::Error::InvalidArgument(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let Some((existing, now)) = Self::lock_proof_job_for_update(&mut tx, &session_id).await?
        else {
            return Ok(SubmitProofOutcome::NotFound);
        };

        // Idempotent retry by the owning worker/lock; a differing payload conflicts.
        if existing.job_status == ProofJobStatus::Succeeded
            && existing.lock_id == Some(req.lock_id)
            && existing.worker_id.as_deref() == Some(req.worker_id.as_str())
        {
            if let Err(reason) = existing.validate_submitted_result(&req.result) {
                return Ok(SubmitProofOutcome::ResultMismatch { job: existing, reason });
            }

            let result_payload =
                serde_json::to_value(&req.result).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;

            return Ok(if existing.result_payload.as_ref() == Some(&result_payload) {
                SubmitProofOutcome::AlreadyCompleted(existing)
            } else {
                SubmitProofOutcome::ResultConflict { job: existing }
            });
        }

        match ClaimAuth::classify(
            JobLockState {
                status: existing.job_status,
                lock_id: existing.lock_id,
                worker_id: existing.worker_id.as_deref(),
                lock_expires_at: existing.lock_expires_at,
            },
            req.lock_id,
            &req.worker_id,
            now,
        ) {
            ClaimAuth::Authorized => {}
            ClaimAuth::Terminal => return Ok(SubmitProofOutcome::Terminal(existing)),
            ClaimAuth::NotClaimed => return Ok(SubmitProofOutcome::NotClaimed(existing)),
            ClaimAuth::StaleLock => return Ok(SubmitProofOutcome::StaleLock(existing)),
            ClaimAuth::Expired => return Ok(SubmitProofOutcome::Expired(existing)),
        }

        if let Err(reason) = existing.validate_submitted_result(&req.result) {
            return Ok(SubmitProofOutcome::ResultMismatch { job: existing, reason });
        }

        let result_payload =
            serde_json::to_value(&req.result).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
        let tee_signer = match &req.result {
            ProtocolProofResult::Tee(tee) => Some(format!("{:#x}", tee.tee_signer)),
            _ => None,
        };

        let (stark_receipt, snark_receipt) = compatibility_receipts_for_result(&req.result);
        let submitted_lock_id = req.lock_id.to_string();

        sqlx::query(
            r#"
            UPDATE proof_sessions
            SET status = 'COMPLETED', completed_at = NOW()
            WHERE proof_request_id = $1 AND status IN ('SUBMITTING', 'RUNNING')
            "#,
        )
        .bind(existing.id)
        .execute(&mut *tx)
        .await?;

        let columns = PROOF_JOB_RETURNING_COLUMNS;
        let sql = format!(
            r#"
            UPDATE proof_requests
            SET job_status = 'SUCCEEDED',
                status = 'SUCCEEDED',
                result_payload = $3,
                submitted_by_worker_id = $2,
                submitted_lock_id = $4,
                stark_receipt = COALESCE($5, stark_receipt),
                snark_receipt = COALESCE($6, snark_receipt),
                tee_signer = $7,
                error_message = NULL,
                completed_at = NOW()
            WHERE id = $1
            RETURNING {columns}
            "#
        );

        let row = sqlx::query(&sql)
            .bind(existing.id)
            .bind(&req.worker_id)
            .bind(&result_payload)
            .bind(&submitted_lock_id)
            .bind(&stark_receipt)
            .bind(&snark_receipt)
            .bind(&tee_signer)
            .fetch_one(&mut *tx)
            .await?;

        let completed = row_to_proof_job(&row)?;
        tx.commit().await?;

        Ok(SubmitProofOutcome::Completed(completed))
    }

    /// Terminally fail expired worker jobs with `attempt >= max_attempts`.
    pub async fn fail_expired_proof_jobs(
        &self,
        req: FailExpiredProofJobs<'_>,
    ) -> Result<Vec<ProofJob>> {
        let mut tx = self.pool.begin().await?;
        let columns = PROOF_JOB_RETURNING_COLUMNS;
        let sql = format!(
            r#"
            UPDATE proof_requests
            SET job_status = 'FAILED',
                status = 'FAILED',
                error_message = $2,
                completed_at = NOW()
            WHERE id IN (
                SELECT id
                FROM proof_requests
                WHERE job_status = 'CLAIMED'
                  AND lock_expires_at <= NOW()
                  AND attempt >= $1
                ORDER BY lock_expires_at ASC, start_block_number ASC, created_at ASC, id ASC
                LIMIT $3
                FOR UPDATE SKIP LOCKED
            )
            RETURNING {columns}
            "#
        );

        let rows = sqlx::query(&sql)
            .bind(i64::from(req.max_attempts))
            .bind(req.error_message)
            .bind(i64::from(req.batch_size))
            .fetch_all(&mut *tx)
            .await?;

        let jobs: Vec<ProofJob> = rows.iter().map(row_to_proof_job).collect::<Result<_>>()?;
        if !jobs.is_empty() {
            let ids: Vec<Uuid> = jobs.iter().map(|job| job.id).collect();
            sqlx::query(
                r#"
                UPDATE proof_sessions
                SET status = 'FAILED',
                    error_message = COALESCE(error_message, $2),
                    completed_at = NOW()
                WHERE proof_request_id = ANY($1)
                  AND status IN ('SUBMITTING', 'RUNNING')
                "#,
            )
            .bind(&ids)
            .bind(req.error_message)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(jobs)
    }

    /// Delete a bounded batch of terminal proof requests older than `retention_seconds`.
    ///
    /// Uses `FOR UPDATE SKIP LOCKED` so concurrent workers and requesters are never
    /// blocked. Legacy `proof_request_outbox` rows are deleted first, and
    /// `proof_sessions` rows cascade via their foreign key.
    pub async fn prune_terminal_proof_requests(
        &self,
        req: PruneTerminalProofRequests,
    ) -> Result<u64> {
        if req.batch_size == 0 {
            return Ok(0);
        }

        let mut tx = self.pool.begin().await?;
        let ids = sqlx::query_scalar::<_, Uuid>(
            r#"
            SELECT id
            FROM proof_requests
            WHERE status IN ('SUCCEEDED', 'FAILED')
              AND job_status IN ('SUCCEEDED', 'FAILED')
              AND COALESCE(completed_at, updated_at)
                  < NOW() - ($1)::double precision * INTERVAL '1 second'
            ORDER BY COALESCE(completed_at, updated_at) ASC, id ASC
            LIMIT $2
            FOR UPDATE SKIP LOCKED
            "#,
        )
        .bind(i64::try_from(req.retention_seconds).unwrap_or(i64::MAX))
        .bind(i64::from(req.batch_size))
        .fetch_all(&mut *tx)
        .await?;

        if ids.is_empty() {
            return Ok(0);
        }

        sqlx::query("DELETE FROM proof_request_outbox WHERE proof_request_id = ANY($1)")
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
        let deleted = sqlx::query("DELETE FROM proof_requests WHERE id = ANY($1)")
            .bind(&ids)
            .execute(&mut *tx)
            .await?
            .rows_affected();

        tx.commit().await?;
        Ok(deleted)
    }

    /// Return per-proof-type counts and oldest queued age for active worker jobs.
    pub async fn get_worker_queue_stats(&self) -> Result<Vec<ProofTypeQueueStats>> {
        let rows = sqlx::query(
            r#"
            SELECT
                COALESCE(
                    api_proof_type,
                    CASE proof_type
                        WHEN 'op_succinct_sp1_cluster_snark_plonk' THEN 'snark_plonk'
                        ELSE 'compressed'
                    END
                ) AS api_proof_type,
                COUNT(*) FILTER (WHERE job_status = 'PENDING')::bigint AS pending_count,
                COUNT(*) FILTER (
                    WHERE job_status = 'CLAIMED' AND lock_expires_at > NOW()
                )::bigint AS active_claimed_count,
                COUNT(*) FILTER (
                    WHERE job_status = 'CLAIMED' AND lock_expires_at <= NOW()
                )::bigint AS expired_claimed_count,
                EXTRACT(
                    EPOCH FROM (NOW() - MIN(created_at) FILTER (WHERE job_status = 'PENDING'))
                )::double precision AS oldest_pending_age_seconds
            FROM proof_requests
            WHERE job_status IN ('PENDING', 'CLAIMED')
            GROUP BY 1
            "#,
        )
        .fetch_all(&self.pool)
        .await?;

        rows.iter()
            .map(|row| {
                let api_proof_type: ApiProofType = row.try_get("api_proof_type")?;
                let pending_count = row.try_get::<i64, _>("pending_count")?.max(0) as u64;
                let active_claimed_count =
                    row.try_get::<i64, _>("active_claimed_count")?.max(0) as u64;
                let expired_claimed_count =
                    row.try_get::<i64, _>("expired_claimed_count")?.max(0) as u64;
                let oldest_pending_age_seconds = row
                    .try_get::<Option<f64>, _>("oldest_pending_age_seconds")?
                    .map(|seconds| seconds.max(0.0));
                Ok(ProofTypeQueueStats {
                    api_proof_type,
                    pending_count,
                    active_claimed_count,
                    expired_claimed_count,
                    oldest_pending_age_seconds,
                })
            })
            .collect()
    }

    // ========== Proof Session Methods ==========

    /// Get all sessions for a proof request
    pub async fn get_sessions_for_request(
        &self,
        proof_request_id: Uuid,
    ) -> Result<Vec<ProofSession>> {
        let rows = sqlx::query(
            r#"
            SELECT id, proof_request_id, session_type, backend_session_id,
                   status, error_message, metadata, created_at, completed_at
            FROM proof_sessions
            WHERE proof_request_id = $1
            ORDER BY created_at ASC
            "#,
        )
        .bind(proof_request_id)
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(ProofSession::from_row).collect()
    }

    /// Get the active (`SUBMITTING` or `RUNNING`) backend session for a public
    /// proof `session_id` and `session_type`, so a worker can resume an in-flight
    /// backend job instead of starting a new one. Migration `009`'s partial unique
    /// index guarantees at most one active row per `(proof_request_id, session_type)`.
    pub async fn get_active_session(
        &self,
        session_id: &str,
        session_type: SessionType,
    ) -> Result<Option<ProofSession>> {
        let session_id = canonical_session_id(session_id)
            .map_err(|e| sqlx::Error::InvalidArgument(e.to_string()))?;

        let row = sqlx::query(
            r#"
            SELECT ps.id, ps.proof_request_id, ps.session_type, ps.backend_session_id,
                   ps.status, ps.error_message, ps.metadata, ps.created_at, ps.completed_at
            FROM proof_sessions ps
            JOIN proof_requests pr ON pr.id = ps.proof_request_id
            WHERE COALESCE(pr.session_id, pr.id::text) = $1
              AND ps.session_type = $2
              AND ps.status IN ('SUBMITTING', 'RUNNING')
            "#,
        )
        .bind(&session_id)
        .bind(session_type)
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref().map(ProofSession::from_row).transpose()
    }

    /// Get the resumable (`SUBMITTING`, `RUNNING`, or `COMPLETED`) backend session for a public
    /// proof `session_id` and `session_type`.
    ///
    /// Active rows take precedence over completed rows so an in-flight session is always resumed
    /// first; a completed `STARK` session lets a reclaimed multi-stage job skip straight to SNARK
    /// aggregation without re-polling a potentially purged STARK artifact.
    pub async fn get_resumable_session(
        &self,
        session_id: &str,
        session_type: SessionType,
    ) -> Result<Option<ProofSession>> {
        let session_id = canonical_session_id(session_id)
            .map_err(|e| sqlx::Error::InvalidArgument(e.to_string()))?;

        let row = sqlx::query(
            r#"
            SELECT ps.id, ps.proof_request_id, ps.session_type, ps.backend_session_id,
                   ps.status, ps.error_message, ps.metadata, ps.created_at, ps.completed_at
            FROM proof_sessions ps
            JOIN proof_requests pr ON pr.id = ps.proof_request_id
            WHERE COALESCE(pr.session_id, pr.id::text) = $1
              AND ps.session_type = $2
              AND ps.status IN ('SUBMITTING', 'RUNNING', 'COMPLETED')
            ORDER BY
                CASE WHEN ps.status IN ('SUBMITTING', 'RUNNING') THEN 0 ELSE 1 END,
                ps.id DESC
            LIMIT 1
            "#,
        )
        .bind(&session_id)
        .bind(session_type)
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref().map(ProofSession::from_row).transpose()
    }

    /// Record (insert or update) the backend session for a claimed worker job.
    ///
    /// Authorized via the worker fencing token like [`Self::heartbeat_proof_job`],
    /// then upserts the single active `(proof_request_id, session_type)` row
    /// guarded by migration `009`'s partial unique index, or transitions an active
    /// [`SessionType::Stark`] row to [`SessionStatus::Completed`].
    pub async fn record_worker_proof_session(
        &self,
        req: WorkerSessionUpsert,
    ) -> Result<RecordSessionOutcome> {
        if !req.allows_status() {
            return Ok(RecordSessionOutcome::TerminalSessionStatus);
        }

        let session_id = canonical_session_id(&req.session_id)
            .map_err(|e| sqlx::Error::InvalidArgument(e.to_string()))?;

        let mut tx = self.pool.begin().await?;

        let claim = sqlx::query(
            r#"
            SELECT id, job_status, lock_id, worker_id, lock_expires_at, error_message,
                   NOW() AS database_now
            FROM proof_requests
            WHERE COALESCE(session_id, id::text) = $1
            FOR UPDATE
            "#,
        )
        .bind(&session_id)
        .fetch_optional(&mut *tx)
        .await?;

        let Some(claim) = claim else {
            return Ok(RecordSessionOutcome::NotFound);
        };
        let cancelled =
            claim.get::<Option<&str>, _>("error_message") == Some(PROOF_REQUEST_CANCELLED_MESSAGE);

        let proof_request_id: Uuid = claim.get("id");
        let job_status: ProofJobStatus = claim.try_get("job_status")?;
        let lock_id: Option<Uuid> = claim.get("lock_id");
        let worker_id: Option<String> = claim.get("worker_id");
        let lock_expires_at: Option<chrono::DateTime<Utc>> = claim.get("lock_expires_at");
        let now: chrono::DateTime<Utc> = claim.get("database_now");

        match ClaimAuth::classify(
            JobLockState {
                status: job_status,
                lock_id,
                worker_id: worker_id.as_deref(),
                lock_expires_at,
            },
            req.lock_id,
            &req.worker_id,
            now,
        ) {
            ClaimAuth::Authorized => {}
            ClaimAuth::Terminal if cancelled => return Ok(RecordSessionOutcome::Cancelled),
            ClaimAuth::Terminal => return Ok(RecordSessionOutcome::Terminal),
            ClaimAuth::NotClaimed => return Ok(RecordSessionOutcome::NotClaimed),
            ClaimAuth::StaleLock => return Ok(RecordSessionOutcome::StaleLock),
            ClaimAuth::Expired => return Ok(RecordSessionOutcome::Expired),
        }

        let existing_backend_sessions = sqlx::query(
            r#"
            SELECT id, proof_request_id, session_type, backend_session_id,
                   status, error_message, metadata, created_at, completed_at
            FROM proof_sessions
            WHERE proof_request_id = $1
              AND session_type = $2
              AND backend_session_id = $3
            ORDER BY id DESC
            FOR UPDATE
            "#,
        )
        .bind(proof_request_id)
        .bind(req.session_type)
        .bind(&req.backend_session_id)
        .fetch_all(&mut *tx)
        .await?;

        for row in existing_backend_sessions {
            let session = ProofSession::from_row(&row)?;
            if session.status.is_terminal() {
                return Ok(RecordSessionOutcome::TerminalBackendSession(session));
            }
        }

        // The proof request row lock serializes worker writers, while this
        // session row lock prevents pollers from terminalizing the selected row
        // before the update below.
        let active_id: Option<i64> = sqlx::query(
            r#"
            SELECT id
            FROM proof_sessions
            WHERE proof_request_id = $1
              AND session_type = $2
              AND status IN ('SUBMITTING', 'RUNNING')
            FOR UPDATE
            "#,
        )
        .bind(proof_request_id)
        .bind(req.session_type)
        .fetch_optional(&mut *tx)
        .await?
        .map(|r| r.get("id"));

        let row = if let Some(active_id) = active_id {
            sqlx::query(
                r#"
                UPDATE proof_sessions
                SET backend_session_id = $1,
                    status = $2,
                    error_message = $4,
                    completed_at = CASE WHEN $2 = 'COMPLETED' THEN NOW() ELSE NULL END
                WHERE id = $3
                  AND status IN ('SUBMITTING', 'RUNNING')
                RETURNING id, proof_request_id, session_type, backend_session_id,
                          status, error_message, metadata, created_at, completed_at
                "#,
            )
            .bind(&req.backend_session_id)
            .bind(req.status)
            .bind(active_id)
            .bind(&req.error_message)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| {
                sqlx::Error::Protocol(
                    "active proof session status changed between SELECT FOR UPDATE and UPDATE"
                        .into(),
                )
            })?
        } else if req.status == SessionStatus::Completed {
            return Ok(RecordSessionOutcome::NoActiveSession);
        } else {
            sqlx::query(
                r#"
                INSERT INTO proof_sessions (
                    proof_request_id, session_type, backend_session_id, status, error_message,
                    metadata, completed_at
                )
                VALUES (
                    $1, $2, $3, $4, $5, NULL, NULL
                )
                RETURNING id, proof_request_id, session_type, backend_session_id,
                          status, error_message, metadata, created_at, completed_at
                "#,
            )
            .bind(proof_request_id)
            .bind(req.session_type)
            .bind(&req.backend_session_id)
            .bind(req.status)
            .bind(&req.error_message)
            .fetch_one(&mut *tx)
            .await?
        };

        let session = ProofSession::from_row(&row)?;
        tx.commit().await?;

        Ok(RecordSessionOutcome::Recorded(session))
    }

    /// List proof requests with offset-based pagination and return total count.
    ///
    /// An empty status filter returns all proof requests.
    pub async fn list_with_offset(
        &self,
        status_filter: &[ProofStatus],
        page: ProofRequestPage,
    ) -> Result<(Vec<ProofRequestListItem>, u64)> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;

        let (rows, count) = if status_filter.is_empty() {
            let rows = sqlx::query_as::<_, ProofRequestListItem>(
                r#"
                SELECT
                    id,
                    COALESCE(session_id, id::text) AS session_id,
                    COALESCE(
                        api_proof_type,
                        CASE proof_type
                            WHEN 'op_succinct_sp1_cluster_snark_plonk' THEN 'snark_plonk'
                            ELSE 'compressed'
                        END
                    ) AS api_proof_type,
                    CASE
                        WHEN zk_vm IS NOT NULL THEN zk_vm
                        WHEN COALESCE(
                            api_proof_type,
                            CASE proof_type
                                WHEN 'op_succinct_sp1_cluster_snark_plonk' THEN 'snark_plonk'
                                ELSE 'compressed'
                            END
                        ) IN ('compressed', 'snark_plonk') THEN 'sp1'
                        ELSE NULL
                    END AS zk_vm,
                    tee_kind,
                    start_block_number, number_of_blocks_to_prove, proof_type,
                    status, error_message,
                    created_at, updated_at, completed_at
                FROM proof_requests
                ORDER BY created_at DESC
                LIMIT $1 OFFSET $2
                "#,
            )
            .bind(page.limit())
            .bind(page.offset())
            .fetch_all(&mut *tx)
            .await?;

            let count = sqlx::query_as::<_, (i64,)>("SELECT COUNT(*) FROM proof_requests")
                .fetch_one(&mut *tx)
                .await?;

            (rows, count)
        } else {
            let rows = sqlx::query_as::<_, ProofRequestListItem>(
                r#"
                SELECT
                    id,
                    COALESCE(session_id, id::text) AS session_id,
                    COALESCE(
                        api_proof_type,
                        CASE proof_type
                            WHEN 'op_succinct_sp1_cluster_snark_plonk' THEN 'snark_plonk'
                            ELSE 'compressed'
                        END
                    ) AS api_proof_type,
                    CASE
                        WHEN zk_vm IS NOT NULL THEN zk_vm
                        WHEN COALESCE(
                            api_proof_type,
                            CASE proof_type
                                WHEN 'op_succinct_sp1_cluster_snark_plonk' THEN 'snark_plonk'
                                ELSE 'compressed'
                            END
                        ) IN ('compressed', 'snark_plonk') THEN 'sp1'
                        ELSE NULL
                    END AS zk_vm,
                    tee_kind,
                    start_block_number, number_of_blocks_to_prove, proof_type,
                    status, error_message,
                    created_at, updated_at, completed_at
                FROM proof_requests
                WHERE status::text = ANY($1::text[])
                ORDER BY created_at DESC
                LIMIT $2 OFFSET $3
                "#,
            )
            .bind(status_filter)
            .bind(page.limit())
            .bind(page.offset())
            .fetch_all(&mut *tx)
            .await?;

            let count = sqlx::query_as::<_, (i64,)>(
                "SELECT COUNT(*) FROM proof_requests WHERE status::text = ANY($1::text[])",
            )
            .bind(status_filter)
            .fetch_one(&mut *tx)
            .await?;

            (rows, count)
        };

        tx.commit().await?;
        Ok((rows, count.0.max(0) as u64))
    }
}

#[derive(Debug, Clone)]
struct PreparedProofRequest {
    id: Uuid,
    session_id: String,
    request_payload: serde_json::Value,
    api_proof_type: ApiProofType,
    zk_vm: Option<ZkVmKind>,
    tee_kind: Option<TeeKind>,
    zk_backend: Option<ZkBackend>,
    start_block_number: i64,
    number_of_blocks_to_prove: i64,
    sequence_window: Option<i64>,
    proof_type: Option<ProofType>,
    prover_address: Option<String>,
    l1_head: Option<String>,
}

impl TryFrom<CreateProofRequest> for PreparedProofRequest {
    type Error = CreateProofRequestValidationError;

    fn try_from(mut req: CreateProofRequest) -> std::result::Result<Self, Self::Error> {
        req.validate()?;

        let (id, session_id) = canonical_request_ids(&req.session_id)?;
        req.request_payload.session_id = session_id.clone();

        let start_block_number = i64::try_from(req.start_block_number).map_err(|_| {
            CreateProofRequestValidationError::ValueOutOfRange { field: "start_block_number" }
        })?;
        let number_of_blocks_to_prove =
            i64::try_from(req.number_of_blocks_to_prove).map_err(|_| {
                CreateProofRequestValidationError::ValueOutOfRange {
                    field: "number_of_blocks_to_prove",
                }
            })?;
        let sequence_window = req
            .sequence_window
            .map(|w| {
                i64::try_from(w).map_err(|_| CreateProofRequestValidationError::ValueOutOfRange {
                    field: "sequence_window",
                })
            })
            .transpose()?;
        validate_backend_proof_type(req.api_proof_type, req.proof_type)?;
        let request_payload = serde_json::to_value(&req.request_payload)
            .map_err(|_| CreateProofRequestValidationError::RequestPayloadSerialization)?;

        Ok(Self {
            id,
            session_id,
            request_payload,
            api_proof_type: req.api_proof_type,
            zk_vm: req.zk_vm,
            tee_kind: req.tee_kind,
            zk_backend: req.zk_backend,
            start_block_number,
            number_of_blocks_to_prove,
            sequence_window,
            proof_type: req.proof_type,
            prover_address: req.prover_address,
            l1_head: req.l1_head,
        })
    }
}

fn canonical_request_ids(
    session_id: &str,
) -> std::result::Result<(Uuid, String), CreateProofRequestValidationError> {
    if session_id.is_empty() {
        return Err(CreateProofRequestValidationError::EmptySessionId);
    }

    Uuid::parse_str(session_id)
        .map_or_else(|_| Ok((Uuid::new_v4(), session_id.to_owned())), |id| Ok((id, id.to_string())))
}

const fn validate_backend_proof_type(
    api_proof_type: ApiProofType,
    proof_type: Option<ProofType>,
) -> std::result::Result<(), CreateProofRequestValidationError> {
    match (api_proof_type, proof_type) {
        (ApiProofType::Compressed, Some(ProofType::OpSuccinctSp1ClusterCompressed))
        | (ApiProofType::SnarkPlonk, Some(ProofType::OpSuccinctSp1ClusterSnarkPlonk))
        | (ApiProofType::Tee, None) => Ok(()),
        (ApiProofType::Compressed | ApiProofType::SnarkPlonk, None) => {
            Err(CreateProofRequestValidationError::MissingBackendProofType { api_proof_type })
        }
        (ApiProofType::Tee, Some(_)) => {
            Err(CreateProofRequestValidationError::UnexpectedBackendProofType { api_proof_type })
        }
        (_, Some(proof_type)) => Err(CreateProofRequestValidationError::BackendProofTypeMismatch {
            api_proof_type,
            proof_type,
        }),
    }
}

fn compatibility_receipts_for_result(
    result: &ProtocolProofResult,
) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    match result {
        ProtocolProofResult::Compressed(proof) => (Some(proof.proof.to_vec()), None),
        ProtocolProofResult::SnarkPlonk(proof) => (None, Some(proof.proof.proof.to_vec())),
        ProtocolProofResult::Tee(_) => (None, None),
    }
}

// Legacy rows predate `api_proof_type`; valid legacy ZK rows always have `proof_type`.
// Treat `None` as compressed only to keep reads tolerant of inconsistent pre-migration data.
const fn api_proof_type_for_backend(proof_type: Option<ProofType>) -> ApiProofType {
    match proof_type {
        Some(ProofType::OpSuccinctSp1ClusterCompressed) | None => ApiProofType::Compressed,
        Some(ProofType::OpSuccinctSp1ClusterSnarkPlonk) => ApiProofType::SnarkPlonk,
    }
}

const fn fallback_zk_vm_for_request(api_proof_type: ApiProofType) -> Option<ZkVmKind> {
    match api_proof_type {
        ApiProofType::Compressed | ApiProofType::SnarkPlonk => Some(ZkVmKind::Sp1),
        ApiProofType::Tee => None,
    }
}

fn ensure_protocol_session_id(value: &mut serde_json::Value, session_id: &str) {
    if let serde_json::Value::Object(map) = value
        && map.get("session_id").is_none_or(|value| value.is_null())
    {
        map.insert("session_id".to_owned(), serde_json::Value::String(session_id.to_owned()));
    }
}

/// Helper function to convert a database row to `ProofRequest`
fn row_to_proof_request(row: &sqlx::postgres::PgRow) -> Result<ProofRequest> {
    let id = row.get("id");
    let session_id = row.get::<String, _>("session_id");
    let start_block_number = row.get("start_block_number");
    let number_of_blocks_to_prove = row.get("number_of_blocks_to_prove");
    let sequence_window = row.get("sequence_window");
    let prover_address = row.get::<Option<String>, _>("prover_address");
    let l1_head = row.get::<Option<String>, _>("l1_head");

    let status: ProofStatus = row.try_get("status")?;
    let proof_type: Option<ProofType> = row.try_get("proof_type")?;
    let api_proof_type = row
        .try_get::<Option<ApiProofType>, _>("api_proof_type")?
        .unwrap_or_else(|| api_proof_type_for_backend(proof_type));
    let zk_vm = row
        .try_get::<Option<ZkVmKind>, _>("zk_vm")?
        .or_else(|| fallback_zk_vm_for_request(api_proof_type));
    let tee_kind: Option<TeeKind> = row.try_get("tee_kind")?;
    let mut request_payload =
        row.get::<Option<serde_json::Value>, _>("request_payload").ok_or_else(|| {
            sqlx::Error::Protocol(format!("proof request {session_id} has no request_payload"))
        })?;
    ensure_protocol_session_id(&mut request_payload, &session_id);

    Ok(ProofRequest {
        id,
        session_id,
        request_payload,
        api_proof_type,
        zk_vm,
        tee_kind,
        start_block_number,
        number_of_blocks_to_prove,
        sequence_window,
        proof_type,
        stark_receipt: row.get("stark_receipt"),
        snark_receipt: row.get("snark_receipt"),
        result_payload: row.get("result_payload"),
        submitted_by_worker_id: row.get("submitted_by_worker_id"),
        submitted_lock_id: row.get("submitted_lock_id"),
        status,
        error_message: row.get("error_message"),
        prover_address,
        l1_head,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        completed_at: row.get("completed_at"),
        retry_count: row.get("retry_count"),
    })
}

/// Columns returned by the claim query.
const PROOF_JOB_RETURNING_COLUMNS: &str = "id, COALESCE(session_id, id::text) AS session_id, \
     request_payload, api_proof_type, zk_vm, tee_kind, zk_backend, \
     start_block_number, number_of_blocks_to_prove, sequence_window, proof_type, \
     stark_receipt, snark_receipt, result_payload, \
     submitted_by_worker_id, submitted_lock_id, status, error_message, \
     prover_address, l1_head, \
     created_at, updated_at, completed_at, retry_count, \
     job_status, worker_id, lock_id, lock_expires_at, claimed_at, attempt, last_heartbeat_at";

/// Exponent cap for the abandon cooldown doubling in [`claim_query`].
///
/// `2^30` seconds exceeds any cooldown cap, so clamping the exponent never changes
/// the result; it only keeps `power()` far from floating-point overflow when
/// `attempt` is large.
const ABANDON_COOLDOWN_MAX_DOUBLINGS: i32 = 30;

/// Build the atomic claim query for a proof type.
///
/// Both variants skip a job for the worker that last abandoned it until
/// `last_failed_at + LEAST(cap, base * 2^(attempt - 1))` has passed. The check
/// is written so jobs that were never abandoned (`NULL` columns) stay claimable
/// by every worker, and it applies to `PENDING` and expired-lease jobs alike.
///
/// Capability columns (`tee_kind` for TEE, `zk_vm`/`zk_backend` for ZK) are
/// hardcoded as literals in each variant rather than interpolated from a value,
/// so no caller-derived string can ever reach the SQL as a column name. The only
/// interpolated token is the fixed [`PROOF_JOB_RETURNING_COLUMNS`] constant.
fn claim_query(api_proof_type: ApiProofType) -> String {
    let columns = PROOF_JOB_RETURNING_COLUMNS;
    match api_proof_type {
        ApiProofType::Tee => format!(
            r#"
            UPDATE proof_requests
            SET job_status = 'CLAIMED',
                status = 'RUNNING',
                worker_id = $1,
                lock_id = $2,
                attempt = attempt + 1,
                claimed_at = NOW(),
                last_heartbeat_at = NOW(),
                lock_expires_at = NOW() + ($3)::double precision * INTERVAL '1 second'
            WHERE id = (
                SELECT id FROM proof_requests
                WHERE api_proof_type = $4
                  AND tee_kind = ANY($5::text[])
                  AND (
                      job_status = 'PENDING'
                      OR (job_status = 'CLAIMED' AND lock_expires_at <= NOW() AND attempt < $6)
                  )
                  AND (
                      last_failed_worker_id IS DISTINCT FROM $1
                      OR last_failed_at IS NULL
                      OR last_failed_at <= NOW() - LEAST(
                          ($8)::double precision,
                          ($7)::double precision
                              * power(2::double precision, LEAST(GREATEST(attempt - 1, 0), $9))
                      ) * INTERVAL '1 second'
                  )
                ORDER BY start_block_number ASC, created_at ASC, id ASC
                FOR UPDATE SKIP LOCKED
                LIMIT 1
            )
            RETURNING {columns}
            "#,
        ),
        ApiProofType::Compressed | ApiProofType::SnarkPlonk => format!(
            r#"
            UPDATE proof_requests
            SET job_status = 'CLAIMED',
                status = 'RUNNING',
                worker_id = $1,
                lock_id = $2,
                attempt = attempt + 1,
                claimed_at = NOW(),
                last_heartbeat_at = NOW(),
                lock_expires_at = NOW() + ($3)::double precision * INTERVAL '1 second'
            WHERE id = (
                SELECT id FROM proof_requests
                WHERE api_proof_type = $4
                  AND zk_vm = ANY($5::text[])
                  AND COALESCE(zk_backend, 'cluster') = ANY($6::text[])
                  AND (
                      job_status = 'PENDING'
                      OR (job_status = 'CLAIMED' AND lock_expires_at <= NOW() AND attempt < $7)
                  )
                  AND (
                      last_failed_worker_id IS DISTINCT FROM $1
                      OR last_failed_at IS NULL
                      OR last_failed_at <= NOW() - LEAST(
                          ($9)::double precision,
                          ($8)::double precision
                              * power(2::double precision, LEAST(GREATEST(attempt - 1, 0), $10))
                      ) * INTERVAL '1 second'
                  )
                ORDER BY start_block_number ASC, created_at ASC, id ASC
                FOR UPDATE SKIP LOCKED
                LIMIT 1
            )
            RETURNING {columns}
            "#,
        ),
    }
}

/// Convert a database row into a [`ProofJob`], reusing [`row_to_proof_request`]
/// for the requester fields (including protocol payload synthesis for legacy rows).
fn row_to_proof_job(row: &sqlx::postgres::PgRow) -> Result<ProofJob> {
    let base = row_to_proof_request(row)?;

    let job_status: ProofJobStatus = row.try_get("job_status")?;

    Ok(ProofJob {
        id: base.id,
        session_id: base.session_id,
        request_payload: base.request_payload,
        api_proof_type: base.api_proof_type,
        zk_vm: base.zk_vm,
        tee_kind: base.tee_kind,
        job_status,
        attempt: row.get("attempt"),
        worker_id: row.get("worker_id"),
        lock_id: row.get("lock_id"),
        lock_expires_at: row.get("lock_expires_at"),
        claimed_at: row.get("claimed_at"),
        last_heartbeat_at: row.get("last_heartbeat_at"),
        error_message: base.error_message,
        result_payload: base.result_payload,
        created_at: base.created_at,
        updated_at: base.updated_at,
        completed_at: base.completed_at,
    })
}

/// Incoming fields compared to a locked `proof_requests` row for idempotency checks.
#[derive(Debug, Clone)]
struct CreateRequestParams<'a> {
    request_payload: &'a serde_json::Value,
    api_proof_type: &'a str,
    zk_vm: Option<&'a str>,
    tee_kind: Option<&'a str>,
    zk_backend: Option<&'a str>,
    start_block_number: i64,
    number_of_blocks_to_prove: i64,
    sequence_window: Option<i64>,
    proof_type: Option<&'a str>,
    prover_address: Option<&'a str>,
    l1_head: Option<&'a str>,
}

impl CreateRequestParams<'_> {
    /// First field name that disagrees with `row`, or `None`. Stable for [`CreateProofRequestError::IdCollision`].
    fn first_mismatch(&self, row: &sqlx::postgres::PgRow) -> Option<&'static str> {
        self.first_mismatch_with(row, RequestMismatchMode::Strict)
    }

    /// First non-L1-head field name that disagrees with `row`, or `None`.
    fn first_mismatch_allowing_l1_head_replacement(
        &self,
        row: &sqlx::postgres::PgRow,
    ) -> Option<&'static str> {
        self.first_mismatch_with(row, RequestMismatchMode::AllowL1HeadReplacement)
    }

    fn first_mismatch_with(
        &self,
        row: &sqlx::postgres::PgRow,
        mode: RequestMismatchMode,
    ) -> Option<&'static str> {
        if row.get::<i64, _>("start_block_number") != self.start_block_number {
            return Some("start_block_number");
        }
        if row.get::<i64, _>("number_of_blocks_to_prove") != self.number_of_blocks_to_prove {
            return Some("number_of_blocks_to_prove");
        }
        if row.get::<Option<i64>, _>("sequence_window") != self.sequence_window {
            return Some("sequence_window");
        }
        if row.get::<Option<&str>, _>("proof_type") != self.proof_type {
            return Some("proof_type");
        }
        if row.get::<Option<&str>, _>("prover_address") != self.prover_address {
            return Some("prover_address");
        }
        if mode == RequestMismatchMode::Strict
            && row.get::<Option<&str>, _>("l1_head") != self.l1_head
        {
            return Some("l1_head");
        }
        if let Some(api_proof_type) = row.get::<Option<&str>, _>("api_proof_type")
            && api_proof_type != self.api_proof_type
        {
            return Some("api_proof_type");
        }
        if let Some(zk_vm) = row.get::<Option<&str>, _>("zk_vm")
            && Some(zk_vm) != self.zk_vm
        {
            return Some("zk_vm");
        }
        if let Some(tee_kind) = row.get::<Option<&str>, _>("tee_kind")
            && Some(tee_kind) != self.tee_kind
        {
            return Some("tee_kind");
        }
        let stored_zk_backend = row.get::<Option<&str>, _>("zk_backend").or_else(|| {
            matches!(self.api_proof_type, "compressed" | "snark_plonk").then_some("cluster")
        });
        if stored_zk_backend != self.zk_backend {
            return Some("zk_backend");
        }
        if let Some(request_payload) = row.get::<Option<serde_json::Value>, _>("request_payload")
            && !request_payload_matches(&request_payload, self.request_payload, mode)
        {
            return Some("request_payload");
        }
        None
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum RequestMismatchMode {
    Strict,
    AllowL1HeadReplacement,
}

fn request_payload_matches(
    existing: &serde_json::Value,
    incoming: &serde_json::Value,
    mode: RequestMismatchMode,
) -> bool {
    if existing == incoming {
        return true;
    }
    comparable_request_payload(existing, mode) == comparable_request_payload(incoming, mode)
}

fn comparable_request_payload(
    value: &serde_json::Value,
    mode: RequestMismatchMode,
) -> serde_json::Value {
    let mut value = value.clone();
    let zk_backend_path =
        match value.pointer("/request/proof_type").and_then(serde_json::Value::as_str) {
            Some("compressed") => Some("/request/payload"),
            Some("snark_plonk") => Some("/request/payload/proof"),
            _ => None,
        };
    if let Some(map) = zk_backend_path.and_then(|path| value.pointer_mut(path)?.as_object_mut()) {
        map.entry("zk_backend").or_insert_with(|| serde_json::Value::String("cluster".to_owned()));
    }
    if mode == RequestMismatchMode::AllowL1HeadReplacement {
        remove_l1_head_fields(&mut value);
    }
    value
}

fn remove_l1_head_fields(value: &mut serde_json::Value) {
    if let Some(map) =
        value.pointer_mut("/request/payload").and_then(serde_json::Value::as_object_mut)
    {
        map.remove("l1_head");
    }
    if let Some(map) =
        value.pointer_mut("/request/payload/proof").and_then(serde_json::Value::as_object_mut)
    {
        map.remove("l1_head");
        map.remove("l1_head_number");
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use base_proof_primitives::ProofRequest as PrimitiveProofRequest;
    use base_prover_service_protocol::{
        ProofRequest as ProtocolProofRequest, ProofRequestKind, TeeKind as ProtocolTeeKind,
        TeeProofRequest, ZkBackend, ZkProofRequest, ZkVm,
    };

    use super::*;

    #[test]
    fn prepared_request_uses_uuid_session_id_and_builds_protocol_payload() {
        let session_id = Uuid::new_v4();
        let create = CreateProofRequest::new(ProtocolProofRequest {
            session_id: session_id.to_string(),
            request: ProofRequestKind::Compressed(ZkProofRequest {
                start_block_number: 100,
                number_of_blocks_to_prove: 5,
                sequence_window: Some(50),
                l1_head: None,
                schedule_l2_block_number: None,
                intermediate_block_interval: NonZeroU64::new(5).unwrap(),
                zk_vm: ZkVm::Sp1,
                zk_backend: ZkBackend::Cluster,
            }),
        })
        .expect("request should validate");
        let prepared = PreparedProofRequest::try_from(create).expect("request should prepare");

        assert_eq!(prepared.id, session_id);
        assert_eq!(prepared.api_proof_type, ApiProofType::Compressed);
        assert_eq!(prepared.zk_vm, Some(ZkVmKind::Sp1));
        assert!(prepared.tee_kind.is_none());

        let protocol_request: ProtocolProofRequest =
            serde_json::from_value(prepared.request_payload).expect("payload should deserialize");
        let session_id = session_id.to_string();
        assert_eq!(protocol_request.session_id, session_id);
        let ProofRequestKind::Compressed(zk_request) = protocol_request.request else {
            panic!("expected compressed protocol request");
        };
        assert_eq!(zk_request.start_block_number, 100);
        assert_eq!(zk_request.number_of_blocks_to_prove, 5);
        assert_eq!(zk_request.sequence_window, Some(50));
        assert_eq!(zk_request.zk_vm, ZkVm::Sp1);
    }

    #[test]
    fn prepared_request_omits_absent_optional_protocol_payload_fields() {
        let create = CreateProofRequest::new(ProtocolProofRequest {
            session_id: Uuid::new_v4().to_string(),
            request: ProofRequestKind::Compressed(ZkProofRequest {
                start_block_number: 100,
                number_of_blocks_to_prove: 5,
                sequence_window: None,
                l1_head: None,
                schedule_l2_block_number: None,
                intermediate_block_interval: NonZeroU64::new(5).unwrap(),
                zk_vm: ZkVm::Sp1,
                zk_backend: ZkBackend::Cluster,
            }),
        })
        .expect("request should validate");
        let prepared = PreparedProofRequest::try_from(create).expect("request should prepare");

        let payload = prepared
            .request_payload
            .pointer("/request/payload")
            .and_then(serde_json::Value::as_object)
            .expect("compressed payload should be an object");

        assert!(!payload.contains_key("sequence_window"));
        assert!(!payload.contains_key("l1_head"));
        assert!(!payload.contains_key("schedule_l2_block_number"));
    }

    #[test]
    fn tee_request_does_not_fallback_to_zk_vm() {
        let zk_vm = fallback_zk_vm_for_request(ApiProofType::Tee);

        assert!(zk_vm.is_none());
    }

    #[test]
    fn prepared_request_represents_tee_protocol_request() {
        let create = CreateProofRequest::new(tee_protocol_request("tee-session"))
            .expect("TEE request should validate");

        let prepared = PreparedProofRequest::try_from(create).expect("TEE request should prepare");

        assert_eq!(prepared.session_id, "tee-session");
        assert_eq!(prepared.api_proof_type, ApiProofType::Tee);
        assert!(prepared.zk_vm.is_none());
        assert_eq!(prepared.tee_kind, Some(TeeKind::AwsNitro));
        assert!(prepared.proof_type.is_none());

        let protocol_request: ProtocolProofRequest =
            serde_json::from_value(prepared.request_payload).expect("payload should deserialize");
        assert_eq!(protocol_request.session_id, "tee-session");
        assert!(matches!(protocol_request.request, ProofRequestKind::Tee(_)));
    }

    #[test]
    fn failed_requeue_payload_match_allows_only_l1_head_fields() {
        let mut old = tee_protocol_request("tee-session");
        let mut new_l1_head = tee_protocol_request("tee-session");
        let mut new_proposer = tee_protocol_request("tee-session");

        let ProofRequestKind::Tee(request) = &mut old.request else {
            panic!("expected TEE request");
        };
        request.proof.l1_head =
            "0x0101010101010101010101010101010101010101010101010101010101010101".parse().unwrap();
        request.proof.l1_head_number = 1;

        let ProofRequestKind::Tee(request) = &mut new_l1_head.request else {
            panic!("expected TEE request");
        };
        request.proof.l1_head =
            "0x0202020202020202020202020202020202020202020202020202020202020202".parse().unwrap();
        request.proof.l1_head_number = 2;

        let ProofRequestKind::Tee(request) = &mut new_proposer.request else {
            panic!("expected TEE request");
        };
        request.proof.proposer = "0x0303030303030303030303030303030303030303".parse().unwrap();

        let old = prepared_payload(old);
        let new_l1_head = prepared_payload(new_l1_head);
        let new_proposer = prepared_payload(new_proposer);
        let mut old_unrelated_l1_head = old.clone();
        let mut new_unrelated_l1_head = new_l1_head.clone();

        old_unrelated_l1_head["request"]["payload"]["metadata"] =
            serde_json::json!({ "l1_head": "old" });
        new_unrelated_l1_head["request"]["payload"]["metadata"] =
            serde_json::json!({ "l1_head": "new" });

        assert!(request_payload_matches(
            &old,
            &new_l1_head,
            RequestMismatchMode::AllowL1HeadReplacement,
        ));
        assert!(!request_payload_matches(&old, &new_l1_head, RequestMismatchMode::Strict,));
        assert!(!request_payload_matches(
            &old,
            &new_proposer,
            RequestMismatchMode::AllowL1HeadReplacement,
        ));
        assert!(!request_payload_matches(
            &old_unrelated_l1_head,
            &new_unrelated_l1_head,
            RequestMismatchMode::AllowL1HeadReplacement,
        ));
    }

    #[test]
    fn legacy_zk_payload_defaults_to_cluster_for_idempotency() {
        let payloads = [
            (
                serde_json::json!({
                    "request": {
                        "proof_type": "compressed",
                        "payload": {"start_block_number": 1}
                    }
                }),
                serde_json::json!({
                    "request": {
                        "proof_type": "compressed",
                        "payload": {"start_block_number": 1, "zk_backend": "cluster"}
                    }
                }),
            ),
            (
                serde_json::json!({
                    "request": {
                        "proof_type": "snark_plonk",
                        "payload": {"proof": {"start_block_number": 1}}
                    }
                }),
                serde_json::json!({
                    "request": {
                        "proof_type": "snark_plonk",
                        "payload": {
                            "proof": {"start_block_number": 1, "zk_backend": "cluster"}
                        }
                    }
                }),
            ),
        ];

        for (legacy, current) in payloads {
            assert!(request_payload_matches(&legacy, &current, RequestMismatchMode::Strict));
        }
    }

    fn tee_protocol_request(session_id: &str) -> ProtocolProofRequest {
        ProtocolProofRequest {
            session_id: session_id.to_owned(),
            request: ProofRequestKind::Tee(TeeProofRequest {
                proof: PrimitiveProofRequest::for_tests(600, 30),
                tee_kind: ProtocolTeeKind::AwsNitro,
            }),
        }
    }

    fn prepared_payload(request: ProtocolProofRequest) -> serde_json::Value {
        let create = CreateProofRequest::new(request).expect("request should validate");
        PreparedProofRequest::try_from(create).expect("request should prepare").request_payload
    }

    #[test]
    fn prepared_request_rejects_unsupported_protocol_combination() {
        let mut create = CreateProofRequest::new(tee_protocol_request("bad-tee-session"))
            .expect("TEE request should validate");
        create.zk_vm = Some(ZkVmKind::Sp1);

        let err =
            PreparedProofRequest::try_from(create).expect_err("invalid TEE request should fail");

        assert_eq!(err, CreateProofRequestValidationError::FieldMismatch { field: "zk_vm" });
    }

    #[test]
    fn prepared_request_rejects_database_range_overflow() {
        let create = CreateProofRequest::new(ProtocolProofRequest {
            session_id: Uuid::new_v4().to_string(),
            request: ProofRequestKind::Compressed(ZkProofRequest {
                start_block_number: (i64::MAX as u64) + 1,
                number_of_blocks_to_prove: 5,
                sequence_window: None,
                l1_head: None,
                schedule_l2_block_number: None,
                intermediate_block_interval: NonZeroU64::new(5).unwrap(),
                zk_vm: ZkVm::Sp1,
                zk_backend: ZkBackend::Cluster,
            }),
        })
        .expect("request should validate");

        let err = PreparedProofRequest::try_from(create)
            .expect_err("out-of-range request should fail preparation");

        assert_eq!(
            err,
            CreateProofRequestValidationError::ValueOutOfRange { field: "start_block_number" }
        );
    }
}
