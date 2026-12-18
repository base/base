//! Stateless Base L2 block builder implementation.
//!
//! The [`StatelessL2Builder`] provides a complete block building and execution engine
//! for Base L2 chains that operates in a stateless manner, pulling required state
//! data from a [`TrieDB`] during execution rather than maintaining full state.

use alloc::{string::ToString, vec::Vec};
use core::fmt::Debug;

use alloy_consensus::{Header, Sealed, crypto::RecoveryError};
use base_common_evm2::{
    BaseBlockExecutionCtx, BaseBlockExecutor, BaseEvmTypes, BaseSpecId, BaseTxEnvelope,
    BlockExecutionResult, L1BlockInfo,
};
use base_common_genesis::RollupConfig;
use base_common_rpc_types_engine::BasePayloadAttributes;
use base_proof_mpt::TrieHinter;
use evm2::{ExecutionConfig, Version, evm::Db, registry::HandlerError};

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
    /// The trie database providing stateless access to L2 state via Merkle proofs.
    pub(crate) trie_db: TrieDB<P, H>,
    /// The block executor factory for creating Base execution environments.
    pub(crate) factory: Evm,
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

        // Attempt to send a payload witness hint to the host. This hint instructs the host to
        // populate its preimage store with the preimages required to statelessly execute
        // this payload. This feature is experimental, so if the hint fails, we continue
        // without it and fall back on on-demand preimage fetching for execution.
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
        #[cfg(feature = "devnet-pq")]
        if version.chain_id == base_common_consensus::PqAuth::CHAIN
            && spec.upgrade() == base_common_evm2::BaseUpgrade::Zenith
        {
            version.features.insert(evm2::EvmFeatures::FRAME_PROOF_PLACEHOLDERS);
        }
        let evm = evm2::Evm::new_with_execution_config(
            ExecutionConfig::for_spec_and_version(spec, version),
            spec,
            block_env,
            BaseEvmTypes::tx_registry(spec),
            Db::new(&mut self.trie_db),
            self.factory.precompiles(spec),
        );
        let ctx = BaseBlockExecutionCtx {
            parent_hash,
            parent_beacon_block_root: attrs.payload_attributes.parent_beacon_block_root,
            // This field is unused for individual block building jobs.
            extra_data: Default::default(),
        };
        let mut executor = BaseBlockExecutor::new(evm, ctx);

        // Step 3. Execute the block containing the transactions within the payload attributes.
        let transactions = attrs
            .recovered_transactions_with_encoded()
            .collect::<Result<Vec<_>, RecoveryError>>()
            .map_err(ExecutorError::Recovery)?;
        executor.apply_pre_execution()?;
        executor.apply_transition_hooks(&self.config.upgrades)?;
        let mut fees_loaded = false;
        for encoded in transactions {
            let (bytes, tx) = encoded.split();
            let tx = tx.map(|tx| BaseTxEnvelope::from_encoded(&tx, bytes));
            if !tx.is_deposit() && !fees_loaded {
                L1BlockInfo::refresh(executor.evm_mut()).map_err(HandlerError::from)?;
                fees_loaded = true;
            }
            executor.execute_transaction(&tx)?;
        }
        let (_, ex_result, changes) = executor.finish();

        info!(
            target: "block_builder",
            gas_used = ex_result.gas_used,
            gas_limit = %block_env.gas_limit,
            "Finished block building. Beginning sealing job."
        );

        // Step 4. Merge state transitions and seal the block.
        let bundle = self.trie_db.bundle(&changes)?;
        let header = self.seal_block(&attrs, parent_hash, &block_env, &ex_result, bundle)?;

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
