use base_prover_service_db::{
    ProofRequest, ProofStatus as DbProofStatus, SessionStatus as DbSessionStatus,
    canonical_session_id,
};
use base_prover_service_protocol::{
    ExecutionStats, GetProofRequest, GetProofResponse, PROOF_REQUEST_NOT_FOUND_MESSAGE,
    ProofResult, ProofStatus, ZkProofResult, ZkVm,
};
use jsonrpsee::core::RpcResult;
use tracing::{error, info};
use uuid::Uuid;

use crate::{
    OP_SUCCINCT_DRY_RUN_METADATA_KEY, OP_SUCCINCT_EXECUTION_STATS_METADATA_KEY,
    server::{ProverServiceServer, internal, invalid_argument, not_found, record_rpc_result},
};

fn execution_stats_from_metadata(metadata: &serde_json::Value) -> Option<ExecutionStats> {
    metadata
        .get(OP_SUCCINCT_DRY_RUN_METADATA_KEY)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or_default()
        .then_some(())?;
    serde_json::from_value(metadata.get(OP_SUCCINCT_EXECUTION_STATS_METADATA_KEY)?.clone()).ok()
}

const fn should_use_dry_run_result(proof_req: &ProofRequest) -> bool {
    proof_req.result_payload.is_none()
        && proof_req.stark_receipt.is_none()
        && proof_req.snark_receipt.is_none()
}

fn generation_from_db(generation: i64) -> RpcResult<u64> {
    u64::try_from(generation)
        .map_err(|_| internal(format!("Invalid negative proof request generation: {generation}")))
}

impl ProverServiceServer {
    /// Returns current proof status and proof bytes for the public `session_id`.
    pub async fn get_proof_impl(&self, request: GetProofRequest) -> RpcResult<GetProofResponse> {
        let start = std::time::Instant::now();
        let result = self.get_proof_inner(request).await;
        record_rpc_result("GetProof", start, &result);

        result
    }

    async fn dry_run_execution_stats_for_request(
        &self,
        proof_request_id: Uuid,
    ) -> RpcResult<Option<ExecutionStats>> {
        let sessions = self
            .repo
            .get_sessions_for_request(proof_request_id)
            .await
            .map_err(|e| internal(format!("Database error: {e}")))?;

        Ok(sessions
            .iter()
            .filter(|session| session.status == DbSessionStatus::Completed)
            .filter_map(|session| session.metadata.as_ref())
            .find_map(execution_stats_from_metadata))
    }

    async fn succeeded_result(&self, proof_req: ProofRequest) -> RpcResult<Option<ProofResult>> {
        if should_use_dry_run_result(&proof_req)
            && let Some(execution_stats) =
                self.dry_run_execution_stats_for_request(proof_req.id).await?
        {
            return Ok(Some(ProofResult::Compressed(ZkProofResult {
                zk_vm: ZkVm::Sp1,
                proof: Vec::new().into(),
                execution_stats: Some(execution_stats),
            })));
        }

        let result = proof_req
            .stored_proof_result()
            .map_err(|e| internal(e.to_string()))?
            .ok_or_else(|| not_found("proof result not available"))?;

        Ok(Some(result))
    }

    async fn get_proof_inner(&self, request: GetProofRequest) -> RpcResult<GetProofResponse> {
        let session_id = canonical_session_id(&request.session_id)
            .map_err(|e| invalid_argument(format!("{e}")))?;
        let proof_req = self
            .repo
            .get_by_session_id(&session_id)
            .await
            .map_err(|e| internal(format!("Database error: {e}")))?
            .ok_or_else(|| not_found(PROOF_REQUEST_NOT_FOUND_MESSAGE))?;
        let proof_request_id = proof_req.id;
        info!(
            proof_request_id = %proof_request_id,
            session_id = %proof_req.session_id,
            "Getting proof status"
        );

        let generation = generation_from_db(proof_req.generation).inspect_err(|_| {
            error!(
                proof_request_id = %proof_request_id,
                session_id = %proof_req.session_id,
                generation = proof_req.generation,
                "Invalid negative proof request generation in database"
            );
        })?;
        let (status, result, error_message) = match proof_req.status {
            DbProofStatus::Created | DbProofStatus::Pending => (ProofStatus::Queued, None, None),
            DbProofStatus::Running => (ProofStatus::Running, None, None),
            DbProofStatus::Succeeded => {
                (ProofStatus::Succeeded, self.succeeded_result(proof_req).await?, None)
            }
            DbProofStatus::Failed => (ProofStatus::Failed, None, proof_req.error_message),
        };

        Ok(GetProofResponse { status, error_message, result, generation: Some(generation) })
    }
}

#[cfg(test)]
mod tests {
    use base_prover_service_db::{ApiProofType, ProofRequest, ProofType, ZkVmKind};
    use chrono::Utc;
    use jsonrpsee::types::error::INTERNAL_ERROR_CODE;
    use uuid::Uuid;

    use super::*;

