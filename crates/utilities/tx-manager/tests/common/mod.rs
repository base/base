//! Shared test helpers for tx-manager integration tests.
//!
//! Each integration test compiles this module independently, so not every
//! binary uses every item.
#![allow(dead_code, unreachable_pub)]

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use alloy_consensus::{SignableTransaction, Transaction};
use alloy_eips::BlockNumberOrTag;
use alloy_json_rpc::{ErrorPayload, RequestPacket, Response, ResponsePacket, ResponsePayload};
use alloy_network::{EthereumWallet, TxSigner};
use alloy_node_bindings::Anvil;
use alloy_primitives::{Address, B256, Bytes, Signature, U256};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_client::RpcClient;
use alloy_signer_local::PrivateKeySigner;
use alloy_transport::{BoxTransport, TransportError, TransportErrorKind, TransportFut};
use async_trait::async_trait;
use base_tx_manager::{NoopTxMetrics, SendState, SimpleTxManager, TxCandidate, TxManagerConfig};
use tokio::sync::Notify;

pub const TEST_RECIPIENT: Address = Address::with_last_byte(0x42);
pub const SAFE_ABORT_DEPTH: u64 = 3;

/// Spawns an Anvil instance and returns the provider, default wallet, and
/// instance handle.
pub fn setup_anvil() -> (RootProvider, EthereumWallet, alloy_node_bindings::AnvilInstance) {
    spawn_anvil(Anvil::new())
}

/// Spawns `anvil` and returns the provider, default wallet, and instance handle.
fn spawn_anvil(anvil: Anvil) -> (RootProvider, EthereumWallet, alloy_node_bindings::AnvilInstance) {
    let anvil = anvil.spawn();
    let provider = RootProvider::new_http(anvil.endpoint_url());
    let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
    let wallet = EthereumWallet::from(signer);
    (provider, wallet, anvil)
}

/// Creates a [`SimpleTxManager`] backed by a fresh Anvil instance.
pub async fn setup_with_config(
    config: TxManagerConfig,
) -> (SimpleTxManager<RootProvider>, alloy_node_bindings::AnvilInstance) {
    let (provider, wallet, anvil) = setup_anvil();
    setup_manager(provider, wallet, anvil, config).await
}

/// Creates a [`SimpleTxManager`] backed by a fresh Anvil instance with automine off, so
/// transactions stay in the mempool until [`mine_block`].
pub async fn setup_without_automine(
    config: TxManagerConfig,
) -> (SimpleTxManager<RootProvider>, alloy_node_bindings::AnvilInstance) {
    let (provider, wallet, anvil) = spawn_anvil(Anvil::new().arg("--no-mining"));
    setup_manager(provider, wallet, anvil, config).await
}

/// Creates a [`SimpleTxManager`] over `provider`, signing with `wallet`.
async fn setup_manager(
    provider: RootProvider,
    wallet: EthereumWallet,
    anvil: alloy_node_bindings::AnvilInstance,
    config: TxManagerConfig,
) -> (SimpleTxManager<RootProvider>, alloy_node_bindings::AnvilInstance) {
    let manager = SimpleTxManager::from_wallet(
        provider,
        wallet,
        config,
        anvil.chain_id(),
        Arc::new(NoopTxMetrics),
    )
    .await
    .expect("should create manager");
    (manager, anvil)
}

/// Creates a [`SimpleTxManager`] backed by a fresh Anvil instance that never receives the
/// answer to its first publish, see [`LoseFirstPublishAnswer`]. Also returns the number of
/// publishes seen.
pub async fn setup_losing_first_publish_answer(
    config: TxManagerConfig,
    lost_answer: LostAnswer,
) -> (SimpleTxManager<RootProvider>, alloy_node_bindings::AnvilInstance, Arc<AtomicUsize>) {
    let (provider, wallet, anvil) = setup_anvil();
    let publishes = Arc::new(AtomicUsize::new(0));
    let transport = LoseFirstPublishAnswer {
        inner: provider.client().transport().clone(),
        lost_answer,
        publishes: Arc::clone(&publishes),
    };
    let provider = RootProvider::new(RpcClient::new(transport, true));
    let (manager, anvil) = setup_manager(provider, wallet, anvil, config).await;
    (manager, anvil, publishes)
}

