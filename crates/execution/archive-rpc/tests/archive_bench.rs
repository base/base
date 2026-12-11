//! Store calls and wall time of executions over archived state.
//!
//! Part one replays one large call key by key through the archive's state provider, which is
//! the set of reads the EVM makes (it reads each key once), with the store behind a transport
//! that counts store calls by kind and can add a fixed round trip per call. A contract's read
//! call loads 200 slots and 40 accounts at block [`BASE`]. Of those keys, 120 change in the
//! prefetched blocks `BASE + 1..=BASE + 8` (hot), 80 change later in five blocks (warm: ten
//! changeset rows, shared by several keys each) and 40 never change again (cold: the node's
//! state at the archive head). Each run is the point path (`prefetch_bytes` 0), or the cached
//! path on a fresh reader (cold) and then again on the same reader (warm), at 0 and 20 ms per
//! store call. The counts are asserted exactly; wall times are printed, never asserted. The
//! answers are asserted identical on every path, and equal to the node's own answers captured
//! before it pruned the block.
//!
//! Part two sends real RPC requests to the pruned node: the large `eth_call`, then
//! `debug_traceBlockByNumber` (`callTracer`) and `trace_block` of a heavy block ([`HEAVY`]),
//! each cold and then warm. The node's store client goes through a TCP proxy that delays every
//! request by `BENCH_STORE_RTT_MS` (default 0), and store calls are read from the reader's
//! per-request histogram. Answers equal the node's own before it pruned.
//!
//! This is its own test binary because node reads and store calls are counted with
//! process-wide metrics.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use alloy_consensus::Sealed;
use alloy_eips::{Decodable2718, Encodable2718};
use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_rpc_client::RpcClient;
use base_archive::{BlockVerifier, HistoryExporter, HistoryReader};
use base_archive_rpc::{
    ArchiveArgs, ArchiveConverter, ArchiveExecutor, ArchiveExtension, ArchiveHistory,
    ArchiveProvider, DEFAULT_CALL_BUDGET, DEFAULT_MAX_SPECULATIVE_KEYS, DEFAULT_SPECULATIVE_PASSES,
    DEFAULT_SPECULATIVE_READS, ExecutionBudgets, ExowareArchiveArgs, NEGATIVE_TX_HASH_CAPACITY,
    NEGATIVE_TX_HASH_TTL, NegativeTxCache, ProviderSource, RETENTION_TTL, RetentionCache,
    SpeculationConfig,
};
use base_common_consensus::BaseTxEnvelope;
use base_common_rpc_types::BaseTransactionRequest;
use base_execution_base_tx_rpc_node::TxBaseRpcExtension;
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::BaseEvmConfig;
use base_execution_rpc::{ExecutionKind, PrunedHistory, PrunedState};
use base_exoware_archive::{
    ArchiveConfig, ArchiveStore, DEFAULT_CACHE_BYTES, DEFAULT_PREFETCH_BYTES, ExowareArchive,
    ExowareExporter, ExowareHistoryReader, ExowareReaderOptions, ExowareStore, PublisherOptions,
    ReaderLimits,
};
use base_node_runner::test_utils::{
    L1_BLOCK_INFO_DEPOSIT_TX, LocalNodeRetention, RethRpcModule, RpcModuleSelection, TestHarness,
};
use base_protocol::BaseTimeUpdateTx;
use base_test_utils::{Account, build_test_genesis};
use exoware_sdk::{
    StoreClient,
    transport::{BoxFuture, ClientBody, ClientTransport, PreferZstdHttpClient, Request, Response},
};
use reth_chainspec::EthChainSpec;
use reth_node_core::args::{PruningArgs, StaticFilesArgs};
use reth_prune_types::PruneSegment;
use reth_storage_api::{
    BlockHashReader, PruneCheckpointReader, StateProvider, StateProviderBox, errors::ProviderError,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};

/// Blocks per archive segment.
const BLOCKS_PER_SEGMENT: u64 = 8;
/// Blocks the node keeps.
const RETENTION: u64 = 64;
/// Archive namespace.
const NAMESPACE: &str = "bench-archive/";
/// Upper bound for the whole run.
const BENCH_TIMEOUT: Duration = Duration::from_secs(600);
/// Upper bound for the exporter to catch up.
const EXPORT_TIMEOUT: Duration = Duration::from_secs(60);
/// Block the call reads the state of.
const BASE: u64 = 2;
/// Slots the call reads.
const SLOTS: u64 = 200;
/// Accounts the call reads, at `0x1000 + j`.
const ACCOUNTS: u64 = 40;
/// Hot slots `0..HOT_SLOTS` and accounts `0..HOT_ACCOUNTS` change in `BASE + 1..=BASE + 8`.
const HOT_SLOTS: u64 = 100;
/// See [`HOT_SLOTS`].
const HOT_ACCOUNTS: u64 = 20;
/// Warm slots `HOT_SLOTS..WARM_SLOTS` and accounts `HOT_ACCOUNTS..WARM_ACCOUNTS` change in
/// [`WARM_BLOCKS`]; the rest never change after [`BASE`].
const WARM_SLOTS: u64 = 170;
/// See [`WARM_SLOTS`].
const WARM_ACCOUNTS: u64 = 30;
/// Blocks the warm keys change in.
const WARM_BLOCKS: std::ops::RangeInclusive<u64> = 11..=15;
/// The heavy block: reader calls, zero-value calls and transfers (see [`build_chain`]).
const HEAVY: u64 = 16;
/// Reader contracts the heavy block calls.
const READERS: u64 = 4;
/// Zero-value calls of the heavy block, to never-funded accounts `0x3000 + j`, which they leave
/// unchanged.
const HEAVY_CALLS: u64 = 40;
/// Transfers of the heavy block, to new accounts `0x4000 + j`.
const HEAVY_TRANSFERS: u64 = 16;
/// Caller of the read call, never used otherwise (a cold account).
const CALLER: Address = Address::with_last_byte(0xbe);
/// Fixed round trip added per store call in the latency runs.
const RTT: Duration = Duration::from_millis(20);
/// The node's default `eth_call` budget (`--archive.exoware.call-budget`).
const DEFAULT_BUDGET: Duration = DEFAULT_CALL_BUDGET;
/// Raised budget of the diagnostic runs, so a slow run finishes and is measured.
const DIAGNOSTIC_BUDGET: Duration = Duration::from_secs(120);

