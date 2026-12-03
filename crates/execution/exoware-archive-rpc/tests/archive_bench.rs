//! Store calls and wall time of one large execution over archived state, with the changeset
//! prefetch off (`prefetch_bytes` 0, the point path) and on (the default budget).
//!
//! A contract's read call loads 200 slots and 40 accounts at block [`BASE`]. Of those keys, 120
//! change in the prefetched blocks `BASE + 1..=BASE + 8` (hot), 80 change later in five blocks
//! (warm: ten changeset rows, shared by several keys each) and 40 never change again (cold: the
//! node's state at the archive head). The execution is replayed through the archive's state
//! provider key by key, which is the set of reads the EVM makes (it reads each key once), with
//! the store behind a transport that counts store calls by kind and can add a fixed round trip
//! per call. The counts are asserted exactly; wall times are printed, never asserted. The
//! answers are asserted identical with the prefetch off and on, and equal to the node's own
//! answers captured before it pruned the block.
//!
//! This is its own test binary because node reads are counted with the process-wide
//! `node_state_reads` and `node_head_checks` counters.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use alloy_consensus::Sealed;
use alloy_eips::{Decodable2718, Encodable2718};
use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_rpc_client::RpcClient;
use base_common_consensus::BaseTxEnvelope;
use base_common_rpc_types::BaseTransactionRequest;
use base_execution_base_tx_rpc_node::TxBaseRpcExtension;
use base_execution_chainspec::BaseChainSpec;
use base_execution_rpc::{PrunedHistory, PrunedState};
use base_exoware_archive::{
    ArchiveStore, BlockVerifier, DEFAULT_PREFETCH_BYTES, ExowareArchive, ExowareStore, ReaderLimits,
};
use base_exoware_archive_rpc::{
    ArchiveConverter, ArchiveExecutor, ArchiveHandle, ExowareArchiveArgs, ExowareArchiveExtension,
    ExowareHistory, ProviderSource, RETENTION_TTL, RetentionCache,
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
    BlockHashReader, PruneCheckpointReader, StateProvider, StateProviderBox, StateProviderFactory,
    errors::ProviderError,
};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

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
/// Caller of the read call, never used otherwise (a cold account).
const CALLER: Address = Address::with_last_byte(0xbe);
/// Fixed round trip added per store call in the latency runs.
const RTT: Duration = Duration::from_millis(20);
/// The node's default execution budget (`--archive.exoware.timeout`).
const DEFAULT_BUDGET: Duration = Duration::from_secs(5);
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

/// Init code returning [`TOUCHER`].
fn init_code() -> Bytes {
    let mut code = vec![0x60, 0x56, 0x60, 0x0c, 0x60, 0x00, 0x39, 0x60, 0x56, 0x60, 0x00, 0xf3];
    code.extend_from_slice(&TOUCHER);
    code.into()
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

    /// Builds block `number` holding `txs` after its deposits.
    async fn block(&self, number: u64, txs: Vec<Bytes>) {
        let mut all = vec![l1_info_deposit(number), base_time_deposit(number)];
        all.extend(txs);
        self.harness.build_block_from_transactions(all).await.expect("block");
        assert_eq!(self.harness.latest_block().number, number, "block {number} is the head");
    }
}

