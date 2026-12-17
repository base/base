//! SP1 dry-run proof requests for safe L2 block ranges.

use std::{
    num::NonZeroU64,
    ops::RangeInclusive,
    time::{Duration, Instant},
};

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::B256;
use base_consensus_rpc::RollupNodeApiClient;
use base_prover_service_client::{ProofRequesterClient, ProverServiceClientConfig};
use base_prover_service_protocol::{
    ExecutionStats, GetProofRequest, GetProofResponse, ProofRequest, ProofRequestKind, ProofResult,
    ProofStatus, ProveBlockRangeRequest, ZkBackend, ZkProofRequest, ZkVm,
};
use eyre::{Result, WrapErr, ensure, eyre};
use jsonrpsee::http_client::{HttpClient, HttpClientBuilder};
use tokio::time::{sleep, timeout};
use url::Url;
use uuid::Uuid;

/// Receives progress while [`ZkDryRun`] waits for safe L2 and polls proof jobs.
///
/// Every method defaults to doing nothing; `()` ignores all progress.
pub trait ZkDryRunProgress {
    /// Reports the current safe L2 block while waiting for `target_block`.
    fn safe_l2_progress(&self, _safe_block: u64, _target_block: u64) {}

    /// Reports that the prover accepted a proof request.
    fn proof_requested(&self, _session_id: &str, _start_block: u64, _blocks: u64) {}

    /// Reports the proof job status after each poll.
    fn proof_progress(&self, _status: &ProofStatus, _elapsed: Duration) {}
}

impl ZkDryRunProgress for () {}

/// Timing for waiting on safe L2 blocks and dry-run proof jobs.
#[derive(Clone, Copy, Debug)]
pub struct ZkDryRunConfig {
    /// Timeout for the target block to become safe.
    pub safe_l2_timeout: Duration,
    /// Polling interval while waiting for safe L2.
    pub safe_l2_poll_interval: Duration,
    /// Timeout for the dry-run proof job.
    pub proof_timeout: Duration,
    /// Polling interval while waiting for proof completion.
    pub proof_poll_interval: Duration,
}

impl Default for ZkDryRunConfig {
    fn default() -> Self {
        Self {
            safe_l2_timeout: Duration::from_secs(120),
            safe_l2_poll_interval: Duration::from_millis(500),
            proof_timeout: Duration::from_secs(15 * 60),
            proof_poll_interval: Duration::from_secs(2),
        }
    }
}

/// Requests SP1 dry-run proofs, which report execution stats without proving, for L2 blocks
/// once a rollup node reports them safe.
#[derive(Debug)]
pub struct ZkDryRun {
    rollup: HttpClient,
    config: ZkDryRunConfig,
}

impl ZkDryRun {
    /// Request timeout for prover-service calls.
    pub const PROVER_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

    /// Connects to the rollup node RPC used to observe safe L2 progress.
    pub fn new(rollup_rpc_url: &Url, config: ZkDryRunConfig) -> Result<Self> {
        let rollup = HttpClientBuilder::default()
            .build(rollup_rpc_url.as_str())
            .wrap_err("Failed to build rollup RPC client")?;
        Ok(Self { rollup, config })
    }

    /// Waits until `block_number` is safe and has an output root, then returns the rollup node's
    /// L1 head.
    ///
    /// Proofs pin this L1 head rather than finalized L1, because local L1 finality lags the
    /// batches that made the block safe.
    pub async fn wait_for_safe_l2(
        &self,
        block_number: u64,
        progress: &impl ZkDryRunProgress,
    ) -> Result<B256> {
        let wait = timeout(self.config.safe_l2_timeout, async {
            loop {
                let status = self.rollup.sync_status().await?;
                progress.safe_l2_progress(status.safe_l2.block_info.number, block_number);
                if status.safe_l2.block_info.number >= block_number {
                    // The output's sync status is sampled after the block is safe and output-backed.
                    let output =
                        self.rollup.output_at_block(BlockNumberOrTag::Number(block_number)).await?;
                    return Ok::<_, eyre::Error>(output.sync_status.head_l1.hash);
                }
                sleep(self.config.safe_l2_poll_interval).await;
            }
        })
        .await;
        if let Ok(result) = wait {
            return result;
        }
        let status = self.rollup.sync_status().await.wrap_err_with(|| {
            format!(
                "timed out waiting for block {block_number} to become safe; also failed to fetch \
                 last sync status"
            )
        })?;
        Err(eyre!(
            "timed out waiting for block {block_number} to become safe (safe_l2={}, unsafe_l2={})",
            status.safe_l2.block_info.number,
            status.unsafe_l2.block_info.number
        ))
    }

