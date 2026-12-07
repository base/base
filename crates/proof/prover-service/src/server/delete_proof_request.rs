use base_prover_service_db::{DeleteProofRequestOutcome, canonical_session_id};
use base_prover_service_protocol::{
    DeleteProofRequest, DeleteProofsByTeeSignerRequest, DeleteStaleTeeProofsRequest,
};
use jsonrpsee::core::RpcResult;
use tracing::info;

use crate::server::{
    ProverServiceServer, failed_precondition, internal, invalid_argument, record_rpc_result,
};

impl ProverServiceServer {
    /// Deletes a completed proof request so the same session id can be retried.
    pub async fn delete_proof_request_impl(&self, request: DeleteProofRequest) -> RpcResult<()> {
        let start = std::time::Instant::now();
        let result = self.delete_proof_request_inner(request).await;
        record_rpc_result("DeleteProofRequest", start, &result);

        result
    }

    async fn delete_proof_request_inner(&self, request: DeleteProofRequest) -> RpcResult<()> {
        let session_id = canonical_session_id(&request.session_id)
            .map_err(|e| invalid_argument(format!("{e}")))?;
        match self.repo.delete_proof_request_by_session_id(&session_id).await {
            Ok(DeleteProofRequestOutcome::Deleted) => {
                info!(session_id = %session_id, "Deleted terminal proof request");
                Ok(())
            }
            Ok(DeleteProofRequestOutcome::NotFound) => Ok(()),
            Ok(DeleteProofRequestOutcome::NotCompleted(status)) => {
                Err(failed_precondition(format!(
                    "session_id {session_id}: proof request status is {status}, expected SUCCEEDED or FAILED"
                )))
            }
            Err(e) => Err(internal(format!("Database error: {e}"))),
        }
    }

    /// Deletes completed TEE proof requests produced by one signer.
    pub async fn delete_proofs_by_tee_signer_impl(
        &self,
        request: DeleteProofsByTeeSignerRequest,
    ) -> RpcResult<u64> {
        let start = std::time::Instant::now();
        let result = self.delete_proofs_by_tee_signer_inner(request).await;
        record_rpc_result("DeleteProofsByTeeSigner", start, &result);
        result
    }

    async fn delete_proofs_by_tee_signer_inner(
        &self,
        request: DeleteProofsByTeeSignerRequest,
    ) -> RpcResult<u64> {
        if request.tee_signer.is_zero() {
            return Err(invalid_argument("tee_signer must not be zero"));
        }
        let tee_signer = format!("{:#x}", request.tee_signer);
        let deleted_count = self
            .repo
            .delete_proof_requests_by_tee_signer(&tee_signer)
            .await
            .map_err(|error| internal(format!("Database error: {error}")))?;
        info!(tee_signer = %request.tee_signer, deleted_count, "Deleted TEE proofs by signer");
        Ok(deleted_count)
    }

    /// Deletes completed, unclaimed queued, and expired-lock TEE proof requests whose L1 origin is stale.
    pub async fn delete_stale_tee_proofs_impl(
        &self,
        request: DeleteStaleTeeProofsRequest,
    ) -> RpcResult<u64> {
        let start = std::time::Instant::now();
        let result = self.delete_stale_tee_proofs_inner(request).await;
        record_rpc_result("DeleteStaleTeeProofs", start, &result);
        result
    }

    async fn delete_stale_tee_proofs_inner(
        &self,
        request: DeleteStaleTeeProofsRequest,
    ) -> RpcResult<u64> {
        let proposer = validate_delete_stale_tee_proofs(&request)?;
        let deleted_count = self
            .repo
            .delete_stale_tee_proof_requests(
                &proposer,
                request.min_l2_block_number,
                request.max_l1_origin_number,
            )
            .await
            .map_err(|error| internal(format!("Database error: {error}")))?;
        info!(
            proposer = %request.proposer,
            min_l2_block_number = request.min_l2_block_number,
            max_l1_origin_number = request.max_l1_origin_number,
            deleted_count,
            "Deleted stale TEE proofs"
        );
        Ok(deleted_count)
    }
}

fn validate_delete_stale_tee_proofs(request: &DeleteStaleTeeProofsRequest) -> RpcResult<String> {
    if request.proposer.is_zero() {
        return Err(invalid_argument("proposer must not be zero"));
    }
    if i64::try_from(request.min_l2_block_number).is_err() {
        return Err(invalid_argument("min_l2_block_number exceeds i64::MAX"));
    }
    if i64::try_from(request.max_l1_origin_number).is_err() {
        return Err(invalid_argument("max_l1_origin_number exceeds i64::MAX"));
    }
    Ok(format!("{:#x}", request.proposer))
}

#[cfg(test)]
mod tests {
    use jsonrpsee::types::error::INVALID_PARAMS_CODE;

    use super::*;

    #[test]
    fn validate_delete_stale_tee_proofs_accepts_valid_request() {
        let request = DeleteStaleTeeProofsRequest {
            proposer: "0xAbCdEf0123456789aBcDeF0123456789AbCdEf01".parse().unwrap(),
            min_l2_block_number: 100,
            max_l1_origin_number: 20_000,
        };
        assert_eq!(
            validate_delete_stale_tee_proofs(&request).unwrap(),
            "0xabcdef0123456789abcdef0123456789abcdef01",
        );
    }

    #[test]
    fn validate_delete_stale_tee_proofs_rejects_invalid_inputs() {
        let valid_proposer = "0x1111111111111111111111111111111111111111".parse().unwrap();
        for request in [
            DeleteStaleTeeProofsRequest {
                proposer: Default::default(),
                min_l2_block_number: 100,
                max_l1_origin_number: 20_000,
            },
            DeleteStaleTeeProofsRequest {
                proposer: valid_proposer,
                min_l2_block_number: i64::MAX as u64 + 1,
                max_l1_origin_number: 20_000,
            },
            DeleteStaleTeeProofsRequest {
                proposer: valid_proposer,
                min_l2_block_number: 100,
                max_l1_origin_number: i64::MAX as u64 + 1,
            },
        ] {
            let err = validate_delete_stale_tee_proofs(&request).unwrap_err();
            assert_eq!(err.code(), INVALID_PARAMS_CODE);
        }
    }
}
