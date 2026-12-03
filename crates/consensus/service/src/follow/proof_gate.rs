use std::{fmt::Debug, sync::Arc, time::Duration};

use alloy_eips::BlockNumHash;
use async_trait::async_trait;
use tokio::time;

use crate::follow::{error::FollowError, local::FollowLocalClient};

const METHOD_NOT_FOUND: i64 = -32601;
const PROOF_GATE_RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// Whether reconciliation can resume insertion, including the observed proof tip when blocked.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ProofReconciliation {
    Ready,
    Pending(Option<BlockNumHash>),
}

#[async_trait]
pub(super) trait ProofGate: Debug + Send {
    async fn wait_til_ready(&mut self, current_block: u64) -> Result<(), FollowError>;

    async fn reconciled(
        &mut self,
        local: &dyn FollowLocalClient,
        head: BlockNumHash,
    ) -> Result<ProofReconciliation, FollowError>;
}

#[derive(Debug)]
pub(super) struct ActiveProofGate<Local> {
    local: Arc<Local>,
    max_blocks_ahead: u64,
    cap: u64,
}

impl<Local> ActiveProofGate<Local>
where
    Local: FollowLocalClient + 'static,
{
    pub(super) async fn new(local: Arc<Local>, max_blocks_ahead: u64) -> Result<Self, FollowError> {
        let mut gate = Self { local, max_blocks_ahead, cap: 0 };
        gate.refresh().await?;
        Ok(gate)
    }

    async fn refresh(&mut self) -> Result<(), FollowError> {
        let latest = self.local.proofs_latest().await?.unwrap_or(0);
        self.cap = latest.saturating_add(self.max_blocks_ahead);
        debug!(target: "follow", proofs_latest = latest, cap = self.cap, "Proof gate refreshed");
        Ok(())
    }
}

#[async_trait]
impl<Local> ProofGate for ActiveProofGate<Local>
where
    Local: FollowLocalClient + 'static,
{
    async fn reconciled(
        &mut self,
        local: &dyn FollowLocalClient,
        head: BlockNumHash,
    ) -> Result<ProofReconciliation, FollowError> {
        self.cap = 0;
        let proof_tip = local.proofs_tip().await?;
        if proof_tip != Some(head) {
            return Ok(ProofReconciliation::Pending(proof_tip));
        }
        self.cap = head.number.saturating_add(self.max_blocks_ahead);
        Ok(ProofReconciliation::Ready)
    }

    async fn wait_til_ready(&mut self, current_block: u64) -> Result<(), FollowError> {
        while current_block > self.cap {
            self.refresh().await?;
            if current_block > self.cap {
                time::sleep(PROOF_GATE_RETRY_INTERVAL).await;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(super) struct NoopProofGate;

#[async_trait]
impl ProofGate for NoopProofGate {
    async fn reconciled(
        &mut self,
        local: &dyn FollowLocalClient,
        head: BlockNumHash,
    ) -> Result<ProofReconciliation, FollowError> {
        // The execution node can serve historical proofs even without a configured lead cap.
        match local.proofs_tip().await {
            Ok(tip) if tip == Some(head) => Ok(ProofReconciliation::Ready),
            Ok(tip) => Ok(ProofReconciliation::Pending(tip)),
            Err(FollowError::ProofsStatus(error))
                if error
                    .as_error_resp()
                    .is_some_and(|response| response.code == METHOD_NOT_FOUND) =>
            {
                Ok(ProofReconciliation::Ready)
            }
            Err(error) => Err(error),
        }
    }

    async fn wait_til_ready(&mut self, _current_block: u64) -> Result<(), FollowError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::follow::local::MockFollowLocalClient;

    #[tokio::test]
    async fn ungated_recovery_accepts_an_explicitly_unsupported_proof_status() {
        let mut local = MockFollowLocalClient::new();
        local.expect_proofs_tip().returning(|| {
            let response = serde_json::from_str(r#"{"code":-32601,"message":"Method not found"}"#)
                .expect("JSON-RPC error response");
            Err(FollowError::ProofsStatus(alloy_transport::TransportError::ErrorResp(response)))
        });
        assert_eq!(
            NoopProofGate.reconciled(&local, BlockNumHash::default()).await.expect("status"),
            ProofReconciliation::Ready
        );
    }

    #[tokio::test]
    async fn ungated_recovery_requires_a_hash_when_proof_status_is_available() {
        let mut local = MockFollowLocalClient::new();
        local.expect_proofs_tip().returning(|| Ok(None));
        assert_eq!(
            NoopProofGate.reconciled(&local, BlockNumHash::default()).await.expect("status"),
            ProofReconciliation::Pending(None)
        );
    }
}