/// Runtime code. With calldata it stores each 64-byte `(slot, value)` pair; without, it returns
/// the sum of slots `0..200` and of the balances of `0x1000..0x1028`.
const TOUCHER: [u8; 86] = [
    0x36, 0x15, 0x60, 0x1f, 0x57, 0x60, 0x00, 0x5b, 0x80, 0x36, 0x11, 0x15, 0x60, 0x1d, 0x57, 0x80,
    0x60, 0x20, 0x01, 0x35, 0x81, 0x35, 0x55, 0x60, 0x40, 0x01, 0x60, 0x07, 0x56, 0x5b, 0x00, 0x5b,
    0x60, 0x00, 0x60, 0x00, 0x5b, 0x80, 0x54, 0x90, 0x91, 0x01, 0x90, 0x60, 0x01, 0x01, 0x80, 0x60,
    0xc8, 0x11, 0x60, 0x24, 0x57, 0x50, 0x60, 0x00, 0x5b, 0x80, 0x61, 0x10, 0x00, 0x01, 0x31, 0x90,
    0x91, 0x01, 0x90, 0x60, 0x01, 0x01, 0x80, 0x60, 0x28, 0x11, 0x60, 0x38, 0x57, 0x50, 0x60, 0x00,
    0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
];

/// Init code returning `runtime` (86 bytes).
fn init_code(runtime: [u8; 86]) -> Bytes {
    let mut code = vec![0x60, 0x56, 0x60, 0x0c, 0x60, 0x00, 0x39, 0x60, 0x56, 0x60, 0x00, 0xf3];
    code.extend_from_slice(&runtime);
    code.into()
}

/// Reader contract `k`: [`TOUCHER`] reading its own slots `0..40` and the balances of the ten
/// never-funded accounts at `0x2000 + 0x100 k`.
const fn reader_code(k: u64) -> [u8; 86] {
    let mut code = TOUCHER;
    code[48] = 40;
    code[59] = 0x20 + k as u8;
    code[72] = 10;
    code
}

/// Account `j` the call reads.
fn account(j: u64) -> Address {
    Address::from_word(B256::from(U256::from(0x1000 + j)))
}

/// The harness's L1 info deposit with a per-block source hash.
fn l1_info_deposit(number: u64) -> Bytes {
    let BaseTxEnvelope::Deposit(deposit) =
        BaseTxEnvelope::decode_2718(&mut L1_BLOCK_INFO_DEPOSIT_TX.as_ref())
            .expect("deposit decodes")
    else {
        panic!("L1 info transaction must be a deposit");
    };
    let mut deposit = deposit.into_inner();
    deposit.source_hash = B256::from(U256::from(number));
    BaseTxEnvelope::Deposit(Sealed::new(deposit)).encoded_2718().into()
}

/// The `BaseTime` deposit for block `number`.
fn base_time_deposit(number: u64) -> Bytes {
    BaseTimeUpdateTx::new(200)
        .expect("200 ms component is valid")
        .into_deposit_tx(number)
        .encoded_2718()
        .into()
}

/// A node that keeps only the last [`RETENTION`] blocks of history.
fn short_retention() -> LocalNodeRetention {
    LocalNodeRetention {
        pruning: PruningArgs {
            block_interval: Some(1),
            minimum_distance: Some(RETENTION),
            bodies_distance: Some(RETENTION),
            receipts_distance: Some(RETENTION),
            account_history_distance: Some(RETENTION),
            storage_history_distance: Some(RETENTION),
            ..Default::default()
        },
        static_files: StaticFilesArgs {
            blocks_per_file_transactions: Some(BLOCKS_PER_SEGMENT),
            blocks_per_file_receipts: Some(BLOCKS_PER_SEGMENT),
            blocks_per_file_transaction_senders: Some(BLOCKS_PER_SEGMENT),
            blocks_per_file_account_change_sets: Some(BLOCKS_PER_SEGMENT),
            blocks_per_file_storage_change_sets: Some(BLOCKS_PER_SEGMENT),
            ..Default::default()
        },
    }
}

/// Sends one JSON-RPC request and returns the result, or the error code and message as JSON.
async fn call(client: &RpcClient, method: &'static str, params: Value) -> Value {
    match client.request::<_, Value>(method, params).await {
        Ok(value) => value,
        Err(err) => err.as_error_resp().map_or_else(
            || json!({ "transport": err.to_string() }),
            |payload| json!({ "code": payload.code, "message": payload.message }),
        ),
    }
}

/// Builds blocks with Alice's transactions, tracking her nonce.
struct ChainBuilder<'a> {
    /// Node.
    harness: &'a TestHarness,
    /// Contract the call reads.
    toucher: Address,
    /// Alice's next nonce.
    nonce: u64,
}

