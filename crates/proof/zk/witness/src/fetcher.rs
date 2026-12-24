use std::{
    collections::{HashMap, HashSet},
    fmt,
    num::NonZeroU64,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use alloy_consensus::{EMPTY_ROOT_HASH, Header};
use alloy_eips::BlockId;
use alloy_genesis::ChainConfig;
use alloy_primitives::{Address, B256, keccak256};
use alloy_provider::{
    Provider, ProviderBuilder, RootProvider, network::primitives::HeaderResponse,
};
use alloy_rpc_client::RpcClient;
use alloy_sol_types::SolValue;
use alloy_transport::{
    TransportError,
    layers::{RateLimitRetryPolicy, RetryBackoffLayer, RetryPolicy},
};
use alloy_transport_http::{
    Http,
    reqwest::{self, Client, Url, header::CONTENT_TYPE},
};
use anyhow::{Context, Result, bail};
use base_common_consensus::Predeploys;
use base_common_genesis::{BaseFeature, RollupConfig};
use base_common_network::Base;
use base_proof_host::HostConfig;
use base_proof_zk_utils::boot::BootInfoStruct;
use serde_json::{Value, json};

use crate::L2Output;

/// TCP/TLS connect timeout for outbound RPC HTTP requests.
pub const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Per-request timeout for outbound RPC HTTP requests.
pub const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum number of retry attempts after an initial transient RPC failure.
pub const RPC_MAX_RETRIES: u32 = 3;
/// Initial exponential backoff delay between transient RPC retries.
pub const RPC_INITIAL_BACKOFF: Duration = Duration::from_millis(200);
/// Compute-unit budget per second for Alloy's [`RetryBackoffLayer`].
pub const RPC_COMPUTE_UNITS_PER_SECOND: u64 = 100;

/// Returns `true` when an HTTP status code represents a transient failure safe to retry.
pub const fn is_retryable_http_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502..=599)
}

/// Returns `true` when a `reqwest` transport error is transient and safe to retry.
pub fn is_retryable_reqwest_error(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect() || error.is_request() || error.is_body()
}

/// Retry policy for idempotent read-only L1/L2 RPC calls.
///
/// Retries request timeouts, rate limits, server/proxy 5xx responses other than 501,
/// dropped backends, and transient HTTP client transport failures.
#[derive(Debug, Clone, Copy, Default)]
pub struct RpcRetryPolicy;

impl RetryPolicy for RpcRetryPolicy {
    fn should_retry(&self, error: &TransportError) -> bool {
        let Some(kind) = error.as_transport_err() else {
            return RateLimitRetryPolicy::default().should_retry(error);
        };
        if let Some(http) = kind.as_http_error() {
            return is_retryable_http_status(http.status);
        }
        RateLimitRetryPolicy::default().should_retry(error)
            || kind.is_backend_gone()
            || kind
                .as_custom()
                .and_then(|err| err.downcast_ref::<reqwest::Error>())
                .is_some_and(is_retryable_reqwest_error)
    }

    fn backoff_hint(&self, error: &TransportError) -> Option<Duration> {
        RateLimitRetryPolicy::default().backoff_hint(error)
    }
}

/// Fetches L1/L2 chain data and constructs host arguments for ZK witness generation.
#[derive(Clone)]
pub struct OPSuccinctDataFetcher {
    /// RPC endpoint configuration.
    pub rpc_config: RPCConfig,
    /// Shared HTTP client with explicit connect and request timeouts.
    pub http_client: Client,
    /// L1 RPC provider.
    pub l1_provider: Arc<RootProvider>,
    /// L2 RPC provider.
    pub l2_provider: Arc<RootProvider<Base>>,
    /// Optional rollup config held in memory.
    pub rollup_config: Option<RollupConfig>,
    /// Optional L1 chain config held in memory.
    pub l1_config: Option<ChainConfig>,
}

impl fmt::Debug for OPSuccinctDataFetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OPSuccinctDataFetcher").finish_non_exhaustive()
    }
}

/// RPC endpoint URLs for L1 and L2.
#[derive(Debug, Clone)]
pub struct RPCConfig {
    /// L1 execution RPC URL.
    pub l1_rpc: Url,
    /// L1 beacon RPC URL (optional).
    pub l1_beacon_rpc: Option<Url>,
    /// L2 execution RPC URL.
    pub l2_rpc: Url,
    /// L2 consensus node RPC URL.
    pub l2_node_rpc: Url,
}

