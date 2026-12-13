//! The chain the pool follows, over reth's in-memory chain and state providers.

use core::fmt;
use std::sync::Arc;

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, Bytes, U256};
use base_common_consensus::{BaseBlock, BasePrimitives};
use base_execution_chainspec::BaseChainSpec;
use base_mempool::{AccountState, CodeHash, StorageSlot};
use base_mempool_actor::{ChainBlock, ChainSource};
use base_mempool_check::{HeadError, State, StateError};
use reth_chain_state::{CanonStateSubscriptions, CanonicalInMemoryState};
use reth_chainspec::ChainSpecProvider;
use reth_provider::{
    ProviderError,
    providers::{BlockchainProvider, ProviderNodeTypes},
};
use reth_storage_api::{BlockReader, StateProviderBox, StateProviderFactory, TransactionVariant};
use revm::database::BundleState;
use tracing::error;

use crate::{ChainBlockError, RethBlock};

/// What the pool reads from a reth node: blocks, state at a block, the chain in memory and
/// its changes. reth exposes its in-memory chain only on [`BlockchainProvider`], the node's
/// provider, hence this trait.
pub trait RethProvider:
    StateProviderFactory
    + BlockReader<Block = BaseBlock>
    + CanonStateSubscriptions<Primitives = BasePrimitives>
    + ChainSpecProvider<ChainSpec = BaseChainSpec>
    + Clone
    + Sync
    + 'static
{
    /// The canonical blocks reth holds in memory, not yet persisted.
    fn canonical_in_memory_state(&self) -> CanonicalInMemoryState<BasePrimitives>;
}

impl<N> RethProvider for BlockchainProvider<N>
where
    N: ProviderNodeTypes<Primitives = BasePrimitives, ChainSpec = BaseChainSpec>,
{
    fn canonical_in_memory_state(&self) -> CanonicalInMemoryState<BasePrimitives> {
        Self::canonical_in_memory_state(self)
    }
}

/// Why the pool cannot start on the node.
#[derive(Debug, thiserror::Error)]
pub enum RethStartError {
    /// Reading the canonical head failed.
    #[error(transparent)]
    Provider(#[from] ProviderError),
    /// The node does not have its canonical head.
    #[error("the canonical head {0} is missing")]
    HeadMissing(B256),
    /// The canonical head is before Ecotone, or lacks the L1 fee scalars Ecotone initializes:
    /// the pool cannot price its rollup fees.
    #[error(
        "--mempool.mode on needs a canonical head at or after Ecotone with initialized L1 fee scalars (head {} {}); sync past Ecotone or start from a snapshot",
        .0.number,
        .0.hash
    )]
    BeforeEcotone(BlockNumHash),
    /// The canonical head does not convert.
    #[error(transparent)]
    Block(#[from] ChainBlockError),
    /// The pool's threads did not start.
    #[error(transparent)]
    Mempool(#[from] base_mempool_actor::StartError),
}

/// The canonical chain as reth holds it: the blocks in memory, converted on each request, and
/// state at any block through the provider.
///
/// After a restart reth holds no block in memory, so the head the pool starts at is read from
/// the database once, without its changes: the pool starts there and never applies them.
#[derive(Debug)]
pub struct RethChain<P> {
    provider: P,
    memory: CanonicalInMemoryState<BasePrimitives>,
    spec: Arc<BaseChainSpec>,
    start: Arc<ChainBlock>,
}

impl<P: RethProvider> RethChain<P> {
    /// The chain of the node behind `provider`, with its current canonical head to start at.
    pub fn new(provider: P) -> Result<Self, RethStartError> {
        let memory = provider.canonical_in_memory_state();
        let spec = provider.chain_spec();
        let head = memory.chain_info().best_hash;
        let block = provider
            .recovered_block(head.into(), TransactionVariant::WithHash)?
            .ok_or(RethStartError::HeadMissing(head))?;
        let start = match RethBlock::convert(&block, &BundleState::default(), &spec) {
            Ok(start) => Arc::new(start),
            Err(ChainBlockError::Head(HeadError::BedrockFees)) => {
                return Err(RethStartError::BeforeEcotone(block.num_hash()));
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Self { provider, memory, spec, start })
    }
}

impl<P: RethProvider> ChainSource for RethChain<P> {
    fn head(&self) -> B256 {
        self.memory.chain_info().best_hash
    }

    fn block(&self, hash: B256) -> Option<Arc<ChainBlock>> {
        let Some(state) = self.memory.state_by_hash(hash) else {
            return (hash == self.start.hash()).then(|| Arc::clone(&self.start));
        };
        let executed = state.block_ref();
        let bundle = &executed.execution_outcome().state;
        match RethBlock::convert(executed.recovered_block(), bundle, &self.spec) {
            Ok(block) => Some(Arc::new(block)),
            Err(error) => {
                error!(block = %hash, error = %error, "an executed block does not convert");
                None
            }
        }
    }

    fn state(&self, hash: B256) -> Result<Box<dyn State>, StateError> {
        let state = self.provider.state_by_block_hash(hash).map_err(|e| StateError(e.into()))?;
        Ok(Box::new(RethState(state)))
    }
}

/// The state at one block, read through a reth state provider.
pub struct RethState(pub StateProviderBox);

impl fmt::Debug for RethState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RethState").finish_non_exhaustive()
    }
}

impl State for RethState {
    fn account(&self, address: Address) -> Result<AccountState, StateError> {
        let account = self.0.basic_account(&address).map_err(|e| StateError(e.into()))?;
        Ok(account.map_or_else(AccountState::default, |account| AccountState {
            balance: account.balance,
            nonce: account.nonce,
            code_hash: CodeHash::new(account.bytecode_hash.unwrap_or_default()),
        }))
    }

    fn code(&self, address: Address) -> Result<Bytes, StateError> {
        let code = self.0.account_code(&address).map_err(|e| StateError(e.into()))?;
        Ok(code.map(|code| code.original_bytes()).unwrap_or_default())
    }

    fn storage(&self, slot: StorageSlot) -> Result<U256, StateError> {
        let value =
            self.0.storage(slot.address, slot.slot.into()).map_err(|e| StateError(e.into()))?;
        Ok(value.unwrap_or_default())
    }
}
