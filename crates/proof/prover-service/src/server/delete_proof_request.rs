use base_prover_service_db::DeleteProofRequestOutcome;
use base_prover_service_protocol::{DeleteProofRequest, DeleteProofsByTeeSignerRequest};
use jsonrpsee::core::RpcResult;
use tracing::info;

use crate::server::{
    ProverServiceServer, database_error, failed_precondition, invalid_argument, record_rpc_result,
    validate_session_id,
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
        let session_id = validate_session_id(&request.session_id)?;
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
            Err(e) => Err(database_error("delete_proof_request", e)),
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
            .map_err(|error| database_error("delete_proofs_by_tee_signer", error))?;
        info!(tee_signer = %request.tee_signer, deleted_count, "Deleted TEE proofs by signer");
        Ok(deleted_count)
    }
}