impl OPSuccinctDataFetcher {
    /// Build a shared HTTP client with explicit connect and request timeouts.
    pub fn build_http_client() -> Result<Client> {
        Client::builder()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .timeout(HTTP_REQUEST_TIMEOUT)
            .build()
            .context("building shared RPC HTTP client")
    }

    fn build_rpc_client(http_client: Client, url: Url) -> RpcClient {
        let retry_layer = RetryBackoffLayer::new_with_policy(
            RPC_MAX_RETRIES,
            RPC_INITIAL_BACKOFF.as_millis() as u64,
            RPC_COMPUTE_UNITS_PER_SECOND,
            RpcRetryPolicy,
        );
        let transport = Http::with_client(http_client, url);
        RpcClient::builder().layer(retry_layer).transport(transport, false)
    }

    /// Initialize the fetcher with an explicit [`RPCConfig`], loading rollup and L1 configs into
    /// memory without touching the local filesystem.
    pub async fn from_rpc_config_with_rollup_config(rpc_config: RPCConfig) -> Result<Self> {
        let http_client = Self::build_http_client()?;
        let l1_provider = Arc::new(ProviderBuilder::default().connect_client(
            Self::build_rpc_client(http_client.clone(), rpc_config.l1_rpc.clone()),
        ));
        let l2_provider = Arc::new(ProviderBuilder::default().connect_client(
            Self::build_rpc_client(http_client.clone(), rpc_config.l2_rpc.clone()),
        ));

        let rollup_config: RollupConfig = Self::fetch_rpc_data(
            &http_client,
            &rpc_config.l2_node_rpc,
            "optimism_rollupConfig",
            vec![],
        )
        .await?;

        // Warn if the chain is pre-Holocene, as derivation is significantly slower.
        let unix_timestamp =
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        if !rollup_config
            .is_feature_active_cascading(BaseFeature::StrictDerivationOrdering, unix_timestamp)
        {
            tracing::warn!(
                l2_chain_id = %rollup_config.l2_chain_id,
                "chain is not using Holocene upgrade; derivation will be significantly slower"
            );
        }

        let l1_config = Self::resolve_l1_config(rollup_config.l1_chain_id)?;

        Ok(Self {
            rpc_config,
            http_client,
            l1_provider,
            l2_provider,
            rollup_config: Some(rollup_config),
            l1_config: Some(l1_config),
        })
    }

    fn resolve_l1_config(l1_chain_id: u64) -> Result<ChainConfig> {
        base_common_chains::L1_CONFIGS.get(&l1_chain_id).cloned().ok_or_else(|| {
            anyhow::anyhow!("No built-in L1 config exists for chain ID {l1_chain_id}")
        })
    }

    /// Fetch an L1 block header by ID.
    pub async fn get_l1_header(&self, block_id: BlockId) -> Result<Header> {
        let block = self.l1_provider.get_block(block_id).await?;

        if let Some(block) = block {
            Ok(block.header.inner)
        } else {
            bail!("Failed to get L1 header for block {block_id}");
        }
    }

    async fn fetch_rpc_data<T>(
        http_client: &Client,
        url: &Url,
        method: &str,
        params: Vec<Value>,
    ) -> Result<T>
    where
        T: serde::de::DeserializeOwned,
    {
        Self::fetch_rpc_data_with_backoff(
            http_client,
            url,
            method,
            params,
            RPC_MAX_RETRIES,
            RPC_INITIAL_BACKOFF,
        )
        .await
    }

