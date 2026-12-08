//! Shared test helpers for tx-manager integration tests.
//!
//! Each integration test compiles this module independently, so not every
//! binary uses every item.
#![allow(dead_code, unreachable_pub)]

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use alloy_consensus::SignableTransaction;
use alloy_eips::BlockNumberOrTag;
use alloy_json_rpc::{RequestPacket, ResponsePacket};
use alloy_network::{EthereumWallet, TxSigner};
use alloy_node_bindings::Anvil;
use alloy_primitives::{Address, B256, Bytes, Signature, U256};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_client::RpcClient;
use alloy_signer_local::PrivateKeySigner;
use alloy_transport::{BoxTransport, TransportError, TransportErrorKind, TransportFut};
use async_trait::async_trait;
use base_runtime::{Cancellation, Clock, Spawner, TaskHandle, TokioRuntime};
use base_tx_manager::{NoopTxMetrics, SendState, SimpleTxManager, TxCandidate, TxManagerConfig};
use futures::stream::BoxStream;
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

/// Action taken by [`InterceptPublish`] when `eth_sendRawTransaction` is called.
#[derive(Debug, Clone, Copy)]
pub enum PublishIntercept {
    /// Return a JSON-RPC `nonce too high` error before any mempool acceptance.
    NonceTooHigh,
    /// Hold the request open indefinitely to simulate an in-flight publish on the wire.
    HangInFlight,
    /// Return a JSON-RPC `already known` error (tx already in mempool).
    AlreadyKnown,
}

/// Transport that forwards non-publish RPCs to Anvil while intercepting
/// `eth_sendRawTransaction` and notifying the test when the call is reached.
///
/// Hand-rolled because the test must sign against real Anvil fee/gas/nonce RPCs
/// and then pause or fail `eth_sendRawTransaction` at a deterministic point.
#[derive(Debug, Clone)]
pub struct InterceptPublish {
    inner: BoxTransport,
    mode: PublishIntercept,
    notified: Arc<Notify>,
}

impl tower::Service<RequestPacket> for InterceptPublish {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: RequestPacket) -> Self::Future {
        let is_publish = request.method_names().any(|method| method == "eth_sendRawTransaction");
        if !is_publish {
            return self.inner.call(request);
        }
        let mode = self.mode;
        let notified = Arc::clone(&self.notified);
        Box::pin(async move {
            notified.notify_one();
            match mode {
                PublishIntercept::NonceTooHigh => {
                    Err(TransportError::ErrorResp(alloy_json_rpc::ErrorPayload {
                        code: -32000,
                        message: "nonce too high".into(),
                        data: None,
                    }))
                }
                PublishIntercept::HangInFlight => std::future::pending().await,
                PublishIntercept::AlreadyKnown => {
                    Err(TransportError::ErrorResp(alloy_json_rpc::ErrorPayload {
                        code: -32000,
                        message: "already known".into(),
                        data: None,
                    }))
                }
            }
        })
    }
}

/// Creates a [`SimpleTxManager`] backed by Anvil with `eth_sendRawTransaction`
/// intercepted according to `mode`.
pub async fn setup_with_intercepted_publish(
    config: TxManagerConfig,
    mode: PublishIntercept,
) -> (SimpleTxManager<RootProvider>, alloy_node_bindings::AnvilInstance, Arc<Notify>) {
    let (provider, wallet, anvil) = setup_anvil();
    let notified = Arc::new(Notify::new());
    let transport = InterceptPublish {
        inner: provider.client().transport().clone(),
        mode,
        notified: Arc::clone(&notified),
    };
    let provider = RootProvider::new(RpcClient::new(transport, true));
    let (manager, anvil) = setup_manager(provider, wallet, anvil, config).await;
    (manager, anvil, notified)
}

/// Runtime wrapper around [`TokioRuntime`] that notifies a waiter when `sleep()`
/// is entered for `watched_duration`.
#[derive(Debug, Clone)]
pub struct NotifySleepRuntime {
    inner: TokioRuntime,
    watched_duration: Duration,
    sleep_entered: Arc<Notify>,
}

impl Clock for NotifySleepRuntime {
    fn now(&self) -> Duration {
        self.inner.now()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        if duration == self.watched_duration {
            self.sleep_entered.notify_one();
        }
        self.inner.sleep(duration)
    }

    fn interval(&self, period: Duration) -> BoxStream<'static, ()> {
        self.inner.interval(period)
    }
}

impl Spawner for NotifySleepRuntime {
    fn spawn<F>(&self, future: F) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.inner.spawn(future)
    }
}

impl Cancellation for NotifySleepRuntime {
    fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.inner.cancelled()
    }

    fn cancel(&self) {
        self.inner.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    fn child(&self) -> Self {
        Self {
            inner: self.inner.child(),
            watched_duration: self.watched_duration,
            sleep_entered: Arc::clone(&self.sleep_entered),
        }
    }
}

/// Creates a [`SimpleTxManager`] backed by Anvil with `eth_sendRawTransaction`
/// intercepted according to `mode`, plus a [`Notify`] that fires when the runtime
/// enters `sleep(watched_sleep_duration)`.
pub async fn setup_with_intercepted_publish_and_sleep_notify(
    config: TxManagerConfig,
    mode: PublishIntercept,
    watched_sleep_duration: Duration,
) -> (
    SimpleTxManager<RootProvider, NotifySleepRuntime>,
    alloy_node_bindings::AnvilInstance,
    Arc<Notify>,
) {
    let (provider, wallet, anvil) = setup_anvil();
    let publish_notified = Arc::new(Notify::new());
    let transport = InterceptPublish {
        inner: provider.client().transport().clone(),
        mode,
        notified: publish_notified,
    };
    let provider = RootProvider::new(RpcClient::new(transport, true));
    let sleep_entered = Arc::new(Notify::new());
    let runtime = NotifySleepRuntime {
        inner: TokioRuntime::new(),
        watched_duration: watched_sleep_duration,
        sleep_entered: Arc::clone(&sleep_entered),
    };
    let manager = SimpleTxManager::from_wallet_with_runtime(
        runtime,
        provider,
        wallet,
        config,
        anvil.chain_id(),
        Arc::new(NoopTxMetrics),
    )
    .await
    .expect("should create manager");
    (manager, anvil, sleep_entered)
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
