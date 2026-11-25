//! Engine query interface for external communication.
//!
//! Provides a channel-based API for querying engine state and configuration
//! from external actors. Uses oneshot channels for responses to maintain
//! clean async communication patterns.

use std::sync::Arc;

use alloy_eips::BlockNumberOrTag;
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
        let state = *state_recv.borrow();

        match self {
            Self::Config(sender) => sender
                .send(rollup_config.with_runtime_upgrade_overrides())
                .map_err(|_| EngineQueriesError::OutputChannelClosed),
            Self::State(sender) => {
                trace!(target: "engine", "Preparing engine state RPC response");
                sender.send(state).map_err(|_| EngineQueriesError::OutputChannelClosed)
            }
            Self::OutputAtBlock { block, sender } => {
                trace!(target: "engine", block = ?block, "Querying engine output at block");
                let output_block = client.l2_block_by_label(block).await?;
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
                        .block_id(block.into())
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
    use tokio::sync::{oneshot, watch};

    use super::*;
    use crate::test_utils::MockEngineClient;

    /// Configured experiments reject output/config publication before invoking any client RPC.
    #[tokio::test]
    async fn experimental_output_and_config_fail_closed_before_rpc() {
        let mut config = RollupConfig::default();
        config.upgrades.base.deferred_state_root = Some(u64::MAX);
        let config = Arc::new(config);
        let client = Arc::new(MockEngineClient::builder().with_config(config.clone()).build());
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
        let client = Arc::new(MockEngineClient::builder().with_config(config.clone()).build());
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
