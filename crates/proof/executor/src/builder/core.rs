//! Stateless Base L2 block builder implementation.
//!
//! The [`StatelessL2Builder`] provides a complete block building and execution engine
//! for Base L2 chains that operates in a stateless manner, pulling required state
//! data from a [`TrieDB`] during execution rather than maintaining full state.

use alloc::{string::ToString, vec::Vec};
use core::fmt::Debug;

use alloy_consensus::{Header, Sealed, crypto::RecoveryError};
use base_common_evm::{
    BaseBlockExecutionCtx, BaseBlockExecutor, BaseBlockState, BaseEvmTypes, BaseSpecId,
    BaseTxEnvelope, BlockExecutionResult,
};
use base_common_genesis::RollupConfig;
use base_common_rpc_types_engine::BasePayloadAttributes;
use base_proof_mpt::TrieHinter;
use evm2::{
    Evm, ExecutionConfig, PendingState, Version,
    block::{BlockState, bundle_state::BundleRetention},
    evm::{CacheDB, Db},
};

use crate::{EvmFactory, ExecutorError, ExecutorResult, TrieDB, TrieDBError, TrieDBProvider};

/// Stateless Base L2 block builder that derives state from trie proofs during execution.
///
/// The [`StatelessL2Builder`] is a specialized block execution engine designed for fault proof
/// systems and stateless verification. Instead of maintaining full L2 state, it dynamically
/// retrieves required state data from a [`TrieDB`] backed by Merkle proofs and witnesses.
///
/// # Type Parameters
///
/// * `P` - Trie database provider implementing [`TrieDBProvider`]
/// * `H` - Trie hinter implementing [`TrieHinter`] for state access optimization
/// * `Evm` - EVM factory implementing [`EvmFactory`] for execution environment creation
#[derive(Debug)]
pub struct StatelessL2Builder<'a, P, H, Evm>
where
    P: TrieDBProvider,
    H: TrieHinter,
    Evm: EvmFactory,
{
    /// The rollup configuration containing chain parameters and activation heights.
    pub(crate) config: &'a RollupConfig,
    /// The trie database providing stateless access to L2 state via Merkle proofs. Its parent
    /// block header is the last block this builder built, or the header it was created with.
    pub(crate) trie_db: TrieDB<P, H>,
    /// The block executor factory for creating Base execution environments.
    pub(crate) factory: Evm,
}

impl<P, H, Evm> StatelessL2Builder<'_, P, H, Evm>
where
    P: TrieDBProvider,
    H: TrieHinter,
    Evm: EvmFactory,
{
    /// Returns the sealed header of the last block built, or the initial parent header if no block
    /// has been built yet.
    pub const fn parent_block_header(&self) -> &Sealed<Header> {
        self.trie_db.parent_block_header()
    }
}

