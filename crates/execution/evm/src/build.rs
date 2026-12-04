use alloc::sync::Arc;

use alloy_consensus::{
    Block, BlockBody, BlockHeader, EMPTY_OMMER_ROOT_HASH, Header, TxReceipt,
    constants::EMPTY_WITHDRAWALS, proofs,
};
use alloy_eips::{eip7685::EMPTY_REQUESTS_HASH, merge::BEACON_NONCE};
use alloy_primitives::{B256, logs_bloom};
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::{DepositReceiptExt, Predeploys};
use base_common_evm2::BaseBlockExecutionCtx;
use base_execution_consensus::{calculate_receipt_root_no_memo, isthmus};
use reth_evm::{
    BlockAssembler, BlockAssemblerInput, BlockExecutionError, BlockExecutorFactory, EvmEnv,
};
use reth_execution_types::BlockExecutionResult;
use reth_primitives_traits::{Receipt, SignedTransaction};

/// Block builder for Base.
#[derive(Debug)]
pub struct BaseBlockAssembler<ChainSpec> {
    chain_spec: Arc<ChainSpec>,
}

impl<ChainSpec> BaseBlockAssembler<ChainSpec> {
    /// Creates a new [`BaseBlockAssembler`].
    pub const fn new(chain_spec: Arc<ChainSpec>) -> Self {
        Self { chain_spec }
    }
}

impl<ChainSpec: Upgrades> BaseBlockAssembler<ChainSpec> {
    /// Builds a block for `input` without any bounds on header `H`.
    pub fn assemble_block<
        F: for<'a> BlockExecutorFactory<
                ExecutionCtx<'a> = BaseBlockExecutionCtx,
                Transaction: SignedTransaction,
                Receipt: Receipt + DepositReceiptExt,
            > + 'static,
        H: BlockHeader,
    >(
        &self,
        input: BlockAssemblerInput<'_, '_, F, H>,
    ) -> Result<Block<F::Transaction>, BlockExecutionError> {
        let BlockAssemblerInput {
            evm_env,
            execution_ctx: ctx,
            parent,
            transactions,
            output: BlockExecutionResult { receipts, gas_used, blob_gas_used, requests: _ },
            execution_state,
            state_root,
            state_provider,
            ..
        } = input;
        let block = evm_env.block_env();

        let timestamp = block.timestamp.saturating_to();

        let transactions_root = proofs::calculate_transaction_root(&transactions);
        let receipts_root = calculate_receipt_root_no_memo(receipts, &self.chain_spec, timestamp);
        let logs_bloom = logs_bloom(receipts.iter().flat_map(|r| r.logs()));

        let [empty_requests_hash, message_root] = BaseFeature::activation_states(
            [BaseFeature::EmptyRequestsHash, BaseFeature::L2ToL1MessageRoot],
            |feature| self.chain_spec.is_feature_active_at_timestamp(feature, timestamp),
        );
        let requests_hash = empty_requests_hash.then_some(EMPTY_REQUESTS_HASH);

        let withdrawals_root = if message_root {
            // withdrawals root field in block header is used for storage root of L2 predeploy
            // `l2tol1-message-passer`. Unchanged storage keeps the parent's root, so the common
            // case skips the trie overlay, which waits for the parent's trie data.
            let storage_unchanged = execution_state
                .state()
                .get(&Predeploys::L2_TO_L1_MESSAGE_PASSER)
                .is_none_or(|account| account.storage.is_empty() && !account.was_destroyed());
            let parent_root = parent.withdrawals_root().filter(|_| {
                storage_unchanged
                    && self.chain_spec.is_feature_active_at_timestamp(
                        BaseFeature::L2ToL1MessageRoot,
                        parent.timestamp(),
                    )
            });
            match parent_root {
                Some(root) => Some(root),
                None => Some(
                    isthmus::withdrawals_root(execution_state, state_provider)
                        .map_err(BlockExecutionError::other)?,
                ),
            }
        } else if self
            .chain_spec
            .is_feature_active_at_timestamp(BaseFeature::Withdrawals, timestamp)
        {
            Some(EMPTY_WITHDRAWALS)
        } else {
            None
        };

        let (excess_blob_gas, blob_gas_used) = if self
            .chain_spec
            .is_feature_active_at_timestamp(BaseFeature::DaFootprint, timestamp)
        {
            // In jovian, we're using the blob gas used field to store the current da
            // footprint's value.
            (Some(0), Some(*blob_gas_used))
        } else if self.chain_spec.is_feature_active_at_timestamp(BaseFeature::BlobHeader, timestamp)
        {
            (Some(0), Some(0))
        } else {
            (None, None)
        };

        let header = Header {
            parent_hash: ctx.parent_hash,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            beneficiary: block.beneficiary,
            state_root,
            transactions_root,
            receipts_root,
            withdrawals_root,
            logs_bloom,
            timestamp,
            mix_hash: B256::from(block.prevrandao),
            nonce: BEACON_NONCE.into(),
            base_fee_per_gas: Some(block.basefee.saturating_to()),
            number: block.number.saturating_to(),
            gas_limit: block.gas_limit.saturating_to(),
            difficulty: block.difficulty,
            gas_used: *gas_used,
            extra_data: ctx.extra_data,
            parent_beacon_block_root: ctx.parent_beacon_block_root,
            blob_gas_used,
            excess_blob_gas,
            requests_hash,
            block_access_list_hash: None,
            slot_number: None,
        };

        Ok(Block::new(
            header,
            BlockBody {
                transactions,
                ommers: Default::default(),
                withdrawals: self
                    .chain_spec
                    .is_feature_active_at_timestamp(BaseFeature::Withdrawals, timestamp)
                    .then(Default::default),
            },
        ))
    }
}

impl<ChainSpec> Clone for BaseBlockAssembler<ChainSpec> {
    fn clone(&self) -> Self {
        Self { chain_spec: Arc::clone(&self.chain_spec) }
    }
}

impl<F, ChainSpec> BlockAssembler<F> for BaseBlockAssembler<ChainSpec>
where
    ChainSpec: Upgrades,
    F: for<'a> BlockExecutorFactory<
            ExecutionCtx<'a> = BaseBlockExecutionCtx,
            Transaction: SignedTransaction,
            Receipt: Receipt + DepositReceiptExt,
        > + 'static,
{
    type Block = Block<F::Transaction>;

    fn assemble_block(
        &self,
        input: BlockAssemblerInput<'_, '_, F>,
    ) -> Result<Self::Block, BlockExecutionError> {
        self.assemble_block(input)
    }
}