/// Creates a [`SimpleTxManager`] over a fresh Anvil instance whose first
/// `eth_sendRawTransaction` is intercepted with `action`, notifying `entered`
/// once the intercept runs.
pub async fn setup_with_first_publish_action(
    config: TxManagerConfig,
    action: FirstPublishAction,
) -> (SimpleTxManager<RootProvider>, alloy_node_bindings::AnvilInstance, Arc<Notify>) {
    let (provider, wallet, anvil) = setup_anvil();
    let entered = Arc::new(Notify::new());
    let transport = InterceptFirstPublish {
        inner: provider.client().transport().clone(),
        action,
        entered: Arc::clone(&entered),
        publishes: Arc::new(AtomicUsize::new(0)),
    };
    let provider = RootProvider::new(RpcClient::new(transport, true));
    let (manager, anvil) = setup_manager(provider, wallet, anvil, config).await;
    (manager, anvil, entered)
}

/// How [`InterceptFirstPublish`] handles the first `eth_sendRawTransaction`.
#[derive(Debug, Clone, Copy)]
pub enum FirstPublishAction {
    /// Returns a JSON-RPC `nonce too high` error without forwarding to Anvil.
    NonceTooHigh,
    /// Returns a JSON-RPC `already known` error without forwarding to Anvil.
    AlreadyKnown,
    /// Hangs before forwarding to Anvil.
    HangBeforeNode,
    /// Forwards to Anvil and then hangs before returning the answer.
    HangAfterNode,
}

/// Hand-rolled transport intercepting the first `eth_sendRawTransaction` against
/// a live Anvil node so tests can drop `send()` at exact RPC boundaries.
#[derive(Debug, Clone)]
struct InterceptFirstPublish {
    inner: BoxTransport,
    action: FirstPublishAction,
    entered: Arc<Notify>,
    publishes: Arc<AtomicUsize>,
}

impl tower::Service<RequestPacket> for InterceptFirstPublish {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: RequestPacket) -> Self::Future {
        let is_first = request.method_names().any(|m| m == "eth_sendRawTransaction")
            && self.publishes.fetch_add(1, Ordering::SeqCst) == 0;
        if !is_first {
            return self.inner.call(request);
        }
        let entered = Arc::clone(&self.entered);
        match self.action {
            FirstPublishAction::NonceTooHigh | FirstPublishAction::AlreadyKnown => {
                let message = if matches!(self.action, FirstPublishAction::NonceTooHigh) {
                    "nonce too high"
                } else {
                    "already known"
                };
                let id = match request {
                    RequestPacket::Single(req) => req.id().clone(),
                    RequestPacket::Batch(_) => unreachable!("single RPC requests only"),
                };
                Box::pin(async move {
                    entered.notify_one();
                    Ok(ResponsePacket::Single(Response {
                        id,
                        payload: ResponsePayload::Failure(ErrorPayload {
                            code: -32000,
                            message: message.into(),
                            data: None,
                        }),
                    }))
                })
            }
            FirstPublishAction::HangBeforeNode => Box::pin(async move {
                entered.notify_one();
                std::future::pending().await
            }),
            FirstPublishAction::HangAfterNode => {
                let answer = self.inner.call(request);
                Box::pin(async move {
                    let _ = answer.await;
                    entered.notify_one();
                    std::future::pending().await
                })
            }
        }
    }
}

/// How [`LoseFirstPublishAnswer`] loses the answer to the first publish.
#[derive(Debug, Clone, Copy)]
pub enum LostAnswer {
    /// The answer is replaced with a transport error, as when the connection breaks.
    TransportError,
    /// The answer never arrives, so the publish times out.
    Never,
}

/// Transport that forwards every request to the node but loses the answer to the first
/// `eth_sendRawTransaction`, as when the connection breaks after the node received the
/// transaction.
///
/// Hand-rolled because the transaction must reach a real node while its answer is lost, which
/// a mocked transport cannot express.
#[derive(Debug, Clone)]
pub struct LoseFirstPublishAnswer {
    inner: BoxTransport,
    lost_answer: LostAnswer,
    publishes: Arc<AtomicUsize>,
}

