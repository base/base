use std::sync::Arc;

use alloy_provider::{Network, RootProvider};
use base_common_chains::ChainConfig;
use base_common_evm::BaseEvmFactory;
use base_common_genesis::RollupConfig;
use base_common_network::Base;
use base_consensus_providers::{OnlineBeaconClient, OnlineBlobProvider};
use base_optimism_rpc::OptimismRollupProviderExt;
use base_proof::HintType;
use base_proof_client::{FaultProofProgramError, Prologue};
use base_proof_preimage::{
    BidirectionalChannel, Channel, HintReader, HintWriter, OracleReader, OracleServer,
    WitnessOracle,
};
use tokio::{
    sync::RwLock,
    task::{self, JoinHandle},
};
use tracing::{Instrument, info, info_span, warn};

#[cfg(feature = "disk")]
use crate::DiskKeyValueStore;
use crate::{
    BootKeyValueStore, HostConfig, HostError, HostProviders, MemoryKeyValueStore, Metrics,
    OfflineHostBackend, OnlineHostBackend, PreimageServer, RecordingOracle, Result,
    SharedKeyValueStore, SplitKeyValueStore, handler::L1HeaderCache,
};

/// The proof host orchestrator.
#[derive(Debug)]
pub struct Host {
    /// The host configuration.
    pub config: HostConfig,
}

impl Host {
    /// Creates a new [`Host`] from the given [`HostConfig`].
    pub const fn new(config: HostConfig) -> Self {
        Self { config }
    }

    /// Rejects a configuration for a chain the proof program cannot prove.
    ///
    /// The guest re-checks this when it loads its boot info and that check is the security
    /// boundary; failing here keeps the host from spending witness generation on a chain that can
    /// never boot, and surfaces the misconfiguration as a host error.
    pub const fn validate_supported_chain(&self) -> Result<()> {
        let chain_id = self.config.prover.l2_chain_id;
        if ChainConfig::by_chain_id(chain_id).is_none() {
            return Err(HostError::UnsupportedChain(chain_id));
        }

        Ok(())
    }

    /// Starts the preimage server, communicating with the client over the provided channels.
    pub async fn start_server<C>(&self, hint: C, preimage: C) -> Result<JoinHandle<Result<()>>>
    where
        C: Channel + Send + Sync + 'static,
    {
        self.validate_supported_chain()?;

        let task_handle = if let Some(data_dir) = &self.config.data_dir {
            warn!(
                l2_chain_id = self.config.prover.l2_chain_id,
                data_dir = %data_dir.display(),
                "offline proof host will not refresh rollup config from L2 RPC; using configured rollup config"
            );
            let kv_store = self.create_key_value_store()?;
            task::spawn(async {
                PreimageServer::new(
                    OracleServer::new(preimage),
                    HintReader::new(hint),
                    Arc::new(OfflineHostBackend::new(kv_store)),
                )
                .start()
                .await
            })
        } else {
            let providers = self.create_providers().await?;
            let config = self.resolve_online_config(&providers).await?;
            let kv_store = Self::create_key_value_store_for_config(&config)?;
            let backend = OnlineHostBackend::new(config, Arc::clone(&kv_store), providers)
                .with_proactive_hint(HintType::L2PayloadWitness);

            task::spawn(async {
                PreimageServer::new(
                    OracleServer::new(preimage),
                    HintReader::new(hint),
                    Arc::new(backend),
                )
                .start()
                .await
            })
        };

        Ok(task_handle)
    }

    /// Runs the fault-proof program in-process, capturing all fetched preimages into the
    /// provided [`WitnessOracle`].
    ///
    /// Takes ownership of the oracle and returns it after witness generation completes.
    /// [`Arc`] sharing with internal tasks is managed entirely within this method.
    pub async fn build_witness<W>(&self, witness: W) -> Result<W>
    where
        W: WitnessOracle + std::fmt::Debug + 'static,
    {
        self.build_witness_with_l1_header_cache(witness, L1HeaderCache::new()).await
    }

