//! Archive range queries for `eth_getLogs` and `eth_feeHistory`, preserving reth's
//! `max_blocks_per_filter` and `max_logs_per_response` semantics across the archive/local split.

use alloy_consensus::BlockHeader;
use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{B256, U64};
use alloy_rpc_types_eth::{FeeHistory, Filter, FilterBlockOption};
use base_archive::{ArchiveDomain, ArchiveError, LogFilter};
use base_common_rpc_types::{BaseLogResponse, Transaction};
use base_execution_base_tx_rpc::TxBaseEthApiOverrideServer;
use futures::{StreamExt, TryStreamExt};
use jsonrpsee::{
    core::RpcResult,
    types::{ErrorObjectOwned, error::INVALID_PARAMS_CODE},
};
use reth_rpc_eth_api::{EngineEthFilter, EthApiServer, EthFilterApiServer, QueryLimits};
use reth_rpc_eth_types::{EthApiError, fee_history::calculate_reward_percentiles_for_block};
use tracing::debug;

use super::{ArchiveEth, ArchiveRpcBoundary, LocalEthApi};
use crate::{ArchiveConverter, ArchiveProvider};

/// Blocks per archive `eth_feeHistory` range chunk and concurrent chunks in flight.
pub const FEE_HISTORY_CHUNK: (u64, usize) = (32, 4);

impl<Eth, F, N, P> ArchiveEth<Eth, F, N, P>
where
    P: ArchiveProvider,
{
    /// Resolves a log filter block bound against the local node's view of tags.
    pub fn resolve(&self, bound: Option<BlockNumberOrTag>, best: u64) -> RpcResult<u64> {
        let Some(bound) = bound.filter(|b| !b.is_pending()) else { return Ok(best) };
        let bound = Self::normalize_tag(bound);
        Ok(self
            .provider
            .convert_block_number(bound)
            .map_err(|err| ErrorObjectOwned::from(EthApiError::from(err)))?
            .unwrap_or(best))
    }

    /// Converts a JSON-RPC [`Filter`] over `[from, to]` into an archive [`LogFilter`].
    pub fn log_filter(filter: &Filter, from: u64, to: u64) -> LogFilter {
        LogFilter {
            from,
            to,
            addresses: filter.address.iter().copied().collect(),
            topics: std::array::from_fn(|i| filter.topics[i].iter().copied().collect()),
        }
    }

    /// Reads archived logs of `filter` over `[from, to]`, enforcing optional combined `max_logs`.
    pub async fn archived_log_range(
        &self,
        filter: &Filter,
        from: u64,
        to: u64,
        cap: Option<(usize, u64, usize)>,
    ) -> RpcResult<Vec<BaseLogResponse>> {
        let log_filter = Self::log_filter(filter, from, to);
        let allowance = cap.map(|(max, _, held)| max.saturating_sub(held));
        let logs =
            self.archive.logs(&log_filter, allowance).await.map_err(|err| match (err, cap) {
                (ArchiveError::TooManyLogs { crossing, .. }, Some((max, query_from, _))) => {
                    ArchiveRpcBoundary::crossed_max_logs(max, query_from, crossing)
                }
                (err, _) => ArchiveRpcBoundary::error(err),
            })?;
        Ok(logs.iter().map(ArchiveConverter::log).collect())
    }

    /// Serves a `blockHash` log query from the archive, checking every returned log carries `hash`.
    pub async fn archived_hash_logs(
        &self,
        filter: &Filter,
        hash: B256,
        number: u64,
    ) -> RpcResult<Vec<BaseLogResponse>> {
        let logs = self.archived_log_range(filter, number, number, None).await?;
        if let Some(foreign) =
            logs.iter().find(|log| log.inner.block_hash != Some(hash)).map(|l| l.inner.block_hash)
        {
            return Err(ArchiveRpcBoundary::error(ArchiveError::unavailable(
                ArchiveDomain::BlockHash,
                format!("archived log of block {foreign:?} does not belong to {hash}"),
            )));
        }
        Ok(logs)
    }
}