impl tower::Service<RequestPacket> for LoseFirstPublishAnswer {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: RequestPacket) -> Self::Future {
        let lose_answer = request.method_names().any(|method| method == "eth_sendRawTransaction")
            && self.publishes.fetch_add(1, Ordering::SeqCst) == 0;
        let answer = self.inner.call(request);
        let lost_answer = self.lost_answer;
        Box::pin(async move {
            let answer = answer.await;
            if !lose_answer {
                return answer;
            }
            match lost_answer {
                LostAnswer::TransportError => {
                    Err(TransportErrorKind::custom_str("connection reset"))
                }
                LostAnswer::Never => std::future::pending().await,
            }
        })
    }
}

/// Waits until the first transaction of `sender` is in the mempool, since `send_async`
/// returns before it publishes.
pub async fn wait_for_publication(provider: &RootProvider, sender: Address) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while provider.get_transaction_count(sender).pending().await.expect("tx count") == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the transaction should reach the mempool within 5 s");
}

/// Returns the nonce of a transaction fetched from `provider`.
pub async fn tx_nonce(provider: &RootProvider, tx_hash: B256) -> u64 {
    provider
        .get_transaction_by_hash(tx_hash)
        .await
        .expect("should fetch tx")
        .expect("tx should exist")
        .inner
        .nonce()
}

/// Returns the only transaction in Anvil's mempool.
pub async fn pending_transaction(provider: &RootProvider) -> alloy_rpc_types_eth::Transaction {
    let block = provider
        .get_block_by_number(BlockNumberOrTag::Pending)
        .full()
        .await
        .expect("should fetch the pending block")
        .expect("anvil serves a pending block");
    let transactions = block.transactions.into_transactions_vec();
    let [transaction] = transactions.try_into().expect("one transaction in the mempool");
    transaction
}

/// Force-mine a block on Anvil so receipts are committed before queries.
pub async fn mine_block(provider: &RootProvider) {
    provider
        .raw_request::<(), String>("evm_mine".into(), ())
        .await
        .expect("evm_mine should succeed");
}

/// Value-transfer candidate with the given amount.
pub fn value_transfer(value: u64) -> TxCandidate {
    TxCandidate { to: Some(TEST_RECIPIENT), value: U256::from(value), ..Default::default() }
}

/// Simple value-transfer candidate reused across tests.
pub fn simple_tx_candidate() -> TxCandidate {
    value_transfer(1_000)
}

/// Publishes a simple value-transfer tx and returns the hash, send state,
/// and raw transaction bytes.
pub async fn publish_simple_tx(
    manager: &SimpleTxManager<RootProvider>,
) -> (B256, SendState, Bytes) {
    let candidate = simple_tx_candidate();
    let prepared = manager.craft_tx(&candidate, None).await.expect("should craft tx");
    let send_state = SendState::new(SAFE_ABORT_DEPTH).expect("should create send state");
    let raw_tx = prepared.raw_tx;
    let tx_hash = manager.publish_tx(&send_state, &raw_tx).await.expect("should publish tx");
    (tx_hash, send_state, raw_tx)
}

/// A signer that always fails, for testing error paths.
pub struct FailingSigner {
    pub address: Address,
}

#[async_trait]
impl TxSigner<Signature> for FailingSigner {
    fn address(&self) -> Address {
        self.address
    }

    async fn sign_transaction(
        &self,
        _tx: &mut dyn SignableTransaction<Signature>,
    ) -> alloy_signer::Result<Signature> {
        Err(alloy_signer::Error::other("deliberately failing signer"))
    }
}

/// Creates a [`SimpleTxManager`] whose wallet always fails to sign.
pub async fn setup_with_failing_signer(
    config: TxManagerConfig,
) -> (SimpleTxManager<RootProvider>, alloy_node_bindings::AnvilInstance) {
    let (provider, _, anvil) = setup_anvil();
    let wallet = EthereumWallet::from(FailingSigner { address: anvil.addresses()[0] });
    let manager = SimpleTxManager::from_wallet(
        provider,
        wallet,
        config,
        anvil.chain_id(),
        Arc::new(NoopTxMetrics),
    )
    .await
    .expect("should create manager with failing signer");
    (manager, anvil)
}