impl ChainBuilder<'_> {
    /// Alice's write of `pairs` into the contract, split into transactions that fit her gas.
    fn writes(&mut self, pairs: &[(u64, u64)]) -> Vec<Bytes> {
        pairs
            .chunks(16)
            .map(|chunk| {
                let input: Vec<u8> = chunk
                    .iter()
                    .flat_map(|(slot, value)| {
                        [B256::from(U256::from(*slot)).0, B256::from(U256::from(*value)).0].concat()
                    })
                    .collect();
                let request = BaseTransactionRequest::default()
                    .to(self.toucher)
                    .input(input.into())
                    .nonce(self.nonce);
                self.nonce += 1;
                Account::Alice.sign_txn_request(request).expect("write tx").0
            })
            .collect()
    }

    /// Alice's transfers of `value` wei to each of `accounts`.
    fn transfers(&mut self, accounts: &[u64], value: u64) -> Vec<Bytes> {
        accounts
            .iter()
            .map(|j| {
                let request = BaseTransactionRequest::default()
                    .to(account(*j))
                    .value(U256::from(value))
                    .nonce(self.nonce);
                self.nonce += 1;
                Account::Alice.sign_txn_request(request).expect("transfer tx").0
            })
            .collect()
    }

    /// Alice's zero-value calls with no data to each of `targets`.
    fn calls(&mut self, targets: &[Address]) -> Vec<Bytes> {
        self.payments(targets, 0)
    }

    /// Alice's payments of `value` wei to each of `targets`.
    fn payments(&mut self, targets: &[Address], value: u64) -> Vec<Bytes> {
        targets
            .iter()
            .map(|to| {
                let request = BaseTransactionRequest::default()
                    .to(*to)
                    .value(U256::from(value))
                    .nonce(self.nonce);
                self.nonce += 1;
                Account::Alice.sign_txn_request(request).expect("payment tx").0
            })
            .collect()
    }

    /// Builds block `number` holding `txs` after its deposits.
    async fn block(&self, number: u64, txs: Vec<Bytes>) {
        let mut all = vec![l1_info_deposit(number), base_time_deposit(number)];
        all.extend(txs);
        self.harness.build_block_from_transactions(all).await.expect("block");
        assert_eq!(self.harness.latest_block().number, number, "block {number} is the head");
    }
}

/// Builds the bench chain: the contract and [`READERS`] reader contracts in block 1, every slot
/// and account set in block [`BASE`], hot keys changed in `BASE + 1..=BASE + 8` (slots `0..10`
/// and every hot account twice), warm keys in [`WARM_BLOCKS`], then the heavy block [`HEAVY`]:
/// a call to each reader (40 of its slots and 10 never-funded balances each), zero-value calls
/// to never-funded accounts (unchanged recipients), transfers to new accounts and a write
/// of the contract's slots `200..216`, none of which the call at [`BASE`] or at the last warm
/// block reads. Returns the contract.
async fn build_chain(harness: &TestHarness) -> Address {
    let (deploy, toucher, _) =
        Account::Deployer.create_deployment_tx(init_code(TOUCHER), 0).expect("deployment tx");
    let mut deploys = vec![deploy];
    let mut readers = Vec::new();
    for k in 0..READERS {
        let (deploy, reader, _) = Account::Deployer
            .create_deployment_tx(init_code(reader_code(k)), k + 1)
            .expect("reader deployment tx");
        deploys.push(deploy);
        readers.push(reader);
    }
    let mut chain = ChainBuilder { harness, toucher, nonce: 0 };
    chain.block(1, deploys).await;
    let all: Vec<(u64, u64)> = (0..SLOTS).map(|slot| (slot, 1_000 + slot)).collect();
    let accounts: Vec<u64> = (0..ACCOUNTS).collect();
    let mut txs = chain.writes(&all);
    txs.extend(chain.transfers(&accounts, 1));
    chain.block(BASE, txs).await;
    for number in BASE + 1..=BASE + 8 {
        let offset = number - BASE - 1;
        let mut slots: Vec<(u64, u64)> = (0..HOT_SLOTS)
            .filter(|slot| slot % 8 == offset)
            .map(|slot| (slot, 2_000 + slot + number))
            .collect();
        if number == BASE + 8 {
            slots
                .extend((0..10).filter(|slot| slot % 8 != offset).map(|slot| (slot, 3_000 + slot)));
        }
        let hot: Vec<u64> =
            (0..HOT_ACCOUNTS).filter(|j| j % 8 == offset || (j + 1) % 8 == offset).collect();
        let mut txs = chain.writes(&slots);
        txs.extend(chain.transfers(&hot, number));
        chain.block(number, txs).await;
    }
    for (index, number) in WARM_BLOCKS.enumerate() {
        let index = index as u64;
        let slots: Vec<(u64, u64)> = (HOT_SLOTS..WARM_SLOTS)
            .filter(|slot| (slot - HOT_SLOTS) % 5 == index)
            .map(|slot| (slot, 4_000 + slot))
            .collect();
        let warm: Vec<u64> =
            (HOT_ACCOUNTS..WARM_ACCOUNTS).filter(|j| (j - HOT_ACCOUNTS) % 5 == index).collect();
        let mut txs = chain.writes(&slots);
        txs.extend(chain.transfers(&warm, number));
        chain.block(number, txs).await;
    }
    let mut txs = chain.calls(&readers);
    let untouched: Vec<Address> =
        (0..HEAVY_CALLS).map(|j| Address::from_word(B256::from(U256::from(0x3000 + j)))).collect();
    txs.extend(chain.calls(&untouched));
    let fresh: Vec<Address> = (0..HEAVY_TRANSFERS)
        .map(|j| Address::from_word(B256::from(U256::from(0x4000 + j))))
        .collect();
    txs.extend(chain.payments(&fresh, 1));
    txs.extend(chain.writes(&(SLOTS..SLOTS + 16).map(|slot| (slot, slot)).collect::<Vec<_>>()));
    chain.block(HEAVY, txs).await;
    toucher
}

