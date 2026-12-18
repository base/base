//! Pending reads and admin pool operations from the mempool, on a node that runs it `on`.

use alloy_consensus::transaction::Recovered;
use alloy_eips::BlockId;
use alloy_primitives::{Address, B256, TxHash, U256, map::HashSet};
use base_common_chains::Upgrades;
use base_common_consensus::BasePooledTransaction;
use base_common_rpc_types::BaseRpcTypes;
use base_execution_base_tx_rpc::{ChannelNonceReader, TxBaseEverestGate};
use base_mempool_actor::{Discard, Mempool};
use jsonrpsee::{
    core::{RpcResult, async_trait},
    proc_macros::rpc,
    types::{ErrorCode, ErrorObjectOwned},
};
use reth_chainspec::ChainSpecProvider;
use reth_rpc_eth_api::{
    RpcNodeCore, RpcTransaction,
    helpers::{EthState, EthTransactions, FullEthApi},
};
use reth_rpc_eth_types::TransactionSource;
use reth_storage_api::{BlockReaderIdExt, ProviderTx};
use tracing::info;

use crate::{AdminTxPoolApiServer, Status, TransactionStatusApiServer, TransactionStatusResponse};

/// The `eth` reads that need the pool. A node running the mempool `on` closes its own pool, so
/// these replace reth's methods there, and answer from the mempool.
#[rpc(server, namespace = "eth")]
pub trait MempoolEthApi {
    /// At `pending`, the account's nonce at the latest block plus its pooled transactions that
    /// follow it without a gap, Ready or Parked. A Base transaction on a nonzero nonce key takes
    /// no account nonce, so it does not count. Any other block is answered as reth does.
    ///
    /// A nonzero `nonce_key` (a Base transaction nonce channel) answers the channel's nonce in
    /// the state at `block`, as an RPC node does, after the Base transaction upgrade only, and
    /// pooled transactions do not count. The maximum key, nonceless, has no nonce and is
    /// refused.
    #[method(name = "getTransactionCount")]
    async fn transaction_count(
        &self,
        address: Address,
        block: Option<BlockId>,
        nonce_key: Option<U256>,
    ) -> RpcResult<U256>;

    /// The transaction as reth finds it in a block, or else as the mempool holds it, pending.
    #[method(name = "getTransactionByHash")]
    async fn transaction_by_hash(
        &self,
        hash: B256,
    ) -> RpcResult<Option<RpcTransaction<BaseRpcTypes>>>;
}

/// `admin_clearTxpool`, which reth serves from the node's own pool. A node running the mempool
/// `on` serves it from the mempool instead, on the transports that serve the admin module.
#[rpc(server, namespace = "admin")]
pub trait MempoolClearTxpoolApi {
    /// Drops every pooled transaction and returns how many it dropped.
    #[method(name = "clearTxpool")]
    async fn clear_txpool(&self) -> RpcResult<u64>;
}

/// The admin pool operations of a node running the mempool `on`, on the mempool:
/// [`AdminTxPoolApiServer`] and [`MempoolClearTxpoolApiServer`].
#[derive(Debug, Clone)]
pub struct MempoolAdmin {
    mempool: Mempool,
}

impl MempoolAdmin {
    /// Drops from `mempool`.
    pub const fn new(mempool: Mempool) -> Self {
        Self { mempool }
    }

    /// Drops `target` and returns the hashes the mempool removed, or an internal error once it
    /// stopped.
    async fn discard(&self, target: Discard) -> RpcResult<Vec<TxHash>> {
        self.mempool.discard(target).await.ok_or_else(|| {
            ErrorObjectOwned::owned(ErrorCode::InternalError.code(), "mempool stopped", None::<()>)
        })
    }
}

#[async_trait]
impl AdminTxPoolApiServer for MempoolAdmin {
    async fn drop_sender_transactions(&self, sender: Address) -> RpcResult<Vec<TxHash>> {
        let hashes = self.discard(Discard::Sender(sender)).await?;
        info!(sender = %sender, count = hashes.len(), "dropped transactions by sender");
        Ok(hashes)
    }