impl<Eth, F, N, P> ArchiveEth<Eth, F, N, P>
where
    Eth: LocalEthApi,
    F: EngineEthFilter<BaseLogResponse> + EthFilterApiServer<Transaction, BaseLogResponse>,
    N: TxBaseEthApiOverrideServer,
    P: ArchiveProvider,
{
    /// Serves `eth_feeHistory` with reward `percentiles` across pruned archived blocks and
    /// retained local blocks (offloading local block/receipt reads onto the blocking pool), while
    /// preserving the node's reward block-count cap (`max_block_history`).
    pub async fn archived_fee_history(
        &self,
        block_count: U64,
        newest_block: BlockNumberOrTag,
        percentiles: Vec<f64>,
    ) -> RpcResult<FeeHistory> {
        let capped =
            U64::from(block_count.to::<u64>().min(self.fee_history_limits.max_block_history));
        let mut history = EthApiServer::fee_history(&self.eth, capped, newest_block, None).await?;
        let first = history.oldest_block;
        let last = first + history.gas_used_ratio.len() as u64;
        let first_local = self.fresh_retention().first_complete().clamp(first, last);
        let chunks = (first..first_local).step_by(FEE_HISTORY_CHUNK.0 as usize).map(|from| {
            let to = (from + FEE_HISTORY_CHUNK.0).min(first_local) - 1;
            let percentiles = &percentiles;
            async move {
                let blocks = self.archive.blocks_with_receipts(from, to).await?;
                Ok::<_, ArchiveError>(
                    blocks
                        .iter()
                        .map(|(header, body, receipts)| {
                            calculate_reward_percentiles_for_block(
                                percentiles,
                                header.base_fee_per_gas().unwrap_or_default(),
                                &body.transactions,
                                receipts,
                            )
                            .unwrap_or_default()
                        })
                        .collect::<Vec<_>>(),
                )
            }
        });
        let mut rewards: Vec<Vec<u128>> = futures::stream::iter(chunks)
            .buffered(FEE_HISTORY_CHUNK.1)
            .map_ok(|chunk| futures::stream::iter(chunk.into_iter().map(Ok)))
            .try_flatten()
            .try_collect()
            .await
            .map_err(ArchiveRpcBoundary::error)?;
        if first_local < last {
            let provider = self.provider.clone();
            let local_rewards = tokio::task::spawn_blocking(move || {
                let mut local = Vec::with_capacity((last - first_local) as usize);
                for number in first_local..last {
                    let block = provider.block_by_number(number);
                    let receipts = provider.receipts_by_block(number.into());
                    let (Ok(Some(block)), Ok(Some(receipts))) = (block, receipts) else {
                        return Err(ArchiveError::Local {
                            reason: format!("block {number} or its receipts are not on the node"),
                        });
                    };
                    local.push(
                        calculate_reward_percentiles_for_block(
                            &percentiles,
                            block.header.base_fee_per_gas().unwrap_or_default(),
                            &block.body.transactions,
                            &receipts,
                        )
                        .unwrap_or_default(),
                    );
                }
                Ok(local)
            })
            .await
            .map_err(|err| {
                ArchiveRpcBoundary::error(ArchiveError::Local {
                    reason: format!("fee history task failed: {err}"),
                })
            })?
            .map_err(ArchiveRpcBoundary::error)?;
            rewards.extend(local_rewards);
        }
        history.reward = Some(rewards);
        Ok(history)
    }

    /// Serves a range `eth_getLogs` split across pruned archived blocks and retained local
    /// blocks, honoring reth's max-blocks and max-logs limits with no gap.
    pub async fn archived_logs(&self, filter: Filter) -> RpcResult<Vec<BaseLogResponse>> {
        let best = self
            .provider
            .best_block_number()
            .map_err(|err| ErrorObjectOwned::from(EthApiError::from(err)))?;
        let FilterBlockOption::Range { from_block, to_block } = filter.block_option else {
            return Err(ErrorObjectOwned::owned(
                INVALID_PARAMS_CODE,
                "invalid block range params",
                None::<()>,
            ));
        };
        let (from, to) = (self.resolve(from_block, best)?, self.resolve(to_block, best)?);
        if from > to {
            return Err(ErrorObjectOwned::owned(
                INVALID_PARAMS_CODE,
                "invalid block range params",
                None::<()>,
            ));
        }
        if let Some(max) = self.limits.max_blocks_per_filter.filter(|max| to - from > *max) {
            return Err(ArchiveRpcBoundary::too_many_blocks(max));
        }
        let max_logs = self.limits.max_logs_per_response;
        let mut out = Vec::new();
        let mut archived_to = from.checked_sub(1);
        let mut first_local = self.fresh_retention().first_complete();
        for _ in 0..3 {
            let archive_from = archived_to.map_or(from, |n| n + 1);
            if archive_from < first_local && archive_from <= to {
                let archive_to = to.min(first_local - 1);
                let cap = max_logs.filter(|_| from != to).map(|max| (max, from, out.len()));
                out.extend(self.archived_log_range(&filter, archive_from, archive_to, cap).await?);
                ArchiveRpcBoundary::check_max_logs(max_logs, &out, from, to)?;
                archived_to = Some(archive_to);
            }
            if to < first_local {
                return Ok(out);
            }
            let local_from = from.max(first_local);
            let allowance = max_logs.map(|max| max.saturating_sub(out.len()));
            let local_filter = filter.clone().from_block(local_from).to_block(to);
            let limits =
                QueryLimits { max_blocks_per_filter: None, max_logs_per_response: allowance };
            match EngineEthFilter::logs(&self.filter, local_filter, limits).await {
                Ok(logs) => {
                    out.extend(logs);
                    ArchiveRpcBoundary::check_max_logs(max_logs, &out, from, to)?;
                    return Ok(out);
                }
                Err(err) if ArchiveRpcBoundary::is_pruned(&err) => {
                    let moved = self.fresh_retention().first_complete();
                    if moved <= first_local {
                        return Err(err);
                    }
                    debug!(
                        first_local,
                        moved, "node pruned further during query; extending archive"
                    );
                    first_local = moved;
                }
                Err(err) => {
                    let (Some(max), Some(suffix_retry)) =
                        (max_logs, ArchiveRpcBoundary::retry_to(&err))
                    else {
                        return Err(err);
                    };
                    if local_from == from {
                        return Err(err);
                    }
                    let crossing = if suffix_retry > local_from {
                        suffix_retry + 1
                    } else {
                        let first = filter.clone().from_block(local_from).to_block(local_from);
                        let logs =
                            EngineEthFilter::logs(&self.filter, first, QueryLimits::no_limits())
                                .await?;
                        if out.len() + logs.len() > max { local_from } else { local_from + 1 }
                    };
                    return Err(ArchiveRpcBoundary::too_many_logs(max, from, crossing - 1));
                }
            }
        }
        Err(ArchiveRpcBoundary::error(ArchiveError::unavailable(
            ArchiveDomain::Receipts,
            "the node kept pruning receipts during the query",
        )))
    }
}