/// Waits until the archive's highest marker is at least `segment`; returns it.
async fn wait_for_segment(store: &ExowareStore, segment: u64) -> u64 {
    tokio::time::timeout(EXPORT_TIMEOUT, async {
        loop {
            let highest = ExowareArchive::<ExowareStore>::highest_marker(&store.session())
                .await
                .expect("marker read");
            if let Some(highest) = highest.filter(|h| h.segment >= segment) {
                return highest.segment;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("exporter did not publish segment {segment} in time"))
}

/// A store transport that counts calls by RPC path and waits a fixed round trip before each.
#[derive(Clone, Debug)]
struct CountingTransport {
    /// Real transport.
    inner: PreferZstdHttpClient,
    /// Calls per RPC path.
    calls: Arc<Mutex<BTreeMap<String, usize>>>,
    /// Round trip added to every call.
    rtt: Arc<Mutex<Duration>>,
}

impl ClientTransport for CountingTransport {
    type ResponseBody = <PreferZstdHttpClient as ClientTransport>::ResponseBody;
    type Error = <PreferZstdHttpClient as ClientTransport>::Error;

    fn send(
        &self,
        request: Request<ClientBody>,
    ) -> BoxFuture<'static, Result<Response<Self::ResponseBody>, Self::Error>> {
        *self.calls.lock().expect("calls").entry(request.uri().path().to_string()).or_default() +=
            1;
        let rtt = *self.rtt.lock().expect("rtt");
        let sent = self.inner.send(request);
        Box::pin(async move {
            tokio::time::sleep(rtt).await;
            sent.await
        })
    }
}

/// Store calls of one run, by kind, and node reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Calls {
    /// `Get`.
    get: usize,
    /// `Range` (posting, marker and prefetch ranges).
    range: usize,
    /// `GetMany`.
    get_many: usize,
    /// Account and storage reads of the node's state at the archive head.
    node_state: u64,
    /// Checks of the node's hash at the archive head.
    node_head: u64,
}

impl Calls {
    /// Store calls in total.
    const fn store(&self) -> usize {
        self.get + self.range + self.get_many
    }
}

/// Values of every replayed key, in key order.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Values {
    /// `(nonce, balance, code hash)` of each account, `None` when absent.
    accounts: Vec<Option<(u64, U256, Option<B256>)>>,
    /// Each slot's value.
    slots: Vec<U256>,
}

/// The keys the read call loads, in the order the EVM loads them.
#[derive(Debug, Clone)]
struct Keys {
    /// Accounts.
    accounts: Vec<Address>,
    /// Slots.
    slots: Vec<(Address, B256)>,
}

/// One run's outcome.
#[derive(Debug)]
struct Run {
    /// Values read, or the first error.
    values: Result<Values, String>,
    /// Conclusion of the execution: `Ok` or the error the RPC would turn into 4444.
    concluded: Result<(), String>,
    /// Store and node calls.
    calls: Calls,
    /// Wall time from opening the state through its conclusion.
    wall: Duration,
}

/// The process-wide value of counter `name`, from the node's Prometheus recorder.
fn counter(name: &str) -> u64 {
    let rendered = reth_node_metrics::recorder::install_prometheus_recorder().handle().render();
    rendered
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
        .map_or(0, |value| value.trim().parse().expect("counter value"))
}

/// Reads every key of `keys` from `state`, stopping at the first error as the EVM does.
fn replay(state: &StateProviderBox, keys: &Keys) -> Result<Values, ProviderError> {
    let mut accounts = Vec::with_capacity(keys.accounts.len());
    for address in &keys.accounts {
        accounts.push(state.basic_account(address)?.map(|a| (a.nonce, a.balance, a.bytecode_hash)));
    }
    let mut slots = Vec::with_capacity(keys.slots.len());
    for (address, slot) in &keys.slots {
        slots.push(state.storage(*address, *slot)?.unwrap_or_default());
    }
    Ok(Values { accounts, slots })
}

/// How one replay runs.
#[derive(Debug, Clone, Copy)]
struct Setup {
    /// Round trip added to every store call.
    rtt: Duration,
    /// Execution budget.
    budget: Duration,
}

/// The archive's history hook over a counted store, as the node's extension builds it.
struct Bench<P> {
    /// Counted store transport.
    transport: CountingTransport,
    /// Store over the counted transport.
    store: Arc<ExowareStore>,
    /// Node provider.
    provider: P,
    /// Chain spec.
    chain_spec: Arc<BaseChainSpec>,
    /// Runtime of the archive reads.
    executor: Arc<ArchiveExecutor>,
}

impl<P: ArchiveProvider> Bench<P> {
    /// A new archive reader over the counted store, whose cache starts empty.
    async fn handle(&self, prefetch_bytes: usize, cache_bytes: usize) -> Arc<ExowareHistoryReader> {
        let handle = Arc::new(ExowareHistoryReader::new(
            Arc::clone(&self.store),
            Arc::new(ProviderSource::new(self.provider.clone())),
            BlockVerifier::new(Arc::clone(&self.chain_spec)),
            self.chain_spec.chain().id(),
            self.chain_spec.genesis_hash(),
            ExowareReaderOptions {
                // A warm run reuses the cold run's head however long the cold run took, so the
                // counts do not depend on the round trip.
                limits: ReaderLimits {
                    head_ttl: Duration::from_secs(3600),
                    cache_bytes,
                    ..ReaderLimits::default()
                },
                budget: Duration::from_secs(60),
                retry_after: RETENTION_TTL,
                prefetch_bytes,
            },
        ));
        handle.reader().await.expect("reader opens");
        handle
    }