    /// Dry-run proves `blocks` against `l1_head` and returns the guest's execution stats.
    pub async fn prove_block_range(
        &self,
        prover_url: &Url,
        blocks: RangeInclusive<u64>,
        l1_head: B256,
        session_prefix: &str,
        progress: &impl ZkDryRunProgress,
    ) -> Result<ExecutionStats> {
        let (first, last) = (*blocks.start(), *blocks.end());
        ensure!(last >= first, "invalid block range: {first}..={last}");
        let start_block_number =
            first.checked_sub(1).ok_or_else(|| eyre!("cannot prove the genesis block"))?;
        let number_of_blocks_to_prove = last - first + 1;
        // The range is not a dispute game, so commit only its final output root.
        let intermediate_block_interval = NonZeroU64::new(number_of_blocks_to_prove)
            .ok_or_else(|| eyre!("block range is empty"))?;

        let client = ProofRequesterClient::connect(
            &ProverServiceClientConfig::new(prover_url.as_str())
                .with_request_timeout(Self::PROVER_REQUEST_TIMEOUT),
        )?;
        let response = client
            .prove_block_range(ProveBlockRangeRequest {
                proof: ProofRequest {
                    session_id: format!("{session_prefix}-{}", Uuid::new_v4()),
                    request: ProofRequestKind::Compressed(ZkProofRequest {
                        start_block_number,
                        number_of_blocks_to_prove,
                        sequence_window: None,
                        l1_head: Some(l1_head),
                        schedule_l2_block_number: None,
                        intermediate_block_interval,
                        zk_vm: ZkVm::Sp1,
                        zk_backend: ZkBackend::DryRun,
                    }),
                },
                retry_failed: true,
            })
            .await?;
        progress.proof_requested(
            &response.session_id,
            start_block_number,
            number_of_blocks_to_prove,
        );

        self.poll_execution_stats(&client, &response.session_id, progress).await
    }

    /// Polls a dry-run proof job until it returns execution stats or times out.
    async fn poll_execution_stats(
        &self,
        client: &ProofRequesterClient,
        session_id: &str,
        progress: &impl ZkDryRunProgress,
    ) -> Result<ExecutionStats> {
        let request = GetProofRequest { session_id: session_id.to_owned() };
        let poll = timeout(self.config.proof_timeout, async {
            let start = Instant::now();
            loop {
                let response = client.get_proof(request.clone()).await?;
                progress.proof_progress(&response.status, start.elapsed());
                match response.status {
                    ProofStatus::Succeeded => {
                        return Self::execution_stats(session_id, response);
                    }
                    ProofStatus::Failed => {
                        return Err(eyre!(
                            "proof request failed: {}",
                            response.error_message.as_deref().unwrap_or("missing error message")
                        ));
                    }
                    _ => sleep(self.config.proof_poll_interval).await,
                }
            }
        })
        .await;
        if let Ok(result) = poll {
            return result;
        }
        let last = client.get_proof(request).await.wrap_err_with(|| {
            format!(
                "timed out waiting for proof request {session_id}; also failed to fetch last status"
            )
        })?;
        Err(eyre!(
            "timed out waiting for proof request {session_id} (status={:?}, error={})",
            last.status,
            last.error_message.as_deref().unwrap_or("none")
        ))
    }

    /// Extracts dry-run execution stats from a successful compressed proof response.
    fn execution_stats(session_id: &str, response: GetProofResponse) -> Result<ExecutionStats> {
        match response.result {
            Some(ProofResult::Compressed(result)) => result.execution_stats.ok_or_else(|| {
                eyre!(
                    "dry-run prover response for request {session_id} did not include execution_stats"
                )
            }),
            Some(ProofResult::SnarkPlonk(_)) => Err(eyre!(
                "dry-run prover response for request {session_id} returned snark_plonk result"
            )),
            Some(ProofResult::Tee(_)) => {
                Err(eyre!("dry-run prover response for request {session_id} returned tee result"))
            }
            None => Err(eyre!(
                "dry-run prover response for request {session_id} did not include a result"
            )),
        }
    }
}
