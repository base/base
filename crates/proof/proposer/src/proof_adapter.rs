//! Adapters between proposer proof types and the shared prover-service protocol.

use std::num::NonZeroU64;

use alloy_primitives::{Address, B256};
use base_proof_primitives::ProofRequest as PrimitiveProofRequest;
use base_prover_service_protocol::{
    ClaimPriority, ProofRequest, ProofRequestKind, ProofResult, ProofSessionId,
    ProveBlockRangeRequest, TeeKind, TeeProofRequest, TeeProofResult,
};

use crate::ProposerError;

/// Inputs that uniquely identify a proposer TEE proof session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TeeSessionKey {
    /// Agreed parent L2 output root for the proved block range.
    pub agreed_l2_output_root: B256,
    /// Claimed target L2 output root for the proved block range.
    pub claimed_l2_output_root: B256,
    /// Proposer address committed in the proof journal.
    pub proposer: Address,
    /// Intermediate checkpoint interval for the dispute game.
    pub intermediate_block_interval: NonZeroU64,
}

impl TeeSessionKey {
    /// Builds a session key from a primitive [`PrimitiveProofRequest`].
    pub const fn from_proof_request(request: &PrimitiveProofRequest) -> Self {
        Self {
            agreed_l2_output_root: request.agreed_l2_output_root,
            claimed_l2_output_root: request.claimed_l2_output_root,
            proposer: request.proposer,
            intermediate_block_interval: request.intermediate_block_interval,
        }
    }
}

/// Conversion helpers for proposer proof requests and results.
#[derive(Debug)]
pub struct ProposerProofAdapter;

impl ProposerProofAdapter {
    const SESSION_NAMESPACE: &'static [u8] = b"base/proposer/proof-session/v3";

    const TEE_SESSION_LABEL: &'static str = "tee/aws_nitro";

    /// Derives an idempotent TEE proof session ID from the full [`TeeSessionKey`].
    pub fn tee_session_id(key: &TeeSessionKey) -> String {
        let interval_bytes = key.intermediate_block_interval.get().to_be_bytes();
        ProofSessionId::derive_from_components(
            Self::SESSION_NAMESPACE,
            Self::TEE_SESSION_LABEL,
            &[
                key.agreed_l2_output_root.as_slice(),
                key.claimed_l2_output_root.as_slice(),
                key.proposer.as_slice(),
                &interval_bytes,
            ],
        )
    }

    /// Builds a prover-service request for a TEE proposal proof.
    pub fn tee_prove_block_range_request(request: PrimitiveProofRequest) -> ProveBlockRangeRequest {
        let session_id = Self::tee_session_id(&TeeSessionKey::from_proof_request(&request));
        Self::tee_prove_block_range_request_with_session_id(request, session_id)
    }

    /// Builds a prover-service request for a TEE proposal proof with a caller-supplied session id.
    pub const fn tee_prove_block_range_request_with_session_id(
        request: PrimitiveProofRequest,
        session_id: String,
    ) -> ProveBlockRangeRequest {
        ProveBlockRangeRequest {
            proof: ProofRequest {
                session_id,
                request: ProofRequestKind::Tee(TeeProofRequest {
                    proof: request,
                    tee_kind: TeeKind::AwsNitro,
                }),
            },
            retry_failed: true,
            priority: ClaimPriority::Normal,
        }
    }

    /// Converts a prover-service TEE proof result into proposal parts.
    pub fn tee_proof_result(result: ProofResult) -> Result<TeeProofResult, ProposerError> {
        let result = match result {
            ProofResult::Tee(result) => result,
            ProofResult::Compressed(_) => {
                return Err(ProposerError::Prover(
                    "expected TEE proof result, got Compressed".into(),
                ));
            }
            ProofResult::SnarkPlonk(_) => {
                return Err(ProposerError::Prover(
                    "expected TEE proof result, got SnarkPlonk".into(),
                ));
            }
        };
        if result.tee_kind != TeeKind::AwsNitro {
            return Err(ProposerError::Prover(format!(
                "expected TEE proof result from AwsNitro, got {:?}",
                result.tee_kind
            )));
        }

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU64,
        sync::{Arc, atomic::AtomicU64},
    };