/// Builds the bench chain: the contract in block 1, every slot and account set in block
/// [`BASE`], hot keys changed in `BASE + 1..=BASE + 8` (slots `0..10` and every hot account
/// twice), warm keys in [`WARM_BLOCKS`]. Returns the contract.
async fn build_chain(harness: &TestHarness) -> Address {
    let (deploy, toucher, _) =
        Account::Deployer.create_deployment_tx(init_code(), 0).expect("deployment tx");
    let mut chain = ChainBuilder { harness, toucher, nonce: 0 };
    chain.block(1, vec![deploy]).await;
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

/// The archive's history hook over a counted store, as the node's extension builds it.
struct Bench<P> {
    /// Counted store transport.
    transport: CountingTransport,
    /// Archive handle shared by every run.
    archive: Arc<ArchiveHandle<P>>,
    /// Node provider.
    provider: P,
    /// Chain spec.
    chain_spec: Arc<BaseChainSpec>,
    /// Runtime of the archive reads.
    executor: Arc<ArchiveExecutor>,
}

impl<P: base_exoware_archive_rpc::ArchiveProvider> Bench<P> {
    /// Replays `keys` over the archived state at `number` (hash `hash`) with `prefetch_bytes`,
    /// `rtt` per store call and an execution budget of `budget`.
    async fn run(
        &self,
        number: u64,
        hash: B256,
        keys: &Keys,
        prefetch_bytes: usize,
        rtt: Duration,
        budget: Duration,
    ) -> Run {
        let history = ExowareHistory {
            archive: Arc::clone(&self.archive),
            provider: self.provider.clone(),
            converter: ArchiveConverter::new(Arc::clone(&self.chain_spec)),
            retention: RetentionCache::new(RETENTION_TTL),
            executor: Arc::clone(&self.executor),
            execution_budget: budget,
            prefetch_bytes,
        };
        self.transport.calls.lock().expect("calls").clear();
        *self.transport.rtt.lock().expect("rtt") = rtt;
        let (state_reads, head_checks) = (
            counter("reth_base_exoware_archive_node_state_reads"),
            counter("reth_base_exoware_archive_node_head_checks"),
        );
        let started = Instant::now();
        let (values, concluded) = match history.state_at(number, hash, started).await {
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
            node_state: counter("reth_base_exoware_archive_node_state_reads") - state_reads,
            node_head: counter("reth_base_exoware_archive_node_head_checks") - head_checks,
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

/// Builds the bench chain, prunes block [`BASE`] on the node, replays the read call's keys with
/// the prefetch off and on, and prints the table. Exact store and node calls are asserted for
/// the large call and for a small call at a block whose prefetched blocks change none of its
/// keys; values are asserted equal across runs and to the node's own answers before pruning.
#[tokio::test(flavor = "multi_thread")]
async fn large_execution_store_calls() {
    tokio::time::timeout(BENCH_TIMEOUT, async {
        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let direct = ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store");
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let args = ExowareArchiveArgs {
            archive_exoware_url: Some(url.clone()),
            archive_exoware_namespace: NAMESPACE.to_string(),
            archive_exoware_export: true,
            archive_exoware_provision: true,
            archive_exoware_segment_blocks: BLOCKS_PER_SEGMENT,
            archive_exoware_timeout: Duration::from_secs(2),
            archive_exoware_min_retention_margin: 32,
            ..ExowareArchiveArgs::default()
        };
        let harness = TestHarness::builder()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_retention(short_retention())
            .with_rpc_modules(RpcModuleSelection::from([RethRpcModule::Eth, RethRpcModule::Debug]))
            .with_ext::<TxBaseRpcExtension>(())
            .with_ext::<ExowareArchiveExtension>(args)
            .build()
            .await
            .expect("node starts");
        let client = harness.rpc_client().expect("rpc client");
        let toucher = build_chain(&harness).await;
        let read = json!({ "from": CALLER, "to": toucher });
        let base_tag = format!("0x{BASE:x}");
        let keys = traced_keys(&client, toucher, BASE).await;
        let expected = reference(&client, &keys, BASE).await;
        let output = call(&client, "eth_call", json!([read, base_tag])).await;
        let prestate = call(
            &client,
            "debug_traceCall",
            json!([read, base_tag, { "tracer": "prestateTracer" }]),
        )
        .await;
        let small = Keys {
            accounts: vec![account(WARM_ACCOUNTS)],
            slots: (WARM_SLOTS..WARM_SLOTS + 3)
                .map(|slot| (toucher, B256::from(U256::from(slot))))
                .collect(),
        };
        // The chain's last built block; its prefetched blocks are empty.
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
            .is_none_or(|pruned| pruned < small_block)
        {
            harness.advance_chain(BLOCKS_PER_SEGMENT).await.expect("advance");
        }
        let head = harness.latest_block().number;
        let highest = wait_for_segment(&direct, head / BLOCKS_PER_SEGMENT - 2).await;
        let archive_head = highest * BLOCKS_PER_SEGMENT + BLOCKS_PER_SEGMENT - 1;
        assert_eq!(
            call(&client, "eth_call", json!([read, base_tag])).await,
            output,
            "the pruned node's eth_call over the archive equals its answer before pruning"
        );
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
        let store = Arc::new(
            ExowareStore::new(client_store, NAMESPACE, Duration::from_secs(60)).expect("store"),
        );
        let bench = Bench {
            transport,
            archive: Arc::new(ArchiveHandle {
                store,
                node: Arc::new(ProviderSource::new(provider.clone())),
                verifier: BlockVerifier::new(Arc::clone(&chain_spec)),
                chain_id: chain_spec.chain().id(),
                genesis_hash: chain_spec.genesis_hash(),
                limits: ReaderLimits::default(),
                budget: Duration::from_secs(60),
                retry_after: RETENTION_TTL,
                reader: OnceCell::new(),
                open_failed_at: Default::default(),
            }),
            provider: provider.clone(),
            chain_spec: Arc::clone(&chain_spec),
            executor: Arc::new(ArchiveExecutor::new().expect("runtime")),
        };
        bench.archive.reader().await.expect("reader opens");
        let base_hash = provider.block_hash(BASE).expect("read").expect("hash");
        let small_hash = provider.block_hash(small_block).expect("read").expect("hash");

        let scenarios: [(&str, u64, B256, &Keys, &Values); 2] = [
            ("large call (hot, warm, cold)", BASE, base_hash, &keys, &expected),
            ("small call, no hits", small_block, small_hash, &small, &small_expected),
        ];
        let mut table = Vec::new();
        for (name, number, hash, keys, expected) in scenarios {
            let mut rows = Vec::new();
            for (label, bytes) in [("before", 0), ("after", DEFAULT_PREFETCH_BYTES)] {
                let cold =
                    bench.run(number, hash, keys, bytes, Duration::ZERO, DIAGNOSTIC_BUDGET).await;
                let repeat =
                    bench.run(number, hash, keys, bytes, Duration::ZERO, DIAGNOSTIC_BUDGET).await;
                let slow = bench.run(number, hash, keys, bytes, RTT, DIAGNOSTIC_BUDGET).await;
                let default = bench.run(number, hash, keys, bytes, RTT, DEFAULT_BUDGET).await;
                for run in [&cold, &repeat, &slow] {
                    assert_eq!(
                        run.values.as_ref(),
                        Ok(expected),
                        "{name} {label}: the node's own answers"
                    );
                    assert_eq!(run.concluded, Ok(()), "{name} {label}: concluded");
                }
                assert_eq!(
                    repeat.calls, cold.calls,
                    "{name} {label}: a repeat makes the same calls"
                );
                assert_eq!(
                    slow.calls, cold.calls,
                    "{name} {label}: the round trip changes no call"
                );
                rows.push((label, cold, repeat, slow, default));
            }
            table.push((name, keys.accounts.len(), keys.slots.len(), rows));
        }
        let large_before = table[0].3[0].1.calls;
        let large_after = table[0].3[1].1.calls;
        let small_before = table[1].3[0].1.calls;
        let small_after = table[1].3[1].1.calls;
        println!("archive head {archive_head}");
        println!(
            "| scenario | keys (accounts/slots) | path | get | range | get_many | store calls | \
             node state reads | node head checks | wall 0 ms (cold) | wall 0 ms (repeat) | \
             wall 20 ms RTT (120 s budget) | 20 ms RTT at the default 5 s |"
        );
        println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |");
        for (name, accounts, slots, rows) in &table {
            for (label, cold, repeat, slow, default) in rows {
                let c = cold.calls;
                let outcome = match (&default.values, &default.concluded) {
                    (Ok(_), Ok(())) => format!("completes in {:?}", default.wall),
                    (_, Err(err)) => format!("4444 after {:?}: {err}", default.wall),
                    (Err(err), Ok(())) => format!("error: {err}"),
                };
                println!(
                    "| {name} | {accounts}/{slots} | {label} | {} | {} | {} | {} | {} | {} | \
                     {:?} | {:?} | {:?} | {outcome} |",
                    c.get,
                    c.range,
                    c.get_many,
                    c.store(),
                    c.node_state,
                    c.node_head,
                    cold.wall,
                    repeat.wall,
                    slow.wall
                );
            }
        }

        // E7: the node's state at the archive head for the cold keys, opened per read as the
        // reader does, against one provider reused.
        let cold: Vec<Address> = keys
            .accounts
            .iter()
            .copied()
            .filter(|a| *a == CALLER || (WARM_ACCOUNTS..ACCOUNTS).any(|j| account(j) == *a))
            .collect();
        let cold_slots: Vec<B256> =
            (WARM_SLOTS..SLOTS).map(|slot| B256::from(U256::from(slot))).collect();
        let started = Instant::now();
        for address in &cold {
            provider
                .history_by_block_number(archive_head)
                .expect("state")
                .basic_account(address)
                .expect("read");
        }
        for slot in &cold_slots {
            provider
                .history_by_block_number(archive_head)
                .expect("state")
                .storage(toucher, *slot)
                .expect("read");
        }
        let per_read = started.elapsed();
        let started = Instant::now();
        let state = provider.history_by_block_number(archive_head).expect("state");
        for address in &cold {
            state.basic_account(address).expect("read");
        }
        for slot in &cold_slots {
            state.storage(toucher, *slot).expect("read");
        }
        let reused = started.elapsed();
        println!(
            "node fallback at H for {} cold keys: {per_read:?} opening a provider per read, \
             {reused:?} with one provider",
            cold.len() + cold_slots.len()
        );

        // Keys the call loads beyond the 240 the contract names: the caller and the contract.
        assert_eq!(keys.slots.len(), SLOTS as usize, "the call loads every slot");
        assert_eq!(
            keys.accounts.len(),
            ACCOUNTS as usize + 2,
            "the 40 accounts, the caller and the contract"
        );
        // Before: begin is the marker range and the header get; each key is its posting range
        // (241 with the marker), and a get of its change row when it changed after the base
        // (120 hot + 80 warm + the contract, changed at its slot writes), one get for the
        // header; the 40 cold keys plus the caller read the node at the head, each checking
        // the node's hash there.
        assert_eq!(
            large_before,
            Calls { get: 1 + 201, range: 1 + 242, get_many: 0, node_state: 41, node_head: 41 },
            "large call, prefetch off: exact calls"
        );
        // After: two prefetch ranges; window hits (120 + the contract) are free; the 80 warm
        // keys read their posting and share the ten rows of five blocks; the 41 cold keys read
        // their posting and the node, checking the node's hash once. The first key read changed
        // in the window and is read by the point path alongside the prefetch: one posting range
        // and one row get, with no node read.
        assert_eq!(
            large_after,
            Calls {
                get: 1 + 10 + 1,
                range: 1 + 2 + 80 + 41 + 1,
                get_many: 0,
                node_state: 41,
                node_head: 1
            },
            "large call, prefetch on: exact calls"
        );
        assert_eq!(
            small_before,
            Calls { get: 1, range: 1 + 4, get_many: 0, node_state: 4, node_head: 4 },
            "small call, prefetch off: exact calls"
        );
        assert_eq!(
            small_after,
            Calls { get: 1, range: 1 + 2 + 4, get_many: 0, node_state: 4, node_head: 2 },
            "small call, prefetch on: two prefetch ranges, sent with the first read, and no hit"
        );
        simulator.abort();
    })
    .await
    .expect("bench timed out");
}
