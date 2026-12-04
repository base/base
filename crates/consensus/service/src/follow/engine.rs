use std::{fmt::Debug, sync::Arc};

use alloy_rpc_types_engine::PayloadStatusEnum;
use async_trait::async_trait;
use base_common_genesis::RollupConfig;
use base_common_rpc_types_engine::BaseExecutionPayloadEnvelope;
use base_consensus_engine::{
    EngineClient, EngineState, EngineSyncStateUpdate, EngineTask, EngineTaskErrorSeverity,
    EngineTaskExt, InsertTask, InsertTaskError, SynchronizeTask,
};
use base_protocol::L2BlockInfo;
use tokio::sync::Mutex;

use crate::follow::error::FollowError;

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub(super) trait FollowEngine: Debug + Send + Sync {
    async fn insert_payload(
        &self,
        envelope: BaseExecutionPayloadEnvelope,
    ) -> Result<(), FollowError>;

    async fn replace_unsafe_payload(
        &self,
        envelope: BaseExecutionPayloadEnvelope,
    ) -> Result<(), FollowError>;

    async fn adopt_reconciled_head(&self, head: L2BlockInfo);

    async fn update_safe_finalized_blocks(
        &self,
        safe: Option<L2BlockInfo>,
        finalized: Option<L2BlockInfo>,
    ) -> Result<(), FollowError>;
}

#[derive(Debug)]
pub(super) struct EngineApiFollowEngine<E: EngineClient> {
    client: Arc<E>,
    rollup_config: Arc<RollupConfig>,
    state: Mutex<EngineState>,
}

impl<E: EngineClient> EngineApiFollowEngine<E> {
    pub(super) fn new(
        client: Arc<E>,
        rollup_config: Arc<RollupConfig>,
        latest: L2BlockInfo,
        safe: L2BlockInfo,
        finalized: L2BlockInfo,
    ) -> Self {
        let mut state = EngineState::default();
        state.sync_state = state.sync_state.apply_update(EngineSyncStateUpdate {
            unsafe_head: Some(latest),
            local_safe_head: Some(safe),
            safe_head: Some(safe),
            finalized_head: Some(finalized),
        });
        Self { client, rollup_config, state: Mutex::new(state) }
    }
}

