//! Engine query interface for external communication.
//!
//! Provides a channel-based API for querying engine state and configuration
//! from external actors. Uses oneshot channels for responses to maintain
//! clean async communication patterns.

use std::sync::Arc;

use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_transport::{RpcError, TransportErrorKind};
use base_common_consensus::Predeploys;
use base_common_genesis::{BaseFeature, RollupConfig};
use base_protocol::{L2BlockInfo, OutputRoot};
use tokio::sync::oneshot::Sender;

use crate::{EngineClient, EngineClientError, EngineState};

/// Channel sender for submitting [`EngineQueries`] to the engine.
pub type EngineQuerySender = tokio::sync::mpsc::Sender<EngineQueries>;

/// Query types supported by the engine for external communication.
///
/// Each variant includes a oneshot sender for the response, enabling
/// async request-response patterns. The engine processes these queries
/// and sends responses back through the provided channels.
#[derive(Debug)]
pub enum EngineQueries {
    /// Request the current rollup configuration.
    Config(Sender<RollupConfig>),
    /// Request the current [`EngineState`] snapshot.
    State(Sender<EngineState>),
    /// Request the L2 output root for a specific block.
    ///
    /// Returns a tuple of block info, output root, and engine state at the requested block.
    OutputAtBlock {
        /// The block number or tag to retrieve the output for.
        block: BlockNumberOrTag,
        /// Response channel for (`block_info`, `output_root`, `engine_state`).
        sender: Sender<(L2BlockInfo, OutputRoot, EngineState)>,
    },
    /// Subscribe to engine state updates via a watch channel receiver.
    StateReceiver(Sender<tokio::sync::watch::Receiver<EngineState>>),
    /// Development API: Subscribe to task queue length updates.
    QueueLengthReceiver(Sender<tokio::sync::watch::Receiver<usize>>),
    /// Development API: Get the current number of pending tasks in the queue.
    TaskQueueLength(Sender<usize>),
}