impl<'a, P, H, Evm> StatelessL2Builder<'a, P, H, Evm>
where
    P: TrieDBProvider + Debug,
    H: TrieHinter + Debug,
    Evm: EvmFactory,
{
    /// Creates a new stateless L2 block builder instance.
    ///
    /// Initializes the builder with the necessary components for stateless block execution
    /// including the trie database, execution factory, and rollup configuration.
    ///
    /// # Arguments
    /// * `config` - Rollup configuration with chain parameters and activation heights
    /// * `evm_factory` - EVM factory for creating execution environments
    /// * `provider` - Trie database provider for state access
    /// * `hinter` - Trie hinter for optimizing state access patterns
    /// * `parent_header` - Sealed header of the parent block to build upon
    pub fn new(
        config: &'a RollupConfig,
        evm_factory: Evm,
        provider: P,
        hinter: H,
        parent_header: Sealed<Header>,
    ) -> Self {
        let trie_db = TrieDB::new(parent_header, provider, hinter);
        Self { config, trie_db, factory: evm_factory }
    }

    /// Builds and executes a new L2 block using the provided payload attributes.
    ///
    /// This method performs the complete block building and execution process in a stateless
    /// manner, dynamically retrieving required state data via the trie database and producing
    /// a fully executed block with receipts and state commitments.
    ///
    /// If sealing fails after the trie has been mutated, the trie is reset back to
    /// [`Self::parent_block_header`] so the builder stays consistent with its parent header.
    ///
    /// # Arguments
    /// * `attrs` - Payload attributes containing transactions and block metadata
    ///
    /// # Returns
    /// * `Ok(BlockBuildingOutcome)` - Successfully built and executed block with receipts
    /// * `Err(ExecutorError)` - Block building or execution failure
    pub fn build_block(
        &mut self,
        attrs: BasePayloadAttributes,
    ) -> ExecutorResult<BlockBuildingOutcome> {
        if self.config.upgrades.base.deferred_state_root.is_some() {
            return Err(ExecutorError::DeferredStateRootUnsupported);
        }
        // Step 1. Set up the execution environment.
        let (base_fee_params, min_base_fee) = Self::active_base_fee_params(
            self.config,
            self.trie_db.parent_block_header(),
            attrs.payload_attributes.timestamp,
        )?;
        let spec = BaseSpecId::from_timestamp(self.config, attrs.payload_attributes.timestamp);
        let block_env = self.prepare_block_env(
            spec,
            self.trie_db.parent_block_header(),
            &attrs,
            &base_fee_params,
            min_base_fee,
        )?;
        let parent_hash = self.trie_db.parent_block_header().seal();

        // Send a payload witness hint to the host. This hint instructs the host to populate its
        // preimage store with the preimages required to statelessly execute this payload. Any
        // preimage the witness omits, such as bytecode, is fetched on demand during execution.
        self.trie_db
            .hinter
            .hint_execution_witness(parent_hash, &attrs)
            .map_err(|e| TrieDBError::Provider(e.to_string()))?;

        info!(
            target: "block_builder",
            block_number = %block_env.number,
            block_timestamp = %block_env.timestamp,
            block_gas_limit = %block_env.gas_limit,
            transactions = attrs.transactions.as_ref().map_or(0, |txs| txs.len()),
            "Beginning block building."
        );

        // Step 2. Create the executor, using the trie database.
        let mut version = Version::new(spec.into());
        version.chain_id = self.config.l2_chain_id.id();
        let evm = evm2::Evm::new_with_execution_config(
            ExecutionConfig::for_spec_and_version(spec, version),
            spec,
            block_env,
            BaseEvmTypes::tx_registry(spec),
            CacheDB::new(Db::new(&mut self.trie_db)),
            self.factory.precompiles(spec),
        );
        let ctx = BaseBlockExecutionCtx {
            parent_hash,
            parent_beacon_block_root: attrs.payload_attributes.parent_beacon_block_root,
            // This field is unused for individual block building jobs.
            extra_data: Default::default(),
        };
        let mut executor =
            BaseBlockExecutor::with_block_state(evm, ctx, ProofBlockState::default());

        // Step 3. Execute the block containing the transactions within the payload attributes.
        let transactions = attrs
            .recovered_transactions_with_encoded()
            .collect::<Result<Vec<_>, RecoveryError>>()
            .map_err(ExecutorError::Recovery)?;
        executor.apply_pre_execution()?;
        executor.apply_transition_hooks(self.config)?;
        for encoded in transactions {
            let (bytes, tx) = encoded.split();
            let tx = tx.map(|tx| BaseTxEnvelope::from_signed(tx, bytes));
            executor.execute_transaction(&tx)?;
        }
        let (_, ex_result, block_state) = executor.finish();

        info!(
            target: "block_builder",
            gas_used = ex_result.gas_used,
            gas_limit = %block_env.gas_limit,
            "Finished block building. Beginning sealing job."
        );

        // Step 4. Merge state transitions and seal the block. Reset the trie on failure so a
        // caller that reuses the builder does not observe partial state under the old header.
        let bundle = block_state.0.into_bundle_with_retention(BundleRetention::PlainState);
        let header = self
            .seal_block(&attrs, parent_hash, &block_env, &ex_result, bundle)
            .inspect_err(|_| self.trie_db.reset())?;

        info!(
            target: "block_builder",
            number = header.number,
            hash = ?header.seal(),
            state_root = ?header.state_root,
            transactions_root = ?header.transactions_root,
            receipts_root = ?header.receipts_root,
            "Sealed new block",
        );

        // Update the parent block hash in the state database, preparing for the next block.
        self.trie_db.set_parent_block_header(header.clone());
        Ok((header, ex_result).into())
    }
}