    fn metadata_with_execution_stats(stats: serde_json::Value) -> serde_json::Value {
        let mut metadata = serde_json::Map::new();
        metadata
            .insert(OP_SUCCINCT_DRY_RUN_METADATA_KEY.to_string(), serde_json::Value::Bool(true));
        metadata.insert(OP_SUCCINCT_EXECUTION_STATS_METADATA_KEY.to_string(), stats);
        serde_json::Value::Object(metadata)
    }

    fn make_proof_request(
        proof_type: ProofType,
        stark_receipt: Option<Vec<u8>>,
        snark_receipt: Option<Vec<u8>>,
    ) -> ProofRequest {
        let now = Utc::now();
        let id = Uuid::new_v4();
        ProofRequest {
            id,
            session_id: id.to_string(),
            request_payload: serde_json::json!({}),
            api_proof_type: match proof_type {
                ProofType::OpSuccinctSp1ClusterCompressed => ApiProofType::Compressed,
                ProofType::OpSuccinctSp1ClusterSnarkPlonk => ApiProofType::SnarkPlonk,
            },
            zk_vm: Some(ZkVmKind::Sp1),
            tee_kind: None,
            start_block_number: 1,
            number_of_blocks_to_prove: 1,
            sequence_window: None,
            proof_type: Some(proof_type),
            stark_receipt,
            snark_receipt,
            result_payload: None,
            submitted_by_worker_id: None,
            submitted_lock_id: None,
            status: DbProofStatus::Succeeded,
            error_message: None,
            prover_address: None,
            l1_head: None,
            created_at: now,
            updated_at: now,
            completed_at: Some(now),
            retry_count: 0,
            generation: 1,
        }
    }

    #[test]
    fn dry_run_execution_stats_from_metadata_deserializes_integer_stats() {
        let metadata = metadata_with_execution_stats(serde_json::json!({
            "total_instruction_cycles": 100,
            "total_sp1_gas": 200,
            "cycle_tracker": {
                "range": 42
            },
            "witness_generation_ms": 12,
            "execution_ms": 34
        }));

        let stats = execution_stats_from_metadata(&metadata).expect("execution stats");

        assert_eq!(stats.total_instruction_cycles, 100);
        assert_eq!(stats.total_sp1_gas, 200);
        assert_eq!(stats.cycle_tracker.get("range"), Some(&42));
        assert_eq!(stats.witness_generation_ms, 12);
        assert_eq!(stats.execution_ms, 34);
    }

    #[test]
    fn dry_run_execution_stats_from_metadata_rejects_fractional_milliseconds() {
        let metadata = metadata_with_execution_stats(serde_json::json!({
            "total_instruction_cycles": 100,
            "total_sp1_gas": 200,
            "cycle_tracker": {
                "range": 42
            },
            "witness_generation_ms": 12.5,
            "execution_ms": 34.9
        }));

        assert!(execution_stats_from_metadata(&metadata).is_none());
    }

    #[test]
    fn dry_run_execution_stats_from_metadata_requires_marker_and_valid_stats() {
        assert!(execution_stats_from_metadata(&serde_json::json!({ "dry_run": true })).is_none());

        let metadata = metadata_with_execution_stats(serde_json::json!({
            "total_instruction_cycles": "100",
            "total_sp1_gas": 200,
            "cycle_tracker": {},
            "witness_generation_ms": 12,
            "execution_ms": 34
        }));

        assert!(execution_stats_from_metadata(&metadata).is_none());
    }

    #[test]
    fn dry_run_result_is_not_used_when_result_payload_exists() {
        let stored_result = ProofResult::Compressed(ZkProofResult {
            zk_vm: ZkVm::Sp1,
            proof: vec![0xAA, 0xBB].into(),
            execution_stats: None,
        });
        let mut req = make_proof_request(ProofType::OpSuccinctSp1ClusterCompressed, None, None);
        req.result_payload =
            Some(serde_json::to_value(&stored_result).expect("proof result should serialize"));

        assert!(!should_use_dry_run_result(&req));
    }

    #[test]
    fn canonical_session_id_lowercases_uuid_values() {
        let id = Uuid::new_v4();

        assert_eq!(canonical_session_id(&id.to_string().to_uppercase()).unwrap(), id.to_string());
    }

    #[test]
    fn canonical_session_id_preserves_opaque_values() {
        let session_id = "Mock-SESSION-ABC123";

        assert_eq!(canonical_session_id(session_id).unwrap(), session_id);
    }

    #[test]
    fn generation_from_db_converts_non_negative_values_and_rejects_negative() {
        assert_eq!(generation_from_db(0).unwrap(), 0);
        assert_eq!(generation_from_db(42).unwrap(), 42);
        assert_eq!(generation_from_db(i64::MAX).unwrap(), i64::MAX as u64);
        assert_eq!(generation_from_db(-1).unwrap_err().code(), INTERNAL_ERROR_CODE);
        assert_eq!(generation_from_db(i64::MIN).unwrap_err().code(), INTERNAL_ERROR_CODE);
    }
}