    /// Replays `keys` over the archived state at `number` (hash `hash`) through `archive` with
    /// `setup`.
    async fn run(
        &self,
        archive: &Arc<ExowareHistoryReader>,
        number: u64,
        hash: B256,
        keys: &Keys,
        setup: Setup,
    ) -> Run {
        let history = ArchiveHistory {
            archive: Arc::clone(archive) as Arc<dyn HistoryReader>,
            provider: self.provider.clone(),
            converter: ArchiveConverter::new(Arc::clone(&self.chain_spec)),
            retention: RetentionCache::new(RETENTION_TTL),
            executor: Arc::clone(&self.executor),
            budgets: ExecutionBudgets { call: setup.budget, trace: setup.budget },
            negative_tx_hashes: Arc::new(NegativeTxCache::new(
                NEGATIVE_TX_HASH_CAPACITY,
                NEGATIVE_TX_HASH_TTL,
            )),
            lookup_pruning: false,
            speculative_passes: DEFAULT_SPECULATIVE_PASSES,
            speculative_reads: Arc::new(Semaphore::new(DEFAULT_SPECULATIVE_READS)),
            speculative_queue: Arc::new(Semaphore::new(
                SpeculationConfig::default().queue_capacity(),
            )),
            speculative_runners: Arc::new(Semaphore::new(DEFAULT_SPECULATIVE_READS)),
            speculative_max_keys: DEFAULT_MAX_SPECULATIVE_KEYS,
            evm_config: BaseEvmConfig::base(Arc::clone(&self.chain_spec)),
        };
        self.transport.calls.lock().expect("calls").clear();
        *self.transport.rtt.lock().expect("rtt") = setup.rtt;
        let (state_reads, head_checks) = (
            counter("reth_base_archive_node_state_reads"),
            counter("reth_base_archive_node_head_checks"),
        );
        let started = Instant::now();
        let (values, concluded) =
            match history.state_at(number, hash, ExecutionKind::Call, started, None).await {
                Ok(PrunedState { state, conclude, .. }) => {
                    let keys = keys.clone();
                    let values = tokio::task::spawn_blocking(move || replay(&state, &keys))
                        .await
                        .expect("replay task")
                        .map_err(|err| err.to_string());
                    (values, conclude.await.map_err(|err| err.to_string()))
                }
                Err(err) => (Err(err.to_string()), Err(err.to_string())),
            };
        let wall = started.elapsed();
        *self.transport.rtt.lock().expect("rtt") = Duration::ZERO;
        let calls = self.transport.calls.lock().expect("calls").clone();
        let count = |method: &str| {
            calls.get(&format!("/store.query.v1.Service/{method}")).copied().unwrap_or(0)
        };
        let calls = Calls {
            get: count("Get"),
            range: count("Range"),
            get_many: count("GetMany"),
            node_state: counter("reth_base_archive_node_state_reads") - state_reads,
            node_head: counter("reth_base_archive_node_head_checks") - head_checks,
        };
        Run { values, concluded, calls, wall }
    }
}

/// Decodes the result of `method` at `params`, panicking with the whole response otherwise.
async fn result<T: serde::de::DeserializeOwned>(
    client: &RpcClient,
    method: &'static str,
    params: Value,
) -> T {
    let response = call(client, method, params.clone()).await;
    serde_json::from_value(response.clone())
        .unwrap_or_else(|err| panic!("{method} {params}: {err}; response {response}"))
}

/// The node's own answers for `keys` at `number`, read over RPC while it holds the block.
async fn reference(client: &RpcClient, keys: &Keys, number: u64) -> Values {
    let tag = format!("0x{number:x}");
    let mut accounts = Vec::new();
    for address in &keys.accounts {
        let balance: U256 = result(client, "eth_getBalance", json!([address, tag])).await;
        let nonce: U256 = result(client, "eth_getTransactionCount", json!([address, tag])).await;
        let code: Bytes = result(client, "eth_getCode", json!([address, tag])).await;
        let exists = !(balance.is_zero() && nonce.is_zero() && code.is_empty());
        accounts.push(
            exists.then(|| {
                (nonce.to::<u64>(), balance, (!code.is_empty()).then(|| keccak256(&code)))
            }),
        );
    }
    let mut slots = Vec::new();
    for (address, slot) in &keys.slots {
        let value: B256 = result(client, "eth_getStorageAt", json!([address, slot, tag])).await;
        slots.push(U256::from_be_bytes(value.0));
    }
    Values { accounts, slots }
}

/// The keys the read call loads at `number`, from the node's `prestateTracer`: every account
/// it lists (callers first as the EVM loads them) and every slot.
async fn traced_keys(client: &RpcClient, toucher: Address, number: u64) -> Keys {
    let trace = call(
        client,
        "debug_traceCall",
        json!([
            { "from": CALLER, "to": toucher },
            format!("0x{number:x}"),
            { "tracer": "prestateTracer" }
        ]),
    )
    .await;
    let accounts = trace.as_object().unwrap_or_else(|| panic!("prestate trace: {trace}"));
    let mut keys = Keys { accounts: Vec::new(), slots: Vec::new() };
    for (address, state) in accounts {
        let address: Address = address.parse().expect("address");
        keys.accounts.push(address);
        for slot in state.get("storage").and_then(Value::as_object).into_iter().flatten() {
            keys.slots.push((address, slot.0.parse().expect("slot")));
        }
    }
    keys
}

/// The process-wide value of sample `name` (such as a histogram's `_sum`), 0 when absent.
fn sample(name: &str) -> f64 {
    let rendered = reth_node_metrics::recorder::install_prometheus_recorder().handle().render();
    rendered
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
        .map_or(0.0, |value| value.trim().parse().expect("sample value"))
}

/// Archive requests concluded and their store calls so far, from the reader's histogram.
fn store_reads() -> (u64, u64) {
    let name = "reth_base_exoware_archive_request_store_reads";
    (sample(&format!("{name}_count")) as u64, sample(&format!("{name}_sum")) as u64)
}

/// A TCP proxy in front of the store that delays every byte sent to it by a settable time,
/// so each store request waits that long more, while requests in flight stay concurrent.
#[derive(Debug, Clone)]
struct DelayProxy {
    /// Store URL through the proxy.
    url: String,
    /// Delay added to each request.
    delay: Arc<Mutex<Duration>>,
}

