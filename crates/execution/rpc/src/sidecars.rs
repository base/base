//! Block-scoped sidecar retrieval. A derived block need not have retained sidecars.

use alloy_consensus::{BlockHeader, TxEip8141, transaction::TxHashRef};
use alloy_eips::{Typed2718, eip2718::Encodable2718};
use alloy_primitives::{B256, Bytes};
use base_protocol::{PqBatch, PqSidecars};
use futures::StreamExt;
use reth_chain_state::ForkChoiceSubscriptions;
use reth_jsonrpsee::proc_macros::rpc;
use reth_jsonrpsee_core::RpcResult;
use reth_jsonrpsee_types::ErrorObjectOwned;
use reth_storage_api::TransactionsProvider;

/// Optional enrichment of a block already available to the execution client.
#[rpc(server, namespace = "eth")]
pub trait PqSidecarApi {
    /// Ordered (transaction hash, concatenated per-frame records) pairs, or null if unavailable.
    #[method(name = "getPqSidecarsByBlockHash", blocking)]
    fn sidecars(&self, hash: B256) -> RpcResult<Option<Vec<(B256, Bytes)>>>;
}

/// Resolves membership from the local block, never an arbitrary caller-supplied list of IDs.
#[derive(Debug, Clone)]
pub struct PqSidecarRpc<P>(pub P);

impl<P: TransactionsProvider> PqSidecarRpc<P> {
    /// Keep a finalized tail for late readers. Never prune by age or by an unsafe height.
    pub async fn prune(provider: P)
    where
        P: ForkChoiceSubscriptions<Header: BlockHeader> + Clone + 'static,
    {
        const RETAIN: u64 = 256;
        const CHUNK: u64 = 64;
        let mut finalized = provider.finalized_block_stream();
        let mut next = 1;
        while let Some(head) = finalized.next().await {
            let through = head.number().saturating_sub(RETAIN);
            while next <= through {
                let end = (next + CHUNK - 1).min(through);
                let provider = provider.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let blocks = provider.transactions_by_block_range(next..=end).ok()?;
                    let ids = blocks
                        .into_iter()
                        .flatten()
                        .filter(|tx| tx.ty() == alloy_eips::eip2718::EIP8141_TX_TYPE_ID)
                        .map(|tx| *tx.tx_hash())
                        .collect::<Vec<_>>();
                    PqSidecars::current()?.prune(&ids).ok()
                })
                .await;
                if !matches!(result, Ok(Some(()))) {
                    tracing::warn!(next, end, "could not prune finalized PQ sidecars");
                    break;
                }
                next = end + 1;
            }
        }
    }
}

/// Explicit backfill from another node; never invoked by safe derivation.
#[rpc(server, namespace = "admin")]
pub trait PqSidecarAdmin {
    /// Import the complete sidecar set for a known block after local verification.
    #[method(name = "importPqSidecars", blocking)]
    fn import_sidecars(&self, hash: B256, records: Vec<(B256, Bytes)>) -> RpcResult<bool>;
}

impl<P: TransactionsProvider> PqSidecarRpc<P> {
    /// Resolve the canonical compact subsequence independently of any supplied sidecars.
    pub fn compact_transactions(&self, hash: B256) -> RpcResult<Option<Vec<TxEip8141>>> {
        let Some(txs) = self
            .0
            .transactions_by_block(hash.into())
            .map_err(|_| ErrorObjectOwned::owned(-32603, "block lookup failed", None::<()>))?
        else {
            return Ok(None);
        };
        Ok(Some(
            txs.iter()
                .filter(|tx| tx.ty() == alloy_eips::eip2718::EIP8141_TX_TYPE_ID)
                .filter_map(|tx| PqBatch::transaction(&tx.encoded_2718()))
                .collect(),
        ))
    }
}

impl<P: TransactionsProvider + Send + Sync + 'static> PqSidecarApiServer for PqSidecarRpc<P> {
    fn sidecars(&self, hash: B256) -> RpcResult<Option<Vec<(B256, Bytes)>>> {
        let Some(txs) = self.compact_transactions(hash)? else { return Ok(None) };
        let ids = txs.iter().map(TxEip8141::tx_hash).collect::<Vec<_>>();
        Ok(PqSidecars::local(&ids).map(|records| ids.into_iter().zip(records).collect()))
    }
}

impl<P: TransactionsProvider + Send + Sync + 'static> PqSidecarAdminServer for PqSidecarRpc<P> {
    fn import_sidecars(&self, hash: B256, records: Vec<(B256, Bytes)>) -> RpcResult<bool> {
        let Some(txs) = self.compact_transactions(hash)? else { return Ok(false) };
        if txs.is_empty() || records.len() != txs.len() {
            return Ok(false);
        }
        let mut data = Vec::with_capacity(txs.len() * PqSidecars::SIZE);
        for (tx, (id, bytes)) in txs.iter().zip(records) {
            if id != tx.tx_hash() || bytes.len() != PqSidecars::bundle_size(tx) {
                return Ok(false);
            }
            data.extend_from_slice(&bytes);
        }
        Ok(PqSidecars::receive(&txs, &data).is_some())
    }
}