/// Adapts [`BlockState`] to [`BaseBlockState`] for stateless block building.
#[derive(Debug, Default)]
pub struct ProofBlockState(pub BlockState);

impl BaseBlockState for ProofBlockState {
    fn commit(&mut self, evm: &mut Evm<'_, BaseEvmTypes>, state: PendingState) {
        for changes in state.account_changes() {
            self.0.commit_account_changes(changes, None);
        }
        evm.state_mut().set_pending_state(state);
        evm.state_mut().commit_transaction();
    }
}

/// The outcome of a block building operation, returning the sealed block [`Header`] and the
/// [`BlockExecutionResult`].
#[derive(Debug, Clone)]
pub struct BlockBuildingOutcome {
    /// The block header.
    pub header: Sealed<Header>,
    /// The block execution result.
    pub execution_result: BlockExecutionResult,
}

impl From<(Sealed<Header>, BlockExecutionResult)> for BlockBuildingOutcome {
    fn from((header, execution_result): (Sealed<Header>, BlockExecutionResult)) -> Self {
        Self { header, execution_result }
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use alloy_consensus::Sealable;
    use alloy_eips::Encodable2718;
    use alloy_primitives::{Address, B256, TxKind, U256};
    use alloy_trie::EMPTY_ROOT_HASH;
    use base_common_consensus::{BaseTxEnvelope as ConsensusTxEnvelope, TxDeposit};
    use base_proof_mpt::NoopTrieHinter;
    use evm2::block::BundleState;

    use super::*;
    use crate::{BaseEvmFactory, NoopTrieDBProvider};

    /// A future configured fork fails closed before missing attributes, proofs, or hints.
    #[test]
    fn deferred_schedule_rejects_stateless_execution_before_trie_access() {
        let mut config = RollupConfig::default();
        config.upgrades.base.deferred_state_root = Some(u64::MAX);
        let mut builder = StatelessL2Builder::new(
            &config,
            BaseEvmFactory::default(),
            NoopTrieDBProvider,
            NoopTrieHinter,
            Header::default().seal_slow(),
        );
        assert!(
            matches!(
                builder.build_block(BasePayloadAttributes::default()),
                Err(ExecutorError::DeferredStateRootUnsupported)
            ),
            "configured deferred schedules must reject before interpreting missing payload fields or legacy proof state"
        );
    }

    #[test]
    fn test_failed_seal_resets_trie_db() {
        let mut config = RollupConfig::default();
        config.upgrades.isthmus_time = Some(1);

        let parent = Header {
            number: 0,
            state_root: EMPTY_ROOT_HASH,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1),
            ..Default::default()
        }
        .seal_slow();
        let mut builder = StatelessL2Builder::new(
            &config,
            BaseEvmFactory::default(),
            NoopTrieDBProvider,
            NoopTrieHinter,
            parent.clone(),
        );

        let deposit = ConsensusTxEnvelope::Deposit(
            TxDeposit {
                source_hash: B256::repeat_byte(1),
                from: Address::repeat_byte(1),
                to: TxKind::Call(Address::repeat_byte(2)),
                mint: 1,
                value: U256::ZERO,
                gas_limit: 21_000,
                is_system_transaction: false,
                input: Default::default(),
            }
            .seal_slow(),
        );
        let mut attrs = BasePayloadAttributes::default();
        attrs.payload_attributes.timestamp = 1;
        attrs.payload_attributes.parent_beacon_block_root = Some(B256::ZERO);
        attrs.gas_limit = Some(30_000_000);
        attrs.eip_1559_params = Some(Default::default());
        attrs.transactions = Some(vec![deposit.encoded_2718().into()]);

        // `seal_block` updates the trie with the minted balance, then fails looking up the absent
        // message passer account for the Isthmus withdrawals root.
        let err = builder.build_block(attrs).unwrap_err();
        assert!(
            matches!(err, ExecutorError::TrieDBError(TrieDBError::MissingAccountInfo)),
            "{err}"
        );
        assert_eq!(builder.parent_block_header().hash(), parent.hash());
        assert_eq!(builder.trie_db.state_root(&BundleState::default()).unwrap(), EMPTY_ROOT_HASH);
    }
}