impl DelayProxy {
    /// Starts a proxy to the store at `upstream` (an `http://host:port` URL).
    async fn start(upstream: &str) -> Self {
        let target = upstream.trim_start_matches("http://").trim_end_matches('/').to_string();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("proxy binds");
        let url = format!("http://{}", listener.local_addr().expect("proxy address"));
        let delay = Arc::new(Mutex::new(Duration::ZERO));
        let shared = Arc::clone(&delay);
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let (target, delay) = (target.clone(), Arc::clone(&shared));
                tokio::spawn(async move {
                    let Ok(server) = TcpStream::connect(&target).await else { return };
                    let _ = (client.set_nodelay(true), server.set_nodelay(true));
                    let (mut client_read, mut client_write) = client.into_split();
                    let (mut server_read, mut server_write) = server.into_split();
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
                    let upstream = tokio::spawn(async move {
                        while let Some((due, bytes)) = rx.recv().await {
                            tokio::time::sleep_until(due.into()).await;
                            if server_write.write_all(&bytes).await.is_err() {
                                return;
                            }
                        }
                    });
                    let reader = tokio::spawn(async move {
                        let mut buf = vec![0u8; 64 * 1024];
                        while let Ok(n) = client_read.read(&mut buf).await {
                            let due = Instant::now() + *delay.lock().expect("delay");
                            if n == 0 || tx.send((due, buf[..n].to_vec())).is_err() {
                                return;
                            }
                        }
                    });
                    let _ = tokio::io::copy(&mut server_read, &mut client_write).await;
                    reader.abort();
                    upstream.abort();
                });
            }
        });
        Self { url, delay }
    }
}

/// One RPC request's outcome over the pruned node.
#[derive(Debug)]
struct Measured {
    /// The response.
    response: Value,
    /// Archive requests it concluded.
    requests: u64,
    /// Store calls of those requests.
    store_calls: u64,
    /// Wall time.
    wall: Duration,
}

/// Sends `method` with `params` and measures it.
async fn measure(client: &RpcClient, method: &'static str, params: Value) -> Measured {
    let (requests, calls) = store_reads();
    let started = Instant::now();
    let response = call(client, method, params).await;
    let wall = started.elapsed();
    let (requests_after, calls_after) = store_reads();
    Measured {
        response,
        requests: requests_after - requests,
        store_calls: calls_after - calls,
        wall,
    }
}