    pub(crate) async fn build_witness_with_l1_header_cache<W>(
        &self,
        witness: W,
        l1_header_cache: L1HeaderCache,
    ) -> Result<W>
    where
        W: WitnessOracle + std::fmt::Debug + 'static,
    {
        self.validate_supported_chain()?;

        let witness = Arc::new(witness);

        let providers = self.create_providers().await?;
        let config = self.resolve_online_config(&providers).await?;
        let kv_store = Self::create_key_value_store_for_config(&config)?;
        let backend = Arc::new(
            OnlineHostBackend::new_with_l1_header_cache(
                config,
                Arc::clone(&kv_store),
                providers,
                l1_header_cache,
            )
            .with_proactive_hint(HintType::L2PayloadWitness),
        );

        let preimage_chan = BidirectionalChannel::new().map_err(HostError::Io)?;
        let hint_chan = BidirectionalChannel::new().map_err(HostError::Io)?;

        let server = PreimageServer::new(
            OracleServer::new(preimage_chan.host),
            HintReader::new(hint_chan.host),
            Arc::clone(&backend),
        );
        let mut tasks = task::JoinSet::new();
        tasks.spawn(async move { server.start().await }.instrument(info_span!("preimage_server")));

        let recording = RecordingOracle::new(
            OracleReader::new(preimage_chan.client),
            HintWriter::new(hint_chan.client),
            Arc::clone(&witness),
        );

        let client_task = Box::pin(async {
            Self::run_client(recording).instrument(info_span!("run_client")).await
        });

        tokio::select! {
            result = tasks.join_next() => {
                return match result {
                    Some(Err(e)) => Err(HostError::ServerPanicked(e)),
                    Some(Ok(Err(e))) => Err(e),
                    Some(Ok(Ok(()))) | None => Err(HostError::ServerExitedUnexpectedly),
                };
            }
            result = client_task => {
                result.map_err(|e| HostError::ProofProgram(Box::new(e)))?;
            }
        }

        witness.finalize()?;
        let preimage_count = witness.preimage_count()?;
        Metrics::preimage_count().set(preimage_count as f64);
        info!(preimage_count, "witness capture complete");

        Arc::try_unwrap(witness).map_err(|arc| {
            HostError::Custom(format!(
                "failed to recover witness oracle: {} references still held",
                Arc::strong_count(&arc),
            ))
        })
    }

    /// Runs the fault-proof program client: prologue → driver → epilogue.
    async fn run_client<P, H, W>(
        recording: RecordingOracle<P, H, W>,
    ) -> std::result::Result<(), FaultProofProgramError>
    where
        P: base_proof_preimage::PreimageOracleClient
            + Send
            + Sync
            + Clone
            + std::fmt::Debug
            + 'static,
        H: base_proof_preimage::HintWriterClient + Send + Sync + Clone + std::fmt::Debug + 'static,
        W: WitnessOracle + std::fmt::Debug + 'static,
    {
        let _timer = base_metrics::timed!(Metrics::replay_duration_seconds());
        let driver =
            Prologue::new(recording.clone(), recording, BaseEvmFactory::default()).load().await?;
        let epilogue = driver.execute().await?;
        epilogue.validate().map_err(|e| *e)?;
        Ok(())
    }

    /// Creates the key-value store for the host backend.
    pub fn create_key_value_store(&self) -> Result<SharedKeyValueStore> {
        Self::create_key_value_store_for_config(&self.config)
    }

    async fn resolve_online_config(&self, providers: &HostProviders) -> Result<HostConfig> {
        let rollup_config: RollupConfig =
            serde_json::from_value(providers.l2_node.optimism_rollup_config().await?)?;

        // Fail fast if the L2 RPC serves a config for the wrong chain; the guest re-checks this,
        // but a host-side error is clearer and avoids wasted work.
        let rpc_chain_id = rollup_config.l2_chain_id.id();
        if rpc_chain_id != self.config.prover.l2_chain_id {
            return Err(HostError::Custom(format!(
                "L2 RPC returned rollup config for chain {rpc_chain_id} but host is configured for chain {}",
                self.config.prover.l2_chain_id,
            )));
        }

        let mut config = self.config.clone();
        config.prover.rollup_config = rollup_config;
        Ok(config)
    }

    fn create_key_value_store_for_config(config: &HostConfig) -> Result<SharedKeyValueStore> {
        let boot_kv = BootKeyValueStore::new(config.clone());

        let kv_store: SharedKeyValueStore = if let Some(ref data_dir) = config.data_dir {
            #[cfg(feature = "disk")]
            {
                let disk_kv_store = DiskKeyValueStore::new(data_dir.clone());
                let split_kv_store = SplitKeyValueStore::new(boot_kv, disk_kv_store);
                Arc::new(RwLock::new(split_kv_store))
            }
            #[cfg(not(feature = "disk"))]
            {
                let _ = data_dir;
                let mem_kv_store = MemoryKeyValueStore::new();
                let split_kv_store = SplitKeyValueStore::new(boot_kv, mem_kv_store);
                Arc::new(RwLock::new(split_kv_store))
            }
        } else {
            let mem_kv_store = MemoryKeyValueStore::new();
            let split_kv_store = SplitKeyValueStore::new(boot_kv, mem_kv_store);
            Arc::new(RwLock::new(split_kv_store))
        };

        Ok(kv_store)
    }