    use alloy_primitives::{Address, B256, Bytes};
    use base_prover_service_client::ProofRequesterProvider;
    use base_prover_service_protocol::{
        ProofRequestKind, ProofResult, SnarkPlonkProofResult, TeeKind, TeeProofResult,
        ZkProofResult, ZkVm,
    };
    use tokio_util::sync::CancellationToken;

    use super::{ProposerProofAdapter, TeeSessionKey};
    use crate::{
        CollectorOutcome, DriverConfig, DryRunProposer, ProofCollector, ProofDispatcher,
        ProofSubmitter, ProposalOutcome, ProposerError, RecoveredState,
        test_utils::{
            MockAggregateVerifier, MockDisputeGameFactory, MockL1, MockL2, MockProofRequester,
            MockRollupClient, test_fixed_interval_resolver, test_proposal, test_sync_status,
        },
    };

    fn test_request(root: B256) -> base_proof_primitives::ProofRequest {
        base_proof_primitives::ProofRequest {
            l1_head: B256::repeat_byte(0x01),
            agreed_l2_head_hash: B256::repeat_byte(0x02),
            agreed_l2_output_root: B256::repeat_byte(0x03),
            claimed_l2_output_root: root,
            claimed_l2_block_number: 600,
            proposer: Address::repeat_byte(0x04),
            l1_head_number: 1200,
            schedule_l2_block_number: None,
            intermediate_block_interval: NonZeroU64::new(30).unwrap(),
        }
    }

    #[test]
    fn tee_prove_block_range_request_wraps_primitive_request() {
        let root = B256::repeat_byte(0xaa);
        let request = test_request(root);
        let expected_session_id =
            ProposerProofAdapter::tee_session_id(&TeeSessionKey::from_proof_request(&request));

        let wrapped = ProposerProofAdapter::tee_prove_block_range_request(request.clone());

        assert_eq!(wrapped.proof.session_id, expected_session_id);
        match wrapped.proof.request {
            ProofRequestKind::Tee(tee) => {
                assert_eq!(tee.proof, request);
                assert_eq!(tee.tee_kind, TeeKind::AwsNitro);
            }
            other => panic!("unexpected proof request kind: {other:?}"),
        }
    }

    #[test]
    fn tee_session_id_separates_every_key_field() {
        let base = TeeSessionKey {
            agreed_l2_output_root: B256::repeat_byte(0x01),
            claimed_l2_output_root: B256::repeat_byte(0x02),
            proposer: Address::repeat_byte(0x03),
            intermediate_block_interval: NonZeroU64::new(30).unwrap(),
        };
        let base_id = ProposerProofAdapter::tee_session_id(&base);

        assert_eq!(base_id, ProposerProofAdapter::tee_session_id(&base));
        assert_ne!(
            base_id,
            ProposerProofAdapter::tee_session_id(&TeeSessionKey {
                agreed_l2_output_root: B256::repeat_byte(0x11),
                ..base
            })
        );
        assert_ne!(
            base_id,
            ProposerProofAdapter::tee_session_id(&TeeSessionKey {
                claimed_l2_output_root: B256::repeat_byte(0x22),
                ..base
            })
        );
        assert_ne!(
            base_id,
            ProposerProofAdapter::tee_session_id(&TeeSessionKey {
                proposer: Address::repeat_byte(0x33),
                ..base
            })
        );
        assert_ne!(
            base_id,
            ProposerProofAdapter::tee_session_id(&TeeSessionKey {
                intermediate_block_interval: NonZeroU64::new(60).unwrap(),
                ..base
            })
        );
        // Dry-run uses Address::ZERO while live proposers use their signer address.
        assert_ne!(
            base_id,
            ProposerProofAdapter::tee_session_id(&TeeSessionKey {
                proposer: Address::ZERO,
                ..base
            })
        );
    }

