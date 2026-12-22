//! Historical proofs RPC server implementation.

use std::{sync::Arc, time::Instant};

use alloy_eips::BlockId;
use alloy_primitives::Address;
use alloy_rpc_types_eth::EIP1186AccountProofResponse;
use alloy_serde::JsonStorageKey;
use async_trait::async_trait;
use base_execution_trie::{BaseProofsStorage, BaseProofsStore};
use jsonrpsee::proc_macros::rpc;
use jsonrpsee_core::RpcResult;
use jsonrpsee_types::error::{ErrorCode, ErrorObject};
use reth_errors::RethError;
use reth_provider::StateProofProvider;
use reth_rpc_api::eth::helpers::FullEthApi;
use reth_rpc_eth_types::{EthApiError, error::FromEthApiError};

use crate::{metrics::EthApiExtMetrics, state::BaseStateProviderFactory};

/// Maximum number of storage keys accepted in a single `eth_getProof` request. Matches go-ethereum.
pub const MAX_PROOF_KEYS: usize = 1024;

/// Validates the storage-key count for `eth_getProof`.
#[derive(Debug)]
pub struct ProofKeyLimit;

impl ProofKeyLimit {
    /// Returns an `InvalidParams` error when `keys_len` exceeds [`MAX_PROOF_KEYS`].
    pub fn check(keys_len: usize) -> Result<(), ErrorObject<'static>> {
        if keys_len > MAX_PROOF_KEYS {
            return Err(ErrorObject::owned(
                ErrorCode::InvalidParams.code(),
                format!("too many storage keys: max {MAX_PROOF_KEYS}, got {keys_len}"),
                None::<()>,
            ));
        }
        Ok(())
    }
}

#[cfg_attr(not(test), rpc(server, namespace = "eth"))]
#[cfg_attr(test, rpc(server, client, namespace = "eth"))]
pub trait EthApiOverride {
    /// Returns the account and storage values of the specified account including the Merkle-proof.
    /// This call can be used to verify that the data you are pulling from is not tampered with.
    #[method(name = "getProof")]
    async fn get_proof(
        &self,
        address: Address,
        keys: Vec<JsonStorageKey>,
        block_number: Option<BlockId>,
    ) -> RpcResult<EIP1186AccountProofResponse>;
}

#[derive(Debug)]
/// Overrides applied to the `eth_` namespace of the RPC API for historical proofs `ExEx`.
pub struct EthApiExt<Eth, P> {
    eth_api: Eth,
    state_provider_factory: Arc<BaseStateProviderFactory<Eth, P>>,
}

impl<Eth, P> EthApiExt<Eth, P>
where
    Eth: FullEthApi + Send + Sync + 'static,
    ErrorObject<'static>: From<Eth::Error>,
    P: BaseProofsStore + Clone + 'static,
{
    /// Creates a new instance of the `EthApiExt`.
    pub fn new(eth_api: Eth, preimage_store: BaseProofsStorage<P>) -> Self {
        let state_provider_factory =
            Arc::new(BaseStateProviderFactory::new(eth_api.clone(), preimage_store));
        Self { eth_api, state_provider_factory }
    }
}