/// Builds the bench chain, prunes it on the node, then runs part one (key replay, exact store
/// calls per path, cold and warm, at 0 and 20 ms) and part two (RPC requests through the
/// pruned node, cold and warm) and prints both tables. Values are asserted equal across runs
/// and to the node's own answers before pruning.
#[tokio::test(flavor = "multi_thread")]
async fn large_execution_store_calls() {
    tokio::time::timeout(BENCH_TIMEOUT, async {
        let rpc_rtt = Duration::from_millis(
            std::env::var("BENCH_STORE_RTT_MS").ok().and_then(|ms| ms.parse().ok()).unwrap_or(0),
        );
        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let proxy = DelayProxy::start(&url).await;
        let direct =
            Arc::new(ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store"));
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let args = ArchiveArgs {
            exoware: ExowareArchiveArgs {
                archive_exoware_url: Some(proxy.url.clone()),
                archive_exoware_namespace: NAMESPACE.to_string(),
                archive_exoware_segment_blocks: BLOCKS_PER_SEGMENT,
                archive_exoware_timeout: Duration::from_secs(2),
                archive_exoware_min_retention_margin: 32,
                ..ExowareArchiveArgs::default()
            },
            ..ArchiveArgs::default()
        };
        let harness = TestHarness::builder()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_retention(short_retention())
            .with_rpc_modules(RpcModuleSelection::from([
                RethRpcModule::Eth,
                RethRpcModule::Debug,
                RethRpcModule::Trace,
            ]))
            .with_ext::<TxBaseRpcExtension>(())
            .with_ext::<ArchiveExtension>(args)
            .build()
            .await
            .expect("node starts");
        let client = harness.rpc_client().expect("rpc client");
        let (stop_export, export_shutdown) = tokio::sync::oneshot::channel::<()>();
        let exporter = ExowareExporter {
            store: Arc::clone(&direct),
            verifier: BlockVerifier::new(Arc::clone(&chain_spec)),
            config: ArchiveConfig::new(
                chain_spec.chain().id(),
                chain_spec.genesis_hash(),
                BLOCKS_PER_SEGMENT,
                0,
                None,
            )
            .expect("config"),
            options: PublisherOptions {
                idle_interval: Duration::from_millis(50),
                ..PublisherOptions::default()
            },
            provision: true,
        };
        let export_source = Arc::new(
            ProviderSource::for_export(harness.blockchain_provider()).expect("export source"),
        );
        let exporter_task = tokio::spawn(Box::new(exporter).run(
            export_source,
            Box::new(|_| Ok(())),
            tokio::sync::watch::Sender::new(None),
            Box::pin(async move {
                let _ = export_shutdown.await;
            }),
        ));
        let toucher = build_chain(&harness).await;
        let read = json!({ "from": CALLER, "to": toucher });
        let base_tag = format!("0x{BASE:x}");
        let heavy_tag = format!("0x{HEAVY:x}");
        let keys = traced_keys(&client, toucher, BASE).await;
        let expected = reference(&client, &keys, BASE).await;
        let output = call(&client, "eth_call", json!([read, base_tag])).await;
        let prestate = call(
            &client,
            "debug_traceCall",
            json!([read, base_tag, { "tracer": "prestateTracer" }]),
        )
        .await;
        let call_tracer = json!({ "tracer": "callTracer" });
        let heavy_trace =
            call(&client, "debug_traceBlockByNumber", json!([heavy_tag, call_tracer])).await;
        let heavy_parity = call(&client, "trace_block", json!([heavy_tag])).await;
        let heavy_txs = heavy_trace.as_array().map_or(0, Vec::len);
        assert_eq!(
            heavy_txs as u64,
            2 + READERS + HEAVY_CALLS + HEAVY_TRANSFERS + 1,
            "the heavy block traces every transaction: {heavy_trace}"
        );
        let small = Keys {
            accounts: vec![account(WARM_ACCOUNTS)],
            slots: (WARM_SLOTS..WARM_SLOTS + 3)
                .map(|slot| (toucher, B256::from(U256::from(slot))))
                .collect(),
        };
        // The last warm block; its prefetched block (the heavy block) changes none of its keys.
        let small_block = *WARM_BLOCKS.end();
        let small_expected = reference(&client, &small, small_block).await;
        println!(
            "keys: {} accounts {:?}, {} slots",
            keys.accounts.len(),
            keys.accounts,
            keys.slots.len()
        );

        let provider = harness.blockchain_provider();
        while provider
            .get_prune_checkpoint(PruneSegment::StorageHistory)
            .expect("checkpoint read")
            .and_then(|c| c.block_number)
            .is_none_or(|pruned| pruned < HEAVY)
        {
            harness.advance_chain(BLOCKS_PER_SEGMENT).await.expect("advance");
            let head = harness.latest_block().number;
            if head >= 2 * BLOCKS_PER_SEGMENT {
                wait_for_segment(&direct, head / BLOCKS_PER_SEGMENT - 2).await;
            }
        }
        let head = harness.latest_block().number;
        let highest = wait_for_segment(&direct, head / BLOCKS_PER_SEGMENT - 2).await;
        // Stop the exporter cleanly so the archive head stays frozen across cold and warm runs.
        let _ = stop_export.send(());
        exporter_task.await.expect("exporter task joins").expect("exporter exits cleanly");
        let highest = ExowareArchive::<ExowareStore>::highest_marker(&direct.session())
            .await
            .expect("marker read")
            .expect("a published segment")
            .segment
            .max(highest);
        let archive_head = highest * BLOCKS_PER_SEGMENT + BLOCKS_PER_SEGMENT - 1;

        // Part two first, so the node's reader cache is cold for the first request.
        *proxy.delay.lock().expect("delay") = rpc_rtt;
        let mut rpc = Vec::new();
        for round in ["cold", "warm"] {
            let measured = measure(&client, "eth_call", json!([read, base_tag])).await;
            assert_eq!(measured.response, output, "eth_call {round}: the node's answer");
            rpc.push(("eth_call (large read)", round, measured));
            let measured =
                measure(&client, "debug_traceBlockByNumber", json!([heavy_tag, call_tracer]))
                    .await;
            assert_eq!(measured.response, heavy_trace, "callTracer {round}: the node's trace");
            rpc.push(("debug_traceBlockByNumber callTracer (heavy block)", round, measured));
        }
        // The same block again with another tracer: its state reads are all cached.
        let measured = measure(&client, "trace_block", json!([heavy_tag])).await;
        assert_eq!(measured.response, heavy_parity, "trace_block: the node's trace");
        rpc.push(("trace_block (heavy block)", "warm", measured));
        *proxy.delay.lock().expect("delay") = Duration::ZERO;
        let after = ExowareArchive::<ExowareStore>::highest_marker(&direct.session())
            .await
            .expect("marker read")
            .expect("a published segment")
            .segment;
        assert_eq!(after, highest, "the archive head did not move");
        assert_eq!(
            call(
                &client,
                "debug_traceCall",
                json!([read, base_tag, { "tracer": "prestateTracer" }])
            )
            .await,
            prestate,
            "the pruned node's prestate trace over the archive equals its trace before pruning"
        );

        let transport = CountingTransport {
            inner: PreferZstdHttpClient::plaintext(),
            calls: Arc::default(),
            rtt: Arc::default(),
        };
        let client_store = StoreClient::builder()
            .url(&url)
            .client_transport(transport.clone())
            .build()
            .expect("store client");
        let bench = Bench {
            transport,
            store: Arc::new(
                ExowareStore::new(client_store, NAMESPACE, Duration::from_secs(60)).expect("store"),
            ),
            provider: provider.clone(),
            chain_spec: Arc::clone(&chain_spec),
            executor: Arc::new(ArchiveExecutor::new().expect("runtime")),
        };
        let base_hash = provider.block_hash(BASE).expect("read").expect("hash");
        let small_hash = provider.block_hash(small_block).expect("read").expect("hash");

        let scenarios: [(&str, u64, B256, &Keys, &Values); 2] = [
            ("large call (hot, warm, cold)", BASE, base_hash, &keys, &expected),
            ("small call, no hits", small_block, small_hash, &small, &small_expected),
        ];
        let mut table = Vec::new();
        for (name, number, hash, keys, expected) in scenarios {
            let mut rows = Vec::new();
            for (label, prefetch_bytes, cache_bytes) in [
                ("point path", 0, 0),
                ("cached", DEFAULT_PREFETCH_BYTES, DEFAULT_CACHE_BYTES),
            ] {
                let fast = Setup { rtt: Duration::ZERO, budget: DIAGNOSTIC_BUDGET };
                let slow = Setup { rtt: RTT, budget: DIAGNOSTIC_BUDGET };
                let local = bench.handle(prefetch_bytes, cache_bytes).await;
                let cold = bench.run(&local, number, hash, keys, fast).await;
                let warm = bench.run(&local, number, hash, keys, fast).await;
                let remote = bench.handle(prefetch_bytes, cache_bytes).await;
                let cold_slow = bench.run(&remote, number, hash, keys, slow).await;
                let warm_slow = bench.run(&remote, number, hash, keys, slow).await;
                let default = bench
                    .run(
                        &bench.handle(prefetch_bytes, cache_bytes).await,
                        number,
                        hash,
                        keys,
                        Setup { budget: DEFAULT_BUDGET, ..slow },
                    )
                    .await;
                for run in [&cold, &warm, &cold_slow, &warm_slow] {
                    assert_eq!(
                        run.values.as_ref(),
                        Ok(expected),
                        "{name} {label}: the node's own answers"
                    );
                    assert_eq!(run.concluded, Ok(()), "{name} {label}: concluded");
                }
                assert_eq!(cold_slow.calls, cold.calls, "{name} {label}: RTT changes no call");
                assert_eq!(warm_slow.calls, warm.calls, "{name} {label}: RTT changes no call");
                rows.push((label, cold, warm, cold_slow, warm_slow, default));
            }
            table.push((name, keys.accounts.len(), keys.slots.len(), rows));
        }
        println!("archive head {archive_head}");
        println!(
            "| scenario | keys (accounts/slots) | path | run | get | range | get_many | store calls \
             | node state reads | node head checks | wall 0 ms | wall 20 ms RTT |"
        );
        println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |");
        for (name, accounts, slots, rows) in &table {
            for (label, cold, warm, cold_slow, warm_slow, _) in rows {
                for (run, fast, slow) in [("cold", cold, cold_slow), ("warm", warm, warm_slow)] {
                    let c = fast.calls;
                    println!(
                        "| {name} | {accounts}/{slots} | {label} | {run} | {} | {} | {} | {} | {} \
                         | {} | {:?} | {:?} |",
                        c.get,
                        c.range,
                        c.get_many,
                        c.store(),
                        c.node_state,
                        c.node_head,
                        fast.wall,
                        slow.wall
                    );
                }
            }
        }
        for (name, _, _, rows) in &table {
            for (label, .., default) in rows {
                let outcome = match (&default.values, &default.concluded) {
                    (Ok(_), Ok(())) => format!("completes in {:?}", default.wall),
                    (_, Err(err)) => format!("4444 after {:?}: {err}", default.wall),
                    (Err(err), Ok(())) => format!("error: {err}"),
                };
                println!("{name}, {label}, cold at 20 ms RTT and the 5 s call budget: {outcome}");
            }
        }
        println!("store RTT through the node: {rpc_rtt:?}");
        println!("| request | run | archive requests | store calls | wall |");
        println!("| --- | --- | --- | --- | --- |");
        for (name, round, measured) in &rpc {
            println!(
                "| {name} | {round} | {} | {} | {:?} |",
                measured.requests, measured.store_calls, measured.wall
            );
            assert!(
                measured.requests >= 1,
                "{name} ({round}) should hit the archive after local history pruning"
            );
            if *round == "cold" {
                assert!(
                    measured.store_calls > 0,
                    "{name} (cold) should issue store reads before the cache warms"
                );
            } else {
                assert_eq!(
                    measured.store_calls, 0,
                    "{name} (warm) should serve all state reads from the reader cache"
                );
            }
        }

        // Keys the call loads beyond the 240 the contract names: the contract itself (an absent
        // caller is omitted by revm's prestateTracer).
        assert_eq!(keys.slots.len(), SLOTS as usize, "the call loads every slot");
        assert_eq!(
            keys.accounts.len(),
            ACCOUNTS as usize + 1,
            "the 40 accounts and the contract"
        );
        let calls = |scenario: usize, path: usize| {
            (table[scenario].3[path].1.calls, table[scenario].3[path].2.calls)
        };
        // Point path (cache budget 0, prefetch 0): begin is the marker range and the header get;
        // each key is its posting range (241 plus the marker = 242), and a get of its change row
        // when it changed after the base (120 hot + 80 warm), plus one get for the header; the
        // 40 cold keys plus the contract (whose account info never changes on SSTORE) read the
        // node at the head, each checking the node's hash there. With cache_bytes = 0 only the
        // head (head_ttl) is cached, so a repeat skips only the marker range.
        let point = Calls { get: 1 + 200, range: 1 + 241, get_many: 0, node_state: 41, node_head: 41 };
        assert_eq!(
            calls(0, 0),
            (point, Calls { range: 241, ..point }),
            "large call, point path: exact calls; a repeat skips only the cached head"
        );
        // Cached, cold: two prefetch ranges; window hits (120 hot keys) are free; the 80 warm
        // keys read their posting and share the ten rows of five blocks; the 41 cold keys (40
        // untouched keys plus the contract) read their posting and the node, checking the node's
        // hash once. The first key read changed in the window and is looked up alongside the
        // prefetch: one posting range and one row get, with no node read. Warm: no store call;
        // the head, header hash, window rows, postings and change rows are cached, and the node
        // answers the 41 cold keys.
        assert_eq!(
            calls(0, 1),
            (
                Calls {
                    get: 1 + 10 + 1,
                    range: 1 + 2 + 80 + 41 + 1,
                    get_many: 0,
                    node_state: 41,
                    node_head: 1
                },
                Calls { get: 0, range: 0, get_many: 0, node_state: 41, node_head: 1 }
            ),
            "large call, cached: exact calls, cold then warm"
        );
        let small_point = Calls { get: 1, range: 1 + 4, get_many: 0, node_state: 4, node_head: 4 };
        assert_eq!(
            calls(1, 0),
            (small_point, Calls { range: 4, ..small_point }),
            "small call, point path"
        );
        assert_eq!(
            calls(1, 1),
            (
                Calls { get: 1, range: 1 + 2 + 4, get_many: 0, node_state: 4, node_head: 2 },
                Calls { get: 0, range: 0, get_many: 0, node_state: 4, node_head: 2 }
            ),
            "small call, cached: two prefetch ranges, sent with the first read, and no hit; \
             then no store call"
        );
        simulator.abort();
    })
    .await
    .expect("bench timed out");
}