    async fn drop_transaction(&self, tx_hash: TxHash) -> RpcResult<bool> {
        let removed = !self.discard(Discard::Tx(tx_hash)).await?.is_empty();
        info!(tx_hash = %tx_hash, removed = removed, "dropped transaction");
        Ok(removed)
    }
}

#[async_trait]
impl MempoolClearTxpoolApiServer for MempoolAdmin {
    async fn clear_txpool(&self) -> RpcResult<u64> {
        let count = self.discard(Discard::All).await?.len() as u64;
        info!(count = count, "cleared transaction pool");
        Ok(count)
    }
}

/// The pool reads of a node running the mempool `on`: [`MempoolEthApiServer`] and
/// [`TransactionStatusApiServer`].
#[derive(Debug, Clone)]
pub struct MempoolReads<Eth> {
    eth: Eth,
    mempool: Mempool,
}

impl<Eth> MempoolReads<Eth> {
    /// Reads `mempool`, and `eth` for what it does not hold.
    pub const fn new(eth: Eth, mempool: Mempool) -> Self {
        Self { eth, mempool }
    }
}

#[async_trait]
impl<Eth> MempoolEthApiServer for MempoolReads<Eth>
where
    Eth: FullEthApi<NetworkTypes = BaseRpcTypes> + Send + Sync + 'static,
    ProviderTx<<Eth as RpcNodeCore>::Provider>: From<BasePooledTransaction>,
    <Eth as RpcNodeCore>::Provider: ChainSpecProvider + BlockReaderIdExt,
    <<Eth as RpcNodeCore>::Provider as ChainSpecProvider>::ChainSpec: Upgrades,
    ErrorObjectOwned: From<Eth::Error>,
{
    async fn transaction_count(
        &self,
        address: Address,
        block: Option<BlockId>,
        nonce_key: Option<U256>,
    ) -> RpcResult<U256> {
        let block = block.unwrap_or_default();
        if let Some(key) = nonce_key.filter(|key| !key.is_zero()) {
            TxBaseEverestGate::check(&self.eth, block)?;
            return ChannelNonceReader::read(&self.eth, address, key, block, None).await;
        }
        if !block.is_pending() {
            return EthState::transaction_count(&self.eth, address, Some(block))
                .await
                .map_err(Into::into);
        }
        let mined = EthState::transaction_count(&self.eth, address, Some(BlockId::latest()))
            .await
            .map_err(Into::into)?;
        let pooled: HashSet<u64> = self
            .mempool
            .by_sender(address)
            .iter()
            .filter_map(|record| record.tx.account_nonce())
            .collect();
        let mut next = mined.saturating_to::<u64>();
        while pooled.contains(&next) {
            next += 1;
        }
        Ok(U256::from(next))
    }

    async fn transaction_by_hash(
        &self,
        hash: B256,
    ) -> RpcResult<Option<RpcTransaction<BaseRpcTypes>>> {
        let source = match EthTransactions::transaction_by_hash(&self.eth, hash)
            .await
            .map_err(Into::into)?
        {
            Some(source) => source,
            None => match self.mempool.get(&hash) {
                Some(record) => TransactionSource::Pool(Recovered::new_unchecked(
                    record.tx.tx().clone().into(),
                    record.tx.sender(),
                )),
                None => return Ok(None),
            },
        };
        let tx = source.into_transaction(self.eth.converter()).map_err(Eth::Error::from);
        Ok(Some(tx.map_err(Into::into)?))
    }
}

#[async_trait]
impl<Eth: Send + Sync + 'static> TransactionStatusApiServer for MempoolReads<Eth> {
    async fn transaction_status(&self, tx_hash: TxHash) -> RpcResult<TransactionStatusResponse> {
        let status =
            if self.mempool.get(&tx_hash).is_some() { Status::Known } else { Status::Unknown };
        Ok(TransactionStatusResponse { status })
    }
}