    async fn fetch_rpc_data_with_backoff<T>(
        http_client: &Client,
        url: &Url,
        method: &str,
        params: Vec<Value>,
        max_retries: u32,
        initial_backoff: Duration,
    ) -> Result<T>
    where
        T: serde::de::DeserializeOwned,
    {
        let payload = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
            "id": 1
        }))
        .with_context(|| format!("serializing JSON-RPC request for {method}"))?;

        let mut attempt = 0u32;
        loop {
            let response = match http_client
                .post(url.clone())
                .header(CONTENT_TYPE, "application/json")
                .body(payload.clone())
                .send()
                .await
            {
                Ok(response) => response,
                Err(err) if attempt < max_retries && is_retryable_reqwest_error(&err) => {
                    let delay = initial_backoff.saturating_mul(1u32 << attempt);
                    tracing::warn!(
                        method = %method,
                        attempt = attempt + 1,
                        max_retries,
                        delay_ms = delay.as_millis() as u64,
                        error = %err,
                        "retrying transient JSON-RPC transport error"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    continue;
                }
                Err(err) => {
                    return Err(err).with_context(|| format!("sending JSON-RPC request {method}"));
                }
            };

            let status = response.status();
            if !status.is_success() {
                if attempt < max_retries && is_retryable_http_status(status.as_u16()) {
                    let delay = initial_backoff.saturating_mul(1u32 << attempt);
                    tracing::warn!(
                        method = %method,
                        status = status.as_u16(),
                        attempt = attempt + 1,
                        max_retries,
                        delay_ms = delay.as_millis() as u64,
                        "retrying transient JSON-RPC HTTP status"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    continue;
                }
                bail!("JSON-RPC {method} failed with HTTP status {status}");
            }

            let body = match response.bytes().await {
                Ok(body) => body,
                Err(err) if attempt < max_retries && is_retryable_reqwest_error(&err) => {
                    let delay = initial_backoff.saturating_mul(1u32 << attempt);
                    tracing::warn!(
                        method = %method,
                        attempt = attempt + 1,
                        max_retries,
                        delay_ms = delay.as_millis() as u64,
                        error = %err,
                        "retrying transient JSON-RPC body read error"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    continue;
                }
                Err(err) => {
                    return Err(err).with_context(|| format!("reading JSON-RPC response {method}"));
                }
            };

            let response: Value = serde_json::from_slice(&body)
                .with_context(|| format!("decoding JSON-RPC response for {method}"))?;

            // Check for RPC error from the JSON-RPC response.
            if let Some(error) = response.get("error") {
                let error_message = error["message"].as_str().unwrap_or("Unknown error");
                bail!("Error calling {method}: {error_message}");
            }

            return serde_json::from_value(response["result"].clone()).map_err(Into::into);
        }
    }

    /// Get the earliest L1 header in a batch of boot infos.
    pub async fn get_earliest_l1_head_in_batch(
        &self,
        boot_infos: &[BootInfoStruct],
    ) -> Result<Header> {
        let mut earliest_l1_header: Option<Header> = None;

        for boot_info in boot_infos {
            let l1_block_header = self.get_l1_header(boot_info.l1Head.into()).await?;
            if earliest_l1_header.as_ref().is_none_or(|h| l1_block_header.number < h.number) {
                earliest_l1_header = Some(l1_block_header);
            }
        }

        earliest_l1_header
            .ok_or_else(|| anyhow::anyhow!("Cannot get earliest L1 head from empty boot_infos"))
    }

    /// Get the latest L1 header in a batch of boot infos.
    pub async fn get_latest_l1_head_in_batch(
        &self,
        boot_infos: &[BootInfoStruct],
    ) -> Result<Header> {
        let mut latest_l1_header: Option<Header> = None;

        for boot_info in boot_infos {
            let l1_block_header = self.get_l1_header(boot_info.l1Head.into()).await?;
            if latest_l1_header.as_ref().is_none_or(|h| l1_block_header.number > h.number) {
                latest_l1_header = Some(l1_block_header);
            }
        }

        latest_l1_header
            .ok_or_else(|| anyhow::anyhow!("Cannot get latest L1 head from empty boot_infos"))
    }

    /// Fetch the contiguous L1 header chain ending at `checkpoint_block_hash` that covers every
    /// `l1Head` in `boot_infos`, ordered oldest-to-newest.
    ///
    /// Walks `parent_hash` backward from `checkpoint_block_hash` so the returned chain is
    /// reorg-safe and always links hash-to-parent-hash back from the checkpoint.
    pub async fn get_header_preimages(
        &self,
        boot_infos: &[BootInfoStruct],
        checkpoint_block_hash: B256,
    ) -> Result<Vec<Header>> {
        if boot_infos.is_empty() {
            bail!("Cannot get header preimages for empty boot_infos");
        }

        let mut remaining: HashSet<B256> =
            boot_infos.iter().map(|boot_info| boot_info.l1Head).collect();

        let checkpoint_header = self.get_l1_header(checkpoint_block_hash.into()).await?;
        let checkpoint_actual = checkpoint_header.hash_slow();
        if checkpoint_actual != checkpoint_block_hash {
            bail!(
                "RPC returned mismatched header for checkpoint {checkpoint_block_hash}: got {checkpoint_actual}"
            );
        }

        remaining.remove(&checkpoint_block_hash);
        if remaining.is_empty() {
            return Ok(vec![checkpoint_header]);
        }

        // Prefetch target L1 head headers once to establish a lower block-number bound and avoid
        // walking all the way to genesis if any boot_info references an off-chain/reorged block.
        let mut prefetched: HashMap<B256, Header> = HashMap::with_capacity(remaining.len());
        let mut min_block_number = checkpoint_header.number;
        for &target_hash in &remaining {
            let header = self.get_l1_header(target_hash.into()).await?;
            let actual_hash = header.hash_slow();
            if actual_hash != target_hash {
                bail!(
                    "RPC returned mismatched header for L1 head {target_hash}: got {actual_hash}"
                );
            }
            if header.number >= checkpoint_header.number {
                bail!(
                    "L1 head {target_hash} (block {}) is not an ancestor of checkpoint {checkpoint_block_hash} (block {})",
                    header.number,
                    checkpoint_header.number
                );
            }
            min_block_number = min_block_number.min(header.number);
            prefetched.insert(target_hash, header);
        }

        let mut headers = Vec::with_capacity(
            checkpoint_header.number.saturating_sub(min_block_number) as usize + 1,
        );
        let mut current_hash = checkpoint_header.parent_hash;
        headers.push(checkpoint_header);

        while !remaining.is_empty() {
            let header = match prefetched.remove(&current_hash) {
                Some(header) => header,
                None => {
                    let header = self.get_l1_header(current_hash.into()).await?;
                    let actual_hash = header.hash_slow();
                    if actual_hash != current_hash {
                        bail!(
                            "RPC returned mismatched header for parent {current_hash}: got {actual_hash}"
                        );
                    }
                    header
                }
            };

            remaining.remove(&current_hash);
            let header_number = header.number;
            let parent_hash = header.parent_hash;
            headers.push(header);

            if !remaining.is_empty()
                && (header_number <= min_block_number
                    || header_number == 0
                    || parent_hash == B256::ZERO)
            {
                bail!(
                    "L1 head(s) {remaining:?} not found as ancestors of checkpoint {checkpoint_block_hash}"
                );
            }
            current_hash = parent_hash;
        }

        headers.reverse();
        Ok(headers)
    }

    /// Get the L2 output data for a given block number and save the boot info to a file in the data
    /// directory with `block_number`. Return the arguments to be passed to the native host for
    /// datagen.
    pub async fn get_host_args(
        &self,
        l2_start_block: u64,
        l2_end_block: u64,
        l1_head_hash: B256,
        schedule_l2_block_number: Option<u64>,
        intermediate_block_interval: NonZeroU64,
    ) -> Result<HostConfig> {
        let Some(rollup_config) = &self.rollup_config else {
            return Err(anyhow::anyhow!("Rollup config not loaded."));
        };

        if l2_start_block >= l2_end_block {
            return Err(anyhow::anyhow!(
                "L2 start block is greater than or equal to L2 end block. Start: {l2_start_block}, End: {l2_end_block}"
            ));
        }

        let l2_provider = Arc::clone(&self.l2_provider);

        // Get L2 output data.
        let l2_output_block = l2_provider
            .get_block_by_number(l2_start_block.into())
            .await
            .with_context(|| format!("fetch L2 start block {l2_start_block}"))?
            .ok_or_else(|| anyhow::anyhow!("Block not found for block number {l2_start_block}"))?;
        let l2_output_state_root = l2_output_block.header.state_root;
        let agreed_l2_head_hash = l2_output_block.header.hash;
        let l2_output_storage_hash = self
            .l2_to_l1_message_passer_storage_root(rollup_config, &l2_output_block.header)
            .await?;

        let l2_output_encoded = L2Output {
            zero: 0,
            l2_state_root: l2_output_state_root.0.into(),
            l2_storage_hash: l2_output_storage_hash.0.into(),
            l2_claim_hash: agreed_l2_head_hash.0.into(),
        };
        let agreed_l2_output_root = keccak256(l2_output_encoded.abi_encode());

        // Get L2 claim data.
        let l2_claim_block = l2_provider
            .get_block_by_number(l2_end_block.into())
            .await
            .with_context(|| format!("fetch L2 end block {l2_end_block}"))?
            .ok_or_else(|| anyhow::anyhow!("Block not found for block number {l2_end_block}"))?;
        let l2_claim_state_root = l2_claim_block.header.state_root;
        let l2_claim_hash = l2_claim_block.header.hash;
        let l2_claim_storage_hash = self
            .l2_to_l1_message_passer_storage_root(rollup_config, &l2_claim_block.header)
            .await?;

        let l2_claim_encoded = L2Output {
            zero: 0,
            l2_state_root: l2_claim_state_root.0.into(),
            l2_storage_hash: l2_claim_storage_hash.0.into(),
            l2_claim_hash: l2_claim_hash.0.into(),
        };
        let claimed_l2_output_root = keccak256(l2_claim_encoded.abi_encode());

        let l1_beacon_url = self
            .rpc_config
            .l1_beacon_rpc
            .as_ref()
            .map(|addr| addr.as_str().trim_end_matches('/').to_string())
            .unwrap_or_default();

        let l1_config = match &self.l1_config {
            Some(config) => config.clone(),
            None => Self::resolve_l1_config(rollup_config.l1_chain_id)?,
        };

        let l1_head_number = self
            .get_l1_header(l1_head_hash.into())
            .await
            .with_context(|| format!("fetch L1 header {l1_head_hash}"))?
            .number;

        let request = base_proof_primitives::ProofRequest {
            l1_head: l1_head_hash,
            agreed_l2_output_root,
            agreed_l2_head_hash,
            claimed_l2_output_root,
            claimed_l2_block_number: l2_end_block,
            l1_head_number,
            // We don't need to set the proposer for the range proof zk program
            proposer: Address::ZERO,
            schedule_l2_block_number,
            intermediate_block_interval,
        };

        let prover = base_proof_host::ProverConfig {
            l1_eth_url: self.rpc_config.l1_rpc.as_str().trim_end_matches('/').to_string(),
            l2_eth_url: self.rpc_config.l2_rpc.as_str().trim_end_matches('/').to_string(),
            l2_node_url: self.rpc_config.l2_node_rpc.as_str().trim_end_matches('/').to_string(),
            l1_beacon_url,
            l2_chain_id: rollup_config.l2_chain_id.id(),
            rollup_config: rollup_config.clone(),
            l1_config,
            enable_experimental_witness_endpoint: true,
        };

        Ok(HostConfig { request, prover })
    }

    /// Returns the storage root of the L2-to-L1 message passer at `header`.
    ///
    /// Returns `header.withdrawals_root()` without an RPC call when Isthmus is active at
    /// `header.timestamp()` and the root is present and not [`EMPTY_ROOT_HASH`]. Otherwise
    /// queries `eth_getProof` pinned to `header.hash()`, so the result cannot come from a
    /// different block at the same height.
    pub async fn l2_to_l1_message_passer_storage_root(
        &self,
        rollup_config: &RollupConfig,
        header: &impl HeaderResponse,
    ) -> Result<B256> {
        if rollup_config.is_isthmus_active(header.timestamp())
            && let Some(root) = header.withdrawals_root()
            && root != EMPTY_ROOT_HASH
        {
            return Ok(root);
        }

        let block_hash = header.hash();
        Ok(self
            .l2_provider
            .get_proof(Predeploys::L2_TO_L1_MESSAGE_PASSER, Vec::new())
            .block_id(block_hash.into())
            .await
            .with_context(|| {
                format!(
                    "eth_getProof L2ToL1MessagePasser at L2 block {} ({block_hash})",
                    header.number()
                )
            })?
            .storage_hash)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::Ipv4Addr,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use alloy_eips::BlockNumberOrTag;
    use alloy_json_rpc::{RequestPacket, ResponsePacket};
    use alloy_provider::transport::{TransportError, TransportFut};
    use alloy_rpc_client::RpcClient;
    use base_common_genesis::UpgradeConfig;
    use base_protocol::OutputRoot;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    use tower::{ServiceExt, service_fn};

    use super::*;

    const ISTHMUS_TIME: u64 = 100;
    const PROOF_STORAGE_HASH: B256 = B256::repeat_byte(0xCD);

    fn rpc_block(header: &Header) -> Value {
        let mut block = serde_json::to_value(header).unwrap();
        block["hash"] = json!(header.hash_slow());
        block["transactions"] = json!([]);
        block["uncles"] = json!([]);
        block
    }

    /// Serves `blocks` by number or hash, answers every `eth_getProof` with
    /// [`PROOF_STORAGE_HASH`], and records the block each proof was requested at.
    fn scripted_client(blocks: Vec<Header>, proof_blocks: Arc<Mutex<Vec<BlockId>>>) -> RpcClient {
        let transport = service_fn(move |request: RequestPacket| {
            let blocks = blocks.clone();
            let proof_blocks = Arc::clone(&proof_blocks);
            async move {
                let RequestPacket::Single(request) = request else { panic!("unexpected batch") };
                let params: Value =
                    serde_json::from_str(request.params().map_or("[]", |p| p.get())).unwrap();
                let result = match request.method() {
                    "eth_getBlockByNumber" => {
                        let number: BlockNumberOrTag =
                            serde_json::from_value(params[0].clone()).unwrap();
                        rpc_block(
                            blocks.iter().find(|h| Some(h.number) == number.as_number()).unwrap(),
                        )
                    }
                    "eth_getBlockByHash" => {
                        let hash: B256 = serde_json::from_value(params[0].clone()).unwrap();
                        rpc_block(blocks.iter().find(|h| h.hash_slow() == hash).unwrap())
                    }
                    "eth_getProof" => {
                        proof_blocks
                            .lock()
                            .unwrap()
                            .push(serde_json::from_value(params[2].clone()).unwrap());
                        json!({
                            "address": Predeploys::L2_TO_L1_MESSAGE_PASSER,
                            "balance": "0x0",
                            "codeHash": B256::ZERO,
                            "nonce": "0x0",
                            "storageHash": PROOF_STORAGE_HASH,
                            "accountProof": [],
                            "storageProof": [],
                        })
                    }
                    method => panic!("unexpected RPC method {method}"),
                };
                let response = json!({ "jsonrpc": "2.0", "id": request.id(), "result": result });
                Ok::<_, TransportError>(serde_json::from_value::<ResponsePacket>(response).unwrap())
            }
        })
        .map_future(|future| Box::pin(future) as TransportFut<'static>);
        RpcClient::new(transport, true)
    }

    #[tokio::test]
    async fn host_args_read_message_passer_root_from_header_after_isthmus() {
        let isthmus_root = B256::repeat_byte(0xEE);
        let cases = [
            ("isthmus root", Some(isthmus_root), isthmus_root, 1),
            ("empty root", Some(EMPTY_ROOT_HASH), PROOF_STORAGE_HASH, 2),
            ("missing root", None, PROOF_STORAGE_HASH, 2),
        ];

        for (name, end_withdrawals_root, expected_end_storage, expected_proofs) in cases {
            // The start block is pre-Isthmus, so its withdrawals_root must be ignored.
            let start = Header {
                number: 5,
                timestamp: ISTHMUS_TIME - 2,
                state_root: B256::repeat_byte(0x01),
                withdrawals_root: Some(B256::repeat_byte(0xAB)),
                ..Default::default()
            };
            let end = Header {
                number: 7,
                timestamp: ISTHMUS_TIME,
                state_root: B256::repeat_byte(0x02),
                withdrawals_root: end_withdrawals_root,
                ..Default::default()
            };
            let l1_head = Header { number: 1_000, ..Default::default() };
            let (start_hash, end_hash, l1_head_hash) =
                (start.hash_slow(), end.hash_slow(), l1_head.hash_slow());

            let proof_blocks = Arc::new(Mutex::new(Vec::new()));
            let client = scripted_client(
                vec![start.clone(), end.clone(), l1_head],
                Arc::clone(&proof_blocks),
            );
            let fetcher = OPSuccinctDataFetcher {
                rpc_config: rpc_config(),
                http_client: OPSuccinctDataFetcher::build_http_client().unwrap(),
                l1_provider: Arc::new(RootProvider::new(client.clone())),
                l2_provider: Arc::new(RootProvider::new(client)),
                rollup_config: Some(RollupConfig {
                    l1_chain_id: 1,
                    upgrades: UpgradeConfig {
                        isthmus_time: Some(ISTHMUS_TIME),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
                l1_config: None,
            };

            let host_args =
                fetcher.get_host_args(5, 7, l1_head_hash, None, NonZeroU64::MIN).await.unwrap();

            assert_eq!(
                host_args.request.agreed_l2_output_root,
                OutputRoot::from_parts(start.state_root, PROOF_STORAGE_HASH, start_hash).hash(),
                "{name}"
            );
            assert_eq!(
                host_args.request.claimed_l2_output_root,
                OutputRoot::from_parts(end.state_root, expected_end_storage, end_hash).hash(),
                "{name}"
            );
            let expected_proof_blocks: Vec<BlockId> =
                [start_hash, end_hash].into_iter().take(expected_proofs).map(Into::into).collect();
            assert_eq!(*proof_blocks.lock().unwrap(), expected_proof_blocks, "{name}");
        }
    }

    fn rpc_config() -> RPCConfig {
        RPCConfig {
            l1_rpc: "http://l1".parse().unwrap(),
            l1_beacon_rpc: None,
            l2_rpc: "http://l2".parse().unwrap(),
            l2_node_rpc: "http://l2-node".parse().unwrap(),
        }
    }

    fn fetcher_with_l1_blocks(
        l1_blocks_by_number: Vec<Header>,
        l1_blocks_by_hash: Vec<Header>,
    ) -> (OPSuccinctDataFetcher, Arc<Mutex<Vec<String>>>) {
        let rpc_calls = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = Arc::clone(&rpc_calls);
        let transport = service_fn(move |request: RequestPacket| {
            let by_number = l1_blocks_by_number.clone();
            let by_hash = l1_blocks_by_hash.clone();
            let calls = Arc::clone(&calls_clone);
            async move {
                let RequestPacket::Single(request) = request else { panic!("unexpected batch") };
                let method = request.method().to_string();
                calls.lock().unwrap().push(method.clone());
                let params: Value =
                    serde_json::from_str(request.params().map_or("[]", |p| p.get())).unwrap();
                let result = match method.as_str() {
                    "eth_getBlockByNumber" => {
                        let number: BlockNumberOrTag =
                            serde_json::from_value(params[0].clone()).unwrap();
                        by_number
                            .iter()
                            .find(|h| Some(h.number) == number.as_number())
                            .map(rpc_block)
                            .unwrap_or(Value::Null)
                    }
                    "eth_getBlockByHash" => {
                        let hash: B256 = serde_json::from_value(params[0].clone()).unwrap();
                        by_hash
                            .iter()
                            .find(|h| h.hash_slow() == hash)
                            .map(rpc_block)
                            .unwrap_or(Value::Null)
                    }
                    other => panic!("unexpected RPC method {other}"),
                };
                let response = json!({ "jsonrpc": "2.0", "id": request.id(), "result": result });
                Ok::<_, TransportError>(serde_json::from_value::<ResponsePacket>(response).unwrap())
            }
        })
        .map_future(|future| Box::pin(future) as TransportFut<'static>);
        let client = RpcClient::new(transport, true);
        let fetcher = OPSuccinctDataFetcher {
            rpc_config: rpc_config(),
            http_client: OPSuccinctDataFetcher::build_http_client().unwrap(),
            l1_provider: Arc::new(RootProvider::new(client.clone())),
            l2_provider: Arc::new(RootProvider::new(client)),
            rollup_config: None,
            l1_config: None,
        };
        (fetcher, rpc_calls)
    }

    fn boot_info_with_l1_head(l1_head: B256) -> BootInfoStruct {
        BootInfoStruct {
            l1Head: l1_head,
            l2PreRoot: B256::ZERO,
            l2PostRoot: B256::ZERO,
            l2PreBlockNumber: 0,
            l2BlockNumber: 1,
            rollupConfigHash: B256::ZERO,
            scheduleId: B256::ZERO,
            intermediateBlockInterval: 1,
            intermediateRoots: Default::default(),
        }
    }

    #[tokio::test]
    async fn empty_batch_returns_error_instead_of_panicking() {
        let (fetcher, _) = fetcher_with_l1_blocks(vec![], vec![]);

        assert!(fetcher.get_earliest_l1_head_in_batch(&[]).await.is_err());
        assert!(fetcher.get_latest_l1_head_in_batch(&[]).await.is_err());
        assert!(fetcher.get_header_preimages(&[], B256::ZERO).await.is_err());
    }

    #[tokio::test]
    async fn header_preimages_single_checkpoint_makes_one_rpc_call() {
        let checkpoint = Header { number: 100, ..Default::default() };
        let checkpoint_hash = checkpoint.hash_slow();
        let (fetcher, calls) = fetcher_with_l1_blocks(vec![], vec![checkpoint.clone()]);

        let headers = fetcher
            .get_header_preimages(&[boot_info_with_l1_head(checkpoint_hash)], checkpoint_hash)
            .await
            .unwrap();

        assert_eq!(headers, vec![checkpoint]);
        assert_eq!(*calls.lock().unwrap(), vec!["eth_getBlockByHash"]);
    }

    #[tokio::test]
    async fn header_preimages_walks_parent_hash_across_reorg() {
        // Canonical chain by number has a reorged block 101; checkpoint is on the original fork.
        let h100 =
            Header { number: 100, state_root: B256::repeat_byte(0x10), ..Default::default() };
        let h101_fork_a = Header {
            number: 101,
            parent_hash: h100.hash_slow(),
            state_root: B256::repeat_byte(0xA1),
            ..Default::default()
        };
        let h101_fork_b = Header {
            number: 101,
            parent_hash: h100.hash_slow(),
            state_root: B256::repeat_byte(0xB1),
            ..Default::default()
        };
        let h102_fork_a = Header {
            number: 102,
            parent_hash: h101_fork_a.hash_slow(),
            state_root: B256::repeat_byte(0xA2),
            ..Default::default()
        };

        let (fetcher, calls) = fetcher_with_l1_blocks(
            vec![h100.clone(), h101_fork_b, h102_fork_a.clone()],
            vec![h100.clone(), h101_fork_a.clone(), h102_fork_a.clone()],
        );

        let boot_infos = vec![
            boot_info_with_l1_head(h100.hash_slow()),
            boot_info_with_l1_head(h102_fork_a.hash_slow()),
        ];
        let headers =
            fetcher.get_header_preimages(&boot_infos, h102_fork_a.hash_slow()).await.unwrap();

        // Must be ordered oldest-to-newest and link strictly through fork A.
        assert_eq!(headers, vec![h100.clone(), h101_fork_a, h102_fork_a.clone()]);
        assert!(calls.lock().unwrap().iter().all(|m| m == "eth_getBlockByHash"));

        // Verify the exact reverse-walk invariant enforced by the aggregation guest program.
        let mut current = h102_fork_a.hash_slow();
        for header in headers.iter().rev() {
            assert_eq!(current, header.hash_slow());
            current = header.parent_hash;
        }
        assert_eq!(current, h100.parent_hash);
    }

    #[tokio::test]
    async fn header_preimages_rejects_off_chain_l1_head() {
        let h100 =
            Header { number: 100, state_root: B256::repeat_byte(0x10), ..Default::default() };
        let h101_a = Header {
            number: 101,
            parent_hash: h100.hash_slow(),
            state_root: B256::repeat_byte(0xA1),
            ..Default::default()
        };
        let h101_b = Header {
            number: 101,
            parent_hash: h100.hash_slow(),
            state_root: B256::repeat_byte(0xB1),
            ..Default::default()
        };
        let h102_a = Header {
            number: 102,
            parent_hash: h101_a.hash_slow(),
            state_root: B256::repeat_byte(0xA2),
            ..Default::default()
        };

        let (fetcher, _) =
            fetcher_with_l1_blocks(vec![], vec![h100, h101_a, h101_b.clone(), h102_a.clone()]);
        let boot_infos = vec![boot_info_with_l1_head(h101_b.hash_slow())];

        let err = fetcher.get_header_preimages(&boot_infos, h102_a.hash_slow()).await.unwrap_err();
        assert!(err.to_string().contains("not found as ancestors"));
    }

    #[tokio::test]
    async fn fetch_rpc_data_retries_transient_503_and_does_not_retry_400() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_server = Arc::clone(&attempts);

        let server = tokio::spawn(async move {
            for i in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                attempts_server.fetch_add(1, Ordering::SeqCst);
                let resp = match i {
                    0 => "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                    1 => {
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 36\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":42}"
                    }
                    _ => "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n",
                };
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = Client::builder()
            .no_proxy()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .timeout(HTTP_REQUEST_TIMEOUT)
            .build()
            .unwrap();
        let url: Url = format!("http://{addr}").parse().unwrap();

        let value: u64 = OPSuccinctDataFetcher::fetch_rpc_data_with_backoff(
            &client,
            &url,
            "eth_chainId",
            vec![],
            2,
            Duration::from_millis(5),
        )
        .await
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        let err = OPSuccinctDataFetcher::fetch_rpc_data_with_backoff::<u64>(
            &client,
            &url,
            "eth_chainId",
            vec![],
            2,
            Duration::from_millis(5),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("400"));
        assert_eq!(attempts.load(Ordering::SeqCst), 3);

        server.await.unwrap();
    }
}
