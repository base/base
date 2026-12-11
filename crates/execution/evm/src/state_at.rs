//! The block whose state an RPC call reads.

use alloy_primitives::B256;
use alloy_rpc_types_eth::BlockId;
use either::Either;
use reth_revm::{database::StateProviderDatabase, db::State};
use reth_rpc_eth_api::{
    FromEthApiError, RpcNodeCore,
    helpers::{Call, LoadState, SpawnBlocking},
};
use reth_rpc_eth_types::cache::db::StateCacheDb;
use reth_storage_api::{StateProvider, StateProviderBox, StateProviderFactory};

/// The block whose state an RPC call reads, as resolved with its EVM environment.
///
/// Reth's state helpers load a block hash from canonical history only, so an actual pending block,
/// which is not canonical yet, is kept apart: it loads the block with that exact hash, whether
/// still pending or since made canonical. A pending block replaced after the environment was read
/// fails the state lookup rather than pairing the environment with another block's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BaseStateAt {
    /// State selected by a block id, loaded by Reth's state helpers.
    Block(BlockId),
    /// State of the actual pending block with this hash.
    ActualPending(B256),
}

impl BaseStateAt {
    /// Returns the block id Reth's state helpers load for this state.
    ///
    /// An actual pending block maps back to the `pending` tag, which may resolve to a newer pending
    /// block or to latest by the time its state is read.
    pub const fn block_id(self) -> BlockId {
        match self {
            Self::Block(id) => id,
            Self::ActualPending(_) => BlockId::pending(),
        }
    }

    /// Returns this state's provider. Call it from a blocking IO task.
    pub async fn state<Eth>(self, eth: &Eth) -> Result<StateProviderBox, Eth::Error>
    where
        Eth: LoadState + SpawnBlocking,
    {
        match self {
            Self::Block(id) => eth.state_at_block_id(id).await,
            Self::ActualPending(hash) => {
                eth.provider().state_by_block_hash(hash).map_err(Eth::Error::from_eth_err)
            }
        }
    }

    /// Runs `f` with this state on a blocking IO task, like [`Call::spawn_with_state_at_block`].
    pub fn spawn_with_state<Eth, F, R>(
        self,
        eth: &Eth,
        f: F,
    ) -> impl Future<Output = Result<R, Eth::Error>> + Send
    where
        Eth: Call,
        F: FnOnce(Eth, StateCacheDb) -> Result<R, Eth::Error> + Send + 'static,
        R: Send + 'static,
    {
        match self {
            Self::Block(id) => Either::Left(eth.spawn_with_state_at_block(id, f)),
            Self::ActualPending(hash) => Either::Right(eth.spawn_blocking_io(move |this| {
                let state = RpcNodeCore::provider(&this)
                    .state_by_block_hash(hash)
                    .map_err(Eth::Error::from_eth_err)?;
                let db = State::builder()
                    .with_database(StateProviderDatabase::new(state.into_evm_state_provider()))
                    .build();
                f(this, db)
            })),
        }
    }
}