/// An error that can occur when querying the engine.
#[derive(Debug, thiserror::Error)]
pub enum EngineQueriesError {
    /// The output channel was closed unexpectedly. Impossible to send query response.
    #[error("Output channel closed unexpectedly. Impossible to send query response")]
    OutputChannelClosed,
    /// Output/config consumers cannot interpret delayed roots without a separate adapter.
    #[error("output and rollup config queries are unsupported with DeferredStateRoot")]
    DeferredStateRootUnsupported,
    /// Failed to retrieve the L2 block by label.
    #[error("Failed to retrieve L2 block by label: {0}")]
    BlockRetrievalFailed(#[from] EngineClientError),
    /// No block withdrawals root while Isthmus is active.
    #[error("No block withdrawals root while Isthmus is active")]
    NoWithdrawalsRoot,
    /// No L2 block found for block number or tag.
    #[error("No L2 block found for block number or tag: {0}")]
    NoL2BlockFound(BlockNumberOrTag),
    /// Impossible to retrieve L2 withdrawals root from state.
    #[error("Impossible to retrieve L2 withdrawals root from state. {0}")]
    FailedToRetrieveWithdrawalsRoot(#[from] RpcError<TransportErrorKind>),
}

impl EngineQueries {
    /// Resolves a requested [`BlockNumberOrTag`] to a [`BlockId`] bounded by `state` so
    /// `blockRef` cannot advance past `syncStatus.unsafe_l2`.
    fn resolve_block_id(block: BlockNumberOrTag, state: &EngineState) -> Option<BlockId> {
        let sync = &state.sync_state;
        let head_hash = |head: L2BlockInfo| {
            let hash = head.hash();
            (!hash.is_zero()).then(|| BlockId::hash(hash))
        };

        match block {
            BlockNumberOrTag::Latest | BlockNumberOrTag::Pending => head_hash(sync.unsafe_head()),
            BlockNumberOrTag::Safe => head_hash(sync.safe_head()),
            BlockNumberOrTag::Finalized => head_hash(sync.finalized_head()),
            BlockNumberOrTag::Earliest => {
                (!sync.unsafe_head().hash().is_zero()).then(|| BlockId::number(0))
            }
            BlockNumberOrTag::Number(number) => {
                if sync.unsafe_head().hash().is_zero()
                    || number > sync.unsafe_head().block_info.number
                {
                    return None;
                }
                if number == sync.unsafe_head().block_info.number {
                    head_hash(sync.unsafe_head())
                } else if number == sync.safe_head().block_info.number
                    && !sync.safe_head().hash().is_zero()
                {
                    head_hash(sync.safe_head())
                } else if number == sync.finalized_head().block_info.number
                    && !sync.finalized_head().hash().is_zero()
                {
                    head_hash(sync.finalized_head())
                } else {
                    Some(BlockId::number(number))
                }
            }
        }
    }

    /// Handles the engine query request.
    pub async fn handle<EngineClient_: EngineClient>(
        self,
        state_recv: &tokio::sync::watch::Receiver<EngineState>,
        queue_length_recv: &tokio::sync::watch::Receiver<usize>,
        client: &Arc<EngineClient_>,
        rollup_config: &Arc<RollupConfig>,
    ) -> Result<(), EngineQueriesError> {
        if rollup_config.upgrades.base.deferred_state_root.is_some()
            && matches!(&self, Self::Config(_) | Self::OutputAtBlock { .. })
        {
            return Err(EngineQueriesError::DeferredStateRootUnsupported);
        }

        match self {
            Self::Config(sender) => sender
                .send(rollup_config.with_runtime_upgrade_overrides())
                .map_err(|_| EngineQueriesError::OutputChannelClosed),
            Self::State(sender) => {
                trace!(target: "engine", "Preparing engine state RPC response");
                let state = *state_recv.borrow();
                sender.send(state).map_err(|_| EngineQueriesError::OutputChannelClosed)
            }
            Self::OutputAtBlock { block, sender } => {
                trace!(target: "engine", block = ?block, "Querying engine output at block");
                let state = *state_recv.borrow();
                let block_id = Self::resolve_block_id(block, &state)
                    .ok_or(EngineQueriesError::NoL2BlockFound(block))?;
                let output_block =
                    client.get_l2_block(block_id).full().await.map_err(EngineClientError::from)?;
                let output_block = output_block.ok_or(EngineQueriesError::NoL2BlockFound(block))?;
                // Cloning the l2 block below is cheaper than sending a network request to get the
                // l2 block info. Querying the `L2BlockInfo` from the client ends up
                // fetching the full l2 block again.
                let consensus_block =
                    output_block.clone().map_header(|header| header.into_inner()).into_consensus();
                let output_block_info = L2BlockInfo::from_block_and_genesis(
                    &consensus_block.map_transactions(|tx| tx.inner.inner.into_inner()),
                    &rollup_config.genesis,
                )
                .map_err(|_| EngineQueriesError::NoL2BlockFound(block))?;

                let state_root = output_block.header.state_root;

                let message_passer_storage_root = if rollup_config.is_feature_active_cascading(
                    BaseFeature::L2ToL1MessageRoot,
                    output_block.header.timestamp,
                ) {
                    output_block
                        .header
                        .withdrawals_root
                        .ok_or(EngineQueriesError::NoWithdrawalsRoot)?
                } else {
                    trace!(
                        target: "engine",
                        block = ?block,
                        "Querying message passer storage proof"
                    );
                    // Fetch the storage root for the L2 head block.
                    let l2_to_l1_message_passer = client
                        .get_proof(Predeploys::L2_TO_L1_MESSAGE_PASSER, Default::default())
                        .block_id(BlockId::hash(output_block.header.hash))
                        .await?;

                    l2_to_l1_message_passer.storage_hash
                };

                let output_response_v0 = OutputRoot::from_parts(
                    state_root,
                    message_passer_storage_root,
                    output_block.header.hash,
                );

                trace!(target: "engine", block = ?block, "Sending engine output response");
                sender
                    .send((output_block_info, output_response_v0, state))
                    .map_err(|_| EngineQueriesError::OutputChannelClosed)
            }
            Self::StateReceiver(subscription) => subscription
                .send(state_recv.clone())
                .map_err(|_| EngineQueriesError::OutputChannelClosed),
            Self::QueueLengthReceiver(subscription) => subscription
                .send(queue_length_recv.clone())
                .map_err(|_| EngineQueriesError::OutputChannelClosed),
            Self::TaskQueueLength(sender) => {
                let queue_length = *queue_length_recv.borrow();
                if sender.send(queue_length).is_err() {
                    warn!(target: "engine", "Failed to send task queue length response");
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{Sealed, transaction::Recovered};
    use alloy_eips::BlockNumHash;
    use alloy_primitives::{Address, B256};
    use alloy_rpc_types_eth::{Block as RpcBlock, BlockTransactions, EIP1186AccountProofResponse};
    use base_common_consensus::{BaseTxEnvelope, TxDeposit};
    use base_common_genesis::ChainGenesis;
    use base_common_rpc_types::Transaction as BaseTransaction;
    use base_protocol::{BlockInfo, L1BlockInfoBedrock};
    use tokio::sync::{oneshot, watch};

    use super::*;
    use crate::{EngineSyncStateUpdate, test_utils::test_engine_client_builder};

    fn l2_block(
        number: u64,
        parent_hash: B256,
        state_root: B256,
        withdrawals_root: Option<B256>,
    ) -> (RpcBlock<BaseTransaction>, L2BlockInfo) {
        let origin = BlockNumHash { number: 100, hash: B256::repeat_byte(0x11) };
        let mut block = RpcBlock::<BaseTransaction>::default();
        block.header.inner.number = number;
        block.header.inner.parent_hash = parent_hash;
        block.header.inner.timestamp = 1_000 + number;
        block.header.inner.state_root = state_root;
        block.header.inner.withdrawals_root = withdrawals_root;
        if number > 0 {
            let envelope = BaseTxEnvelope::Deposit(Sealed::new_unchecked(
                TxDeposit {
                    input: L1BlockInfoBedrock::new_from_number_and_block_hash(
                        origin.number,
                        origin.hash,
                    )
                    .encode_calldata(),
                    ..Default::default()
                },
                B256::ZERO,
            ));
            block.transactions = BlockTransactions::Full(vec![BaseTransaction {
                inner: alloy_rpc_types_eth::Transaction {
                    inner: Recovered::new_unchecked(envelope, Address::ZERO),
                    block_hash: None,
                    block_number: Some(number),
                    block_timestamp: None,
                    effective_gas_price: Some(0),
                    transaction_index: Some(0),
                },
                block_timestamp_ms: None,
                deposit_nonce: None,
                deposit_receipt_version: None,
            }]);
        }
        let hash = block.clone().into_consensus().hash_slow();
        block.header.hash = hash;
        let info = L2BlockInfo {
            block_info: BlockInfo {
                hash,
                number,
                parent_hash,
                timestamp: block.header.inner.timestamp,
            },
            l1_origin: origin,
            seq_num: 0,
        };
        (block, info)
    }

    fn isthmus_config(genesis_hash: B256) -> Arc<RollupConfig> {
        let mut cfg = RollupConfig {
            genesis: ChainGenesis {
                l1: BlockNumHash { number: 100, hash: B256::repeat_byte(0x11) },
                l2: BlockNumHash { number: 0, hash: genesis_hash },
                l2_time: 1_000,
                system_config: None,
            },
            ..Default::default()
        };
        cfg.upgrades.isthmus_time = Some(0);
        Arc::new(cfg)
    }

    #[tokio::test]
    async fn output_at_block_latest_pins_to_engine_state_head_even_if_el_is_ahead() {
        let (block_10, info_10) = l2_block(
            10,
            B256::repeat_byte(0x09),
            B256::repeat_byte(0xaa),
            Some(B256::repeat_byte(0xbb)),
        );
        let (block_11, _) =
            l2_block(11, info_10.hash(), B256::repeat_byte(0xcc), Some(B256::repeat_byte(0xdd)));
        let cfg = isthmus_config(B256::repeat_byte(0x01));
        let client = Arc::new(
            test_engine_client_builder()
                .with_config(Arc::clone(&cfg))
                .with_l2_block(BlockId::Number(BlockNumberOrTag::Latest), block_11)
                .with_l2_block(BlockId::hash(info_10.hash()), block_10)
                .build(),
        );

        let mut state = EngineState::default();
        state.sync_state = state.sync_state.apply_update(EngineSyncStateUpdate {
            unsafe_head: Some(info_10),
            ..Default::default()
        });
        let (_state_tx, state_rx) = watch::channel(state);
        let (_queue_tx, queue_rx) = watch::channel(0);
        let (tx, rx) = oneshot::channel();

        EngineQueries::OutputAtBlock { block: BlockNumberOrTag::Latest, sender: tx }
            .handle(&state_rx, &queue_rx, &client, &cfg)
            .await
            .unwrap();

        let (block_ref, output_root, returned_state) = rx.await.unwrap();
        assert_eq!(block_ref.block_info.number, 10);
        assert_eq!(block_ref.hash(), info_10.hash());
        assert_eq!(returned_state.sync_state.unsafe_head().block_info.number, 10);
        assert_eq!(output_root.block_hash, info_10.hash());
        assert_eq!(output_root.bridge_storage_root, B256::repeat_byte(0xbb));
    }

    #[tokio::test]
    async fn output_at_block_rejects_number_ahead_of_engine_unsafe_head() {
        let (_, info_10) = l2_block(
            10,
            B256::repeat_byte(0x09),
            B256::repeat_byte(0xaa),
            Some(B256::repeat_byte(0xbb)),
        );
        let (block_11, _) =
            l2_block(11, info_10.hash(), B256::repeat_byte(0xcc), Some(B256::repeat_byte(0xdd)));
        let cfg = isthmus_config(B256::repeat_byte(0x01));
        let client = Arc::new(
            test_engine_client_builder()
                .with_config(Arc::clone(&cfg))
                .with_l2_block(BlockId::number(11), block_11)
                .build(),
        );

        let mut state = EngineState::default();
        state.sync_state = state.sync_state.apply_update(EngineSyncStateUpdate {
            unsafe_head: Some(info_10),
            ..Default::default()
        });
        let (_state_tx, state_rx) = watch::channel(state);
        let (_queue_tx, queue_rx) = watch::channel(0);
        let (tx, _rx) = oneshot::channel();

        let err = EngineQueries::OutputAtBlock { block: BlockNumberOrTag::Number(11), sender: tx }
            .handle(&state_rx, &queue_rx, &client, &cfg)
            .await
            .unwrap_err();
        assert!(matches!(err, EngineQueriesError::NoL2BlockFound(BlockNumberOrTag::Number(11))));
    }

    #[tokio::test]
    async fn output_at_block_resolves_safe_and_finalized_tags_by_head_hash() {
        let (block_4, info_4) = l2_block(
            4,
            B256::repeat_byte(0x03),
            B256::repeat_byte(0x41),
            Some(B256::repeat_byte(0x42)),
        );
        let (block_7, info_7) = l2_block(
            7,
            B256::repeat_byte(0x06),
            B256::repeat_byte(0x71),
            Some(B256::repeat_byte(0x72)),
        );
        let (block_10, info_10) = l2_block(
            10,
            B256::repeat_byte(0x09),
            B256::repeat_byte(0xa1),
            Some(B256::repeat_byte(0xa2)),
        );
        let cfg = isthmus_config(B256::repeat_byte(0x01));
        let client = Arc::new(
            test_engine_client_builder()
                .with_config(Arc::clone(&cfg))
                .with_l2_block(BlockId::Number(BlockNumberOrTag::Safe), block_10.clone())
                .with_l2_block(BlockId::Number(BlockNumberOrTag::Finalized), block_10)
                .with_l2_block(BlockId::hash(info_7.hash()), block_7)
                .with_l2_block(BlockId::hash(info_4.hash()), block_4)
                .build(),
        );

        let mut state = EngineState::default();
        state.sync_state = state.sync_state.apply_update(EngineSyncStateUpdate {
            unsafe_head: Some(info_10),
            safe_head: Some(info_7),
            finalized_head: Some(info_4),
            ..Default::default()
        });
        let (_state_tx, state_rx) = watch::channel(state);
        let (_queue_tx, queue_rx) = watch::channel(0);

        let (safe_tx, safe_rx) = oneshot::channel();
        EngineQueries::OutputAtBlock { block: BlockNumberOrTag::Safe, sender: safe_tx }
            .handle(&state_rx, &queue_rx, &client, &cfg)
            .await
            .unwrap();
        let (safe_ref, _, _) = safe_rx.await.unwrap();
        assert_eq!(safe_ref.block_info.number, 7);
        assert_eq!(safe_ref.hash(), info_7.hash());

        let (fin_tx, fin_rx) = oneshot::channel();
        EngineQueries::OutputAtBlock { block: BlockNumberOrTag::Finalized, sender: fin_tx }
            .handle(&state_rx, &queue_rx, &client, &cfg)
            .await
            .unwrap();
        let (fin_ref, _, _) = fin_rx.await.unwrap();
        assert_eq!(fin_ref.block_info.number, 4);
        assert_eq!(fin_ref.hash(), info_4.hash());
    }

    #[tokio::test]
    async fn output_at_block_pre_isthmus_pins_get_proof_to_fetched_block_hash() {
        let (block_10, info_10) =
            l2_block(10, B256::repeat_byte(0x09), B256::repeat_byte(0xaa), None);
        let cfg = Arc::new(RollupConfig {
            genesis: ChainGenesis {
                l1: BlockNumHash { number: 100, hash: B256::repeat_byte(0x11) },
                l2: BlockNumHash { number: 0, hash: B256::repeat_byte(0x01) },
                l2_time: 1_000,
                system_config: None,
            },
            ..Default::default()
        });
        let pinned_storage_hash = B256::repeat_byte(0xee);
        let tag_storage_hash = B256::repeat_byte(0xff);
        let client = Arc::new(
            test_engine_client_builder()
                .with_config(Arc::clone(&cfg))
                .with_l2_block(BlockId::hash(info_10.hash()), block_10)
                .with_proof(
                    Predeploys::L2_TO_L1_MESSAGE_PASSER,
                    BlockId::hash(info_10.hash()),
                    EIP1186AccountProofResponse {
                        storage_hash: pinned_storage_hash,
                        ..Default::default()
                    },
                )
                .with_proof(
                    Predeploys::L2_TO_L1_MESSAGE_PASSER,
                    BlockId::Number(BlockNumberOrTag::Latest),
                    EIP1186AccountProofResponse {
                        storage_hash: tag_storage_hash,
                        ..Default::default()
                    },
                )
                .build(),
        );

        let mut state = EngineState::default();
        state.sync_state = state.sync_state.apply_update(EngineSyncStateUpdate {
            unsafe_head: Some(info_10),
            ..Default::default()
        });
        let (_state_tx, state_rx) = watch::channel(state);
        let (_queue_tx, queue_rx) = watch::channel(0);
        let (tx, rx) = oneshot::channel();

        EngineQueries::OutputAtBlock { block: BlockNumberOrTag::Latest, sender: tx }
            .handle(&state_rx, &queue_rx, &client, &cfg)
            .await
            .unwrap();

        let (_, output_root, _) = rx.await.unwrap();
        assert_eq!(output_root.bridge_storage_root, pinned_storage_hash);
    }

    #[tokio::test]
    async fn output_at_block_number_zero_ignores_uninitialized_safe_and_finalized_heads() {
        let (block_0, info_0) =
            l2_block(0, B256::ZERO, B256::repeat_byte(0x10), Some(B256::repeat_byte(0x20)));
        let (_, info_10) = l2_block(
            10,
            B256::repeat_byte(0x09),
            B256::repeat_byte(0xaa),
            Some(B256::repeat_byte(0xbb)),
        );
        let cfg = isthmus_config(info_0.hash());
        let client = Arc::new(
            test_engine_client_builder()
                .with_config(Arc::clone(&cfg))
                .with_l2_block(BlockId::number(0), block_0)
                .build(),
        );

        let mut state = EngineState::default();
        state.sync_state = state.sync_state.apply_update(EngineSyncStateUpdate {
            unsafe_head: Some(info_10),
            ..Default::default()
        });
        let (_state_tx, state_rx) = watch::channel(state);
        let (_queue_tx, queue_rx) = watch::channel(0);
        let (tx, rx) = oneshot::channel();

        EngineQueries::OutputAtBlock { block: BlockNumberOrTag::Number(0), sender: tx }
            .handle(&state_rx, &queue_rx, &client, &cfg)
            .await
            .unwrap();

        let (block_ref, output_root, _) = rx.await.unwrap();
        assert_eq!(block_ref.block_info.number, 0);
        assert_eq!(block_ref.hash(), info_0.hash());
        assert_eq!(output_root.bridge_storage_root, B256::repeat_byte(0x20));
    }

    /// Configured experiments reject output/config publication before invoking any client RPC.
    #[tokio::test]
    async fn experimental_output_and_config_fail_closed_before_rpc() {
        let mut config = RollupConfig::default();
        config.upgrades.base.deferred_state_root = Some(u64::MAX);
        let config = Arc::new(config);
        let client =
            Arc::new(test_engine_client_builder().with_config(Arc::clone(&config)).build());
        let (_, state) = watch::channel(EngineState::default());
        let (_, queue) = watch::channel(0);
        let (sender, config_response) = oneshot::channel();
        let result = EngineQueries::Config(sender).handle(&state, &queue, &client, &config).await;
        assert!(
            matches!(result, Err(EngineQueriesError::DeferredStateRootUnsupported)),
            "rollup configuration publication must fail closed even before activation"
        );
        assert!(
            config_response.await.is_err(),
            "unsupported config must publish exactly zero values"
        );
        let (sender, output_response) = oneshot::channel();
        let result = EngineQueries::OutputAtBlock { block: BlockNumberOrTag::Latest, sender }
            .handle(&state, &queue, &client, &config)
            .await;
        assert!(
            matches!(result, Err(EngineQueriesError::DeferredStateRootUnsupported)),
            "output query must fail at the schedule guard, not fetch or interpret a delayed header"
        );
        assert!(
            output_response.await.is_err(),
            "unsupported output must publish exactly zero tuples"
        );
    }

    /// Never configurations keep their ordinary rollup-config query response byte-for-byte.
    #[tokio::test]
    async fn ordinary_config_query_unchanged() {
        let config = Arc::new(RollupConfig::default());
        let client =
            Arc::new(test_engine_client_builder().with_config(Arc::clone(&config)).build());
        let (_, state) = watch::channel(EngineState::default());
        let (_, queue) = watch::channel(0);
        let (sender, response) = oneshot::channel();
        EngineQueries::Config(sender).handle(&state, &queue, &client, &config).await.unwrap();
        assert_eq!(
            response.await.unwrap(),
            *config,
            "Never must preserve the exact ordinary config output"
        );
    }
}