#[async_trait]
impl<Eth, P> EthApiOverrideServer for EthApiExt<Eth, P>
where
    Eth: FullEthApi + Send + Sync + 'static,
    ErrorObject<'static>: From<Eth::Error>,
    P: BaseProofsStore + Clone + 'static,
{
    async fn get_proof(
        &self,
        address: Address,
        keys: Vec<JsonStorageKey>,
        block_number: Option<BlockId>,
    ) -> RpcResult<EIP1186AccountProofResponse> {
        // Reject oversized batches before any DB access; each key triggers a trie traversal.
        ProofKeyLimit::check(keys.len())?;

        let start = Instant::now();
        EthApiExtMetrics::get_proof_requests().increment(1);

        let result = async {
            let permit = self
                .eth_api
                .acquire_owned_tracing()
                .await
                .map_err(RethError::other)
                .map_err(EthApiError::Internal)?;
            let factory = Arc::clone(&self.state_provider_factory);

            // The worker owns the permit so a dropped request cannot release it mid-proof.
            // BaseEthApi does not build local pending state, so this lookup does not spawn
            // pending-block work on the same blocking pool.
            self.eth_api
                .spawn_blocking_io_fut(move |_| async move {
                    let _permit = permit;
                    let storage_keys = keys.iter().map(|key| key.as_b256()).collect::<Vec<_>>();
                    let proof = factory
                        .state_provider(block_number)
                        .await
                        .map_err(Eth::Error::from_eth_err)?
                        .proof(Default::default(), address, &storage_keys)
                        .map_err(Eth::Error::from_eth_err)?;
                    Ok(proof.into_eip1186_response(keys))
                })
                .await
                .map_err(Into::into)
        }
        .await;

        match &result {
            Ok(_) => {
                EthApiExtMetrics::get_proof_latency().record(start.elapsed().as_secs_f64());
                EthApiExtMetrics::get_proof_successful_responses().increment(1);
            }
            Err(_) => EthApiExtMetrics::get_proof_failures().increment(1),
        }

        result
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, mpsc},
        time::Duration,
    };

    use alloy_eips::{BlockId, BlockNumHash};
    use alloy_primitives::{Address, B256, U256};
    use alloy_serde::JsonStorageKey;
    use base_common_consensus::BasePrimitives;
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_evm::BaseEvmConfig;
    use base_execution_trie::{BaseProofsInitialStateStore, InMemoryProofsStorage};
    use base_execution_txpool::BasePooledTransaction;
    use jsonrpsee_types::error::ErrorCode;
    use reth_network_api::noop::NoopNetwork;
    use reth_provider::{BlockHashReader, test_utils::MockEthProvider};
    use reth_rpc::EthApi;
    use reth_rpc_convert::RpcConverter;
    use reth_rpc_eth_api::helpers::SpawnBlocking;
    use reth_tasks::Runtime;
    use reth_transaction_pool::noop::NoopTransactionPool;
    use tokio::{runtime::Builder, sync::oneshot, time::timeout};

    use super::{EthApiExt, EthApiOverrideServer, MAX_PROOF_KEYS, ProofKeyLimit};
    use crate::{
        BaseEthApi, BaseTimeCache,
        eth::{receipt::BaseReceiptConverter, transaction::BaseTxInfoMapper},
    };

    #[test]
    fn historical_proof_dispatch() {
        Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(check_historical_proof_dispatch());
    }

    async fn check_historical_proof_dispatch() {
        let spec = Arc::new(BaseChainSpec::mainnet());
        let provider = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(spec.as_ref().clone())
            .with_genesis_block();
        let genesis_hash = provider.block_hash(0).unwrap().unwrap();
        let base_time = BaseTimeCache::default();
        let converter =
            RpcConverter::new(BaseReceiptConverter::new(provider.clone(), base_time.clone()))
                .with_mapper(BaseTxInfoMapper::new(provider.clone(), base_time.clone()));
        let inner = EthApi::builder(
            provider,
            NoopTransactionPool::<BasePooledTransaction>::new(),
            NoopNetwork::default(),
            BaseEvmConfig::base(spec),
        )
        .with_rpc_converter(converter)
        .task_spawner(Runtime::test())
        .proof_permits(1)
        .build_inner();
        let eth = BaseEthApi::new(inner, None, U256::ZERO, base_time);

        let store = InMemoryProofsStorage::new();
        // The store is only served while its head is on the provider's canonical chain.
        store.set_initial_state_anchor(BlockNumHash::new(0, genesis_hash)).unwrap();
        store.commit_initial_state().unwrap();
        let permit = eth.acquire_owned_tracing().await.unwrap();
        let api = EthApiExt::new(eth.clone(), store.into());
        let address = Address::repeat_byte(1);
        let deadline = Duration::from_secs(5);
        let oversized_keys = vec![JsonStorageKey::from(B256::ZERO); MAX_PROOF_KEYS + 1];
        let invalid = timeout(deadline, api.get_proof(address, oversized_keys, None))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(invalid.code(), ErrorCode::InvalidParams.code());

        let proof = api.get_proof(address, Vec::new(), Some(BlockId::number(0)));
        tokio::pin!(proof);

        assert!(futures::poll!(&mut proof).is_pending());
        let next_permit = eth.acquire_owned_tracing();
        tokio::pin!(next_permit);
        assert!(futures::poll!(&mut next_permit).is_pending());
        drop(permit);
        // The proof queued first and must get the permit before the next waiter.
        assert!(futures::poll!(&mut next_permit).is_pending());

        let proof = timeout(deadline, proof).await.unwrap().unwrap();
        assert_eq!(proof.address, address);
        assert_eq!(proof.balance, U256::ZERO);
        drop(timeout(deadline, next_permit).await.unwrap().unwrap());

        let unavailable =
            timeout(deadline, api.get_proof(address, Vec::new(), Some(BlockId::number(1))))
                .await
                .unwrap()
                .unwrap_err();
        assert_eq!(unavailable.code(), ErrorCode::InternalError.code());

        // A fake job occupies the only blocking thread without stalling the async thread.
        let (started, started_rx) = oneshot::channel();
        let (release, release_rx) = mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            release_rx.recv_timeout(deadline).unwrap();
        });
        timeout(deadline, started_rx).await.unwrap().unwrap();

        let mut queued = Box::pin(api.get_proof(address, Vec::new(), Some(BlockId::number(0))));
        assert!(futures::poll!(&mut queued).is_pending());
        drop(queued);

        let available = eth.acquire_owned_tracing();
        tokio::pin!(available);
        assert!(futures::poll!(&mut available).is_pending());
        release.send(()).unwrap();
        timeout(deadline, blocker).await.unwrap().unwrap();
        drop(timeout(deadline, available).await.unwrap().unwrap());
    }

    #[test]
    fn accepts_at_limit() {
        assert!(ProofKeyLimit::check(MAX_PROOF_KEYS).is_ok());
    }

    #[test]
    fn accepts_below_limit() {
        assert!(ProofKeyLimit::check(0).is_ok());
        assert!(ProofKeyLimit::check(1).is_ok());
        assert!(ProofKeyLimit::check(MAX_PROOF_KEYS - 1).is_ok());
    }

    #[test]
    fn rejects_above_limit() {
        let err = ProofKeyLimit::check(MAX_PROOF_KEYS + 1).expect_err("must reject");
        assert_eq!(err.code(), ErrorCode::InvalidParams.code());
        assert!(
            err.message().contains("too many storage keys"),
            "unexpected error message: {}",
            err.message()
        );
    }
}