    #[tokio::test]
    async fn dispatcher_and_collector_derive_matching_session_ids() {
        for proposer_address in [Address::repeat_byte(0x42), Address::ZERO] {
            let requester = Arc::new(MockProofRequester::default());
            let rollup_client = Arc::new(MockRollupClient {
                sync_status: test_sync_status(200, B256::ZERO),
                output_roots: Default::default(),
                max_safe_block: None,
            });
            let intervals = test_fixed_interval_resolver(100, 50);
            let dispatcher = ProofDispatcher::new(
                Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
                Arc::new(MockL1::new(1000)),
                Arc::new(MockL2),
                Arc::<MockRollupClient>::clone(&rollup_client),
                Arc::clone(&intervals),
                &DriverConfig { proposer_address, ..Default::default() },
            );
            let submitter = ProofSubmitter::new(
                Arc::new(DryRunProposer),
                Arc::<MockRollupClient>::clone(&rollup_client),
                Arc::new(MockDisputeGameFactory::default()),
                Arc::new(MockAggregateVerifier::default().client()),
                Arc::clone(&intervals),
                &DriverConfig { proposer_address, ..Default::default() },
            );
            let collector = ProofCollector::new(
                Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
                rollup_client,
                submitter,
                intervals,
                proposer_address,
            );

            let initial = RecoveredState {
                parent_address: Address::ZERO,
                output_root: B256::repeat_byte(0x03),
                l2_block_number: 100,
            };
            let mut dispatch_cursor = crate::DispatcherCursor::from_recovered(&initial);
            let sync_status = test_sync_status(200, B256::ZERO);
            let dispatched_through = AtomicU64::new(0);
            dispatcher
                .tick(&mut dispatch_cursor, &initial, &sync_status, &dispatched_through)
                .await;

            let expected_session_id = ProposerProofAdapter::tee_session_id(&TeeSessionKey {
                agreed_l2_output_root: initial.output_root,
                claimed_l2_output_root: B256::repeat_byte(200),
                proposer: proposer_address,
                intermediate_block_interval: NonZeroU64::new(50).unwrap(),
            });
            assert!(requester.requests.lock().unwrap().contains_key(&expected_session_id));

            let mut collect_cursor = initial;
            let tick =
                collector.tick(&mut collect_cursor, 200, 200, &CancellationToken::new()).await;
            assert_eq!(tick.outcome, CollectorOutcome::Idle);
            assert_eq!(tick.last_proposal, Some(ProposalOutcome::DryRun));
            assert_eq!(collect_cursor.l2_block_number, 200);
            assert_eq!(collect_cursor.output_root, B256::repeat_byte(200));
        }
    }

    #[test]
    fn tee_requests_after_rotation_use_a_new_session() {
        let old = test_request(B256::repeat_byte(0xaa));
        let new =
            base_proof_primitives::ProofRequest { proposer: Address::repeat_byte(0x05), ..old };
        let old_id = ProposerProofAdapter::tee_prove_block_range_request(old).proof.session_id;
        let new_id =
            ProposerProofAdapter::tee_prove_block_range_request(new.clone()).proof.session_id;
        assert_ne!(old_id, new_id);
        assert_eq!(
            new_id,
            ProposerProofAdapter::tee_prove_block_range_request(new).proof.session_id
        );
    }

    #[test]
    fn tee_proof_result_converts_to_proposal_parts() {
        let aggregate = test_proposal(600);
        let intermediate_roots = vec![test_proposal(300).output_root, aggregate.output_root];
        let result = ProofResult::Tee(TeeProofResult {
            aggregate_proposal: aggregate.clone(),
            intermediate_roots: intermediate_roots.clone(),
            tee_kind: TeeKind::AwsNitro,
            tee_signer: Address::repeat_byte(0x11),
        });

        let converted = ProposerProofAdapter::tee_proof_result(result).unwrap();

        assert_eq!(converted.aggregate_proposal, aggregate);
        assert_eq!(converted.intermediate_roots, intermediate_roots);
        assert_eq!(converted.tee_signer, Address::repeat_byte(0x11));
    }

    #[test]
    fn tee_proof_result_reports_wrong_result_variant() {
        for (result, expected) in [
            (
                ProofResult::Compressed(ZkProofResult {
                    zk_vm: ZkVm::Sp1,
                    proof: Bytes::from(vec![]),
                    execution_stats: None,
                }),
                "expected TEE proof result, got Compressed",
            ),
            (
                ProofResult::SnarkPlonk(SnarkPlonkProofResult {
                    proof: ZkProofResult {
                        zk_vm: ZkVm::Sp1,
                        proof: Bytes::from(vec![]),
                        execution_stats: None,
                    },
                }),
                "expected TEE proof result, got SnarkPlonk",
            ),
        ] {
            let err = ProposerProofAdapter::tee_proof_result(result).unwrap_err();
            let ProposerError::Prover(message) = err else {
                panic!("unexpected error: {err:?}");
            };

            assert_eq!(message, expected);
        }
    }
}