#[async_trait]
impl<E: EngineClient + Debug + 'static> FollowEngine for EngineApiFollowEngine<E> {
    async fn insert_payload(
        &self,
        envelope: BaseExecutionPayloadEnvelope,
    ) -> Result<(), FollowError> {
        let hash = envelope.execution_payload.block_hash();
        let task = InsertTask::unsafe_payload(
            Arc::clone(&self.client),
            Arc::clone(&self.rollup_config),
            envelope,
        );
        let mut state = self.state.lock().await;
        EngineTask::Insert(Box::new(task))
            .execute(&mut state)
            .await
            .map_err(FollowError::engine_task)?;
        if state.sync_state.unsafe_head().block_info.hash != hash {
            return Err(FollowError::InsertNotConfirmed(hash));
        }
        Ok(())
    }

    async fn replace_unsafe_payload(
        &self,
        envelope: BaseExecutionPayloadEnvelope,
    ) -> Result<(), FollowError> {
        let task = InsertTask::authoritative_payload(
            Arc::clone(&self.client),
            Arc::clone(&self.rollup_config),
            envelope,
        );
        task.execute_with_result(&mut *self.state.lock().await).await.map(|_| ()).map_err(|error| {
            match error {
                // The shared insert task retries this status for ordinary unsafe gossip.
                // An explicitly invalid authoritative replacement cannot become valid on retry.
                InsertTaskError::UnexpectedPayloadStatus(PayloadStatusEnum::Invalid { .. }) => {
                    FollowError::EngineTask {
                        severity: EngineTaskErrorSeverity::Critical,
                        error: error.to_string(),
                    }
                }
                error => FollowError::engine_task(error),
            }
        })
    }

    async fn adopt_reconciled_head(&self, head: L2BlockInfo) {
        let mut state = self.state.lock().await;
        state.sync_state = state
            .sync_state
            .apply_update(EngineSyncStateUpdate { unsafe_head: Some(head), ..Default::default() });
    }

    async fn update_safe_finalized_blocks(
        &self,
        safe: Option<L2BlockInfo>,
        finalized: Option<L2BlockInfo>,
    ) -> Result<(), FollowError> {
        if safe.is_none() && finalized.is_none() {
            return Ok(());
        }

        let task = SynchronizeTask::new(
            Arc::clone(&self.client),
            Arc::clone(&self.rollup_config),
            EngineSyncStateUpdate {
                local_safe_head: safe,
                safe_head: safe,
                finalized_head: finalized,
                ..Default::default()
            },
        );
        task.execute(&mut *self.state.lock().await).await.map_err(FollowError::engine_task)
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Address, B256, Bloom, U256};
    use alloy_rpc_types_engine::{
        ExecutionPayloadV1, ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum,
    };
    use base_common_consensus::{BaseTxEnvelope, TxDeposit};
    use base_common_genesis::RollupConfig;
    use base_common_rpc_types_engine::{BaseExecutionPayload, BaseExecutionPayloadEnvelope};
    use base_consensus_engine::{EngineTaskErrorSeverity, test_utils::test_engine_client_builder};
    use base_protocol::{BlockInfo, L1BlockInfoBedrock, L2BlockInfo};
    use tokio::time::{self, Instant};

    use super::{EngineApiFollowEngine, FollowEngine};
    use crate::follow::error::FollowError;

    fn valid_payload_status() -> PayloadStatus {
        PayloadStatus { status: PayloadStatusEnum::Valid, latest_valid_hash: Some(B256::ZERO) }
    }

    fn valid_forkchoice_updated() -> ForkchoiceUpdated {
        ForkchoiceUpdated { payload_status: valid_payload_status(), payload_id: None }
    }

    fn l1_info_deposit_tx() -> Vec<u8> {
        BaseTxEnvelope::from(TxDeposit {
            input: L1BlockInfoBedrock::default().encode_calldata(),
            ..Default::default()
        })
        .encoded_2718()
    }

    fn l2_block_info(number: u64) -> L2BlockInfo {
        L2BlockInfo {
            block_info: BlockInfo {
                hash: B256::with_last_byte(number as u8),
                number,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn payload(number: u64) -> BaseExecutionPayloadEnvelope {
        let mut envelope = BaseExecutionPayloadEnvelope {
            parent_beacon_block_root: None,
            execution_payload: BaseExecutionPayload::V1(ExecutionPayloadV1 {
                parent_hash: B256::with_last_byte(number.saturating_sub(1) as u8),
                fee_recipient: Address::ZERO,
                state_root: B256::ZERO,
                receipts_root: B256::ZERO,
                logs_bloom: Bloom::ZERO,
                prev_randao: B256::ZERO,
                block_number: number,
                gas_limit: 30_000_000,
                gas_used: 0,
                timestamp: 1,
                extra_data: Default::default(),
                base_fee_per_gas: U256::ZERO,
                block_hash: B256::ZERO,
                transactions: vec![l1_info_deposit_tx().into()],
            }),
        };
        let hash = envelope
            .execution_payload
            .clone()
            .try_into_block::<BaseTxEnvelope>()
            .expect("valid payload fixture")
            .header
            .hash_slow();
        if let BaseExecutionPayload::V1(payload) = &mut envelope.execution_payload {
            payload.block_hash = hash;
        }
        envelope
    }

    #[tokio::test]
    async fn accepted_payload_without_confirmed_forkchoice_leaves_head_unchanged() {
        let rollup_config = Arc::new(RollupConfig::default());
        let client = Arc::new(
            test_engine_client_builder()
                .with_config(Arc::clone(&rollup_config))
                .with_new_payload_v2_response(valid_payload_status())
                .with_fork_choice_updated_v3_response(ForkchoiceUpdated {
                    payload_status: PayloadStatus {
                        status: PayloadStatusEnum::Syncing,
                        latest_valid_hash: None,
                    },
                    payload_id: None,
                })
                .build(),
        );
        let genesis = l2_block_info(0);
        let engine = EngineApiFollowEngine::new(
            Arc::clone(&client),
            rollup_config,
            genesis,
            genesis,
            genesis,
        );
        let payload = payload(1);
        let hash = payload.execution_payload.block_hash();

        assert!(matches!(
            engine.insert_payload(payload).await,
            Err(FollowError::InsertNotConfirmed(actual)) if actual == hash
        ));
        assert!(client.last_new_payload_v2().await.is_some());
        assert_eq!(engine.state.lock().await.sync_state.unsafe_head(), genesis);
    }

    #[tokio::test]
    async fn same_height_payload_does_not_confirm_a_different_unsafe_hash() {
        let genesis = l2_block_info(0);
        let existing = l2_block_info(1);
        let engine = EngineApiFollowEngine::new(
            Arc::new(test_engine_client_builder().build()),
            Arc::new(RollupConfig::default()),
            existing,
            genesis,
            genesis,
        );
        let payload = payload(1);
        let hash = payload.execution_payload.block_hash();
        assert_ne!(hash, existing.block_info.hash);

        assert!(matches!(
            engine.insert_payload(payload).await,
            Err(FollowError::InsertNotConfirmed(actual)) if actual == hash
        ));
        assert_eq!(engine.state.lock().await.sync_state.unsafe_head(), existing);
    }

    #[tokio::test]
    async fn invalid_authoritative_payload_is_terminal() {
        let rollup = Arc::new(RollupConfig::default());
        let client = test_engine_client_builder()
            .with_config(Arc::clone(&rollup))
            .with_new_payload_v2_response(PayloadStatus {
                status: PayloadStatusEnum::Invalid { validation_error: "invalid fixture".into() },
                latest_valid_hash: None,
            })
            .build();
        let genesis = l2_block_info(0);
        let engine =
            EngineApiFollowEngine::new(Arc::new(client), rollup, genesis, genesis, genesis);

        assert!(matches!(
            engine.replace_unsafe_payload(payload(1)).await,
            Err(FollowError::EngineTask { severity: EngineTaskErrorSeverity::Critical, .. })
        ));
    }

    #[tokio::test]
    async fn insert_payload_retries_temporary_engine_errors() {
        let rollup_config = Arc::new(RollupConfig::default());
        let client = Arc::new(
            test_engine_client_builder()
                .with_config(Arc::clone(&rollup_config))
                .with_fork_choice_updated_v3_response(valid_forkchoice_updated())
                .build(),
        );
        let genesis = l2_block_info(0);
        let engine = Arc::new(EngineApiFollowEngine::new(
            Arc::clone(&client),
            rollup_config,
            genesis,
            genesis,
            genesis,
        ));

        let insert_engine = Arc::clone(&engine);
        let insert = tokio::spawn(async move { insert_engine.insert_payload(payload(1)).await });

        let deadline = Instant::now() + Duration::from_secs(1);
        while client.last_new_payload_v2().await.is_none() && Instant::now() < deadline {
            time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            client.last_new_payload_v2().await.is_some(),
            "follow insert should attempt engine_newPayload before retrying"
        );

        client.set_new_payload_v2_response(valid_payload_status()).await;

        time::timeout(Duration::from_secs(1), insert)
            .await
            .expect("insert should finish after temporary error clears")
            .expect("insert task should not panic")
            .expect("temporary engine error should be retried");
    }
}