    /// Creates the providers required for the host backend.
    pub async fn create_providers(&self) -> Result<HostProviders> {
        let l1_provider = rpc_provider(&self.config.prover.l1_eth_url).await?;
        let blob_provider = OnlineBlobProvider::try_init(OnlineBeaconClient::new_http(
            self.config.prover.l1_beacon_url.clone(),
        ))
        .await
        .map_err(|error| {
            HostError::Custom(format!("failed to initialize blob provider: {error}"))
        })?;
        let l2_provider = rpc_provider::<Base>(&self.config.prover.l2_eth_url).await?;
        let l2_node_provider = rpc_provider(&self.config.prover.l2_node_url).await?;

        Ok(HostProviders {
            l1: l1_provider,
            blobs: blob_provider,
            l2: l2_provider,
            l2_node: l2_node_provider,
        })
    }
}

async fn rpc_provider<N: Network>(url: &str) -> Result<RootProvider<N>> {
    RootProvider::connect(url)
        .await
        .map_err(|e| HostError::Custom(format!("failed to connect to RPC at {url}: {e}")))
}

#[cfg(test)]
mod tests {
    use alloy_genesis::ChainConfig;
    use base_proof_primitives::ProofRequest;

    use super::*;
    use crate::ProverConfig;

    const UNSUPPORTED_CHAIN_ID: u64 = 999_999_999;

    fn host_for_chain(l2_chain_id: u64) -> Host {
        Host::new(HostConfig {
            request: ProofRequest::for_tests(600, 30),
            prover: ProverConfig {
                l1_eth_url: "http://127.0.0.1:1".to_string(),
                l2_eth_url: "http://127.0.0.1:1".to_string(),
                l2_node_url: "http://127.0.0.1:1".to_string(),
                l1_beacon_url: "http://127.0.0.1:1".to_string(),
                l2_chain_id,
                rollup_config: RollupConfig::default(),
                l1_config: ChainConfig::default(),
                enable_experimental_witness_endpoint: false,
            },
            data_dir: None,
        })
    }

    #[test]
    fn accepts_built_in_base_chain() {
        host_for_chain(8453).validate_supported_chain().expect("Base mainnet should be supported");
    }

    #[test]
    fn rejects_chain_without_a_built_in_config() {
        let err = host_for_chain(UNSUPPORTED_CHAIN_ID)
            .validate_supported_chain()
            .expect_err("unsupported chain should be rejected");

        assert!(matches!(err, HostError::UnsupportedChain(UNSUPPORTED_CHAIN_ID)));
    }

    /// The preimage server backs witness generation, so it must refuse to start for a chain the
    /// guest cannot boot — before any RPC is dialed.
    #[tokio::test]
    async fn start_server_rejects_unsupported_chain() {
        let hint = BidirectionalChannel::new().expect("hint channel should be created");
        let preimage = BidirectionalChannel::new().expect("preimage channel should be created");

        let err = host_for_chain(UNSUPPORTED_CHAIN_ID)
            .start_server(hint.host, preimage.host)
            .await
            .expect_err("preimage server should not start");

        assert!(matches!(err, HostError::UnsupportedChain(UNSUPPORTED_CHAIN_ID)));
    }

    /// `create_providers` builds the L1 HTTP provider, which connects lazily, and then dials the
    /// beacon. With the beacon on a closed local port it must return a host error instead of
    /// panicking, so the caller can release the claimed proof job.
    #[tokio::test]
    async fn create_providers_returns_beacon_initialization_error() {
        let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("local port should be reserved")
            .port();
        let mut host = host_for_chain(8453);
        host.config.prover.l1_beacon_url = format!("http://127.0.0.1:{closed_port}");

        let result = host.create_providers().await;

        assert!(
            matches!(
                result,
                Err(HostError::Custom(ref message))
                    if message.starts_with("failed to initialize blob provider:")
            ),
            "expected blob provider initialization error, got {:?}",
            result.err(),
        );
    }
}
