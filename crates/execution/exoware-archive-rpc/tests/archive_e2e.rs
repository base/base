//! End-to-end check of the Exoware archive on a short-retention dev node.
//!
//! One node runs the exporter against an in-process Exoware simulator, prunes bodies, receipts
//! and state history older than [`RETENTION`] blocks, and answers `eth_` reads with the
//! archive-backed override. Responses captured while the node still held the history must
//! equal, as JSON, the responses the pruned node serves later.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use alloy_consensus::Sealed;
use alloy_eips::{Decodable2718, Encodable2718};
use alloy_genesis::{Genesis, GenesisAccount};
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_rpc_client::RpcClient;
use base_common_consensus::BaseTxEnvelope;
use base_common_precompiles::NonceManagerStorage;
use base_common_rpc_types::BaseTransactionRequest;
use base_execution_base_tx_rpc_node::TxBaseRpcExtension;
use base_execution_chainspec::BaseChainSpec;
use base_execution_rpc::{ExecutionKind, PrunedHistory, PrunedState};
use base_exoware_archive::{
    ArchiveKey, ArchiveStore, BlockCodec, BlockVerifier, DEFAULT_CACHE_BYTES, ExowareArchive,
    ExowareStore, Family, ReaderLimits, StateKey, StoreSession,
};
use base_exoware_archive_rpc::{
    ArchiveConverter, ArchiveExecutor, ArchiveHandle, ExowareArchiveArgs, ExowareArchiveExtension,
    ExowareHistory, ProviderSource, RETENTION_TTL, RetentionCache,
};
use base_node_runner::test_utils::{
    L1_BLOCK_INFO_DEPOSIT_TX, LocalNodeRetention, RethRpcModule, RpcModuleSelection, TestHarness,
    TestHarnessBuilder,
};
use base_protocol::BaseTimeUpdateTx;
use base_test_utils::{
    Account, build_test_genesis, build_test_genesis_cobalt, build_test_genesis_everest,
};
use reth_chainspec::EthChainSpec;
use reth_node_core::args::{PruningArgs, StaticFilesArgs};
use reth_prune_types::PruneSegment;
use reth_storage_api::{
    BlockHashReader, BlockNumReader, BlockReader, PruneCheckpointReader, StateProviderFactory,
    TransactionsProvider, errors::ProviderError,
};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

/// EIP-4444 "pruned history" error code.
const PRUNED_HISTORY: i64 = 4444;
/// Blocks per archive segment.
const BLOCKS_PER_SEGMENT: u64 = 8;
/// Blocks the node keeps; reth's minimum for body and receipt pruning.
const RETENTION: u64 = 64;
/// Blocks carrying transactions; everything after is empty.
const ACTIVE_BLOCKS: u64 = 6;
/// Final chain height; far enough past [`RETENTION`] that the active blocks are pruned.
const TIP: u64 = 96;
/// Upper bound for one end-to-end run.
const E2E_TIMEOUT: Duration = Duration::from_secs(300);
/// Upper bound for the exporter to catch up with the finalized head.
const EXPORT_TIMEOUT: Duration = Duration::from_secs(60);
/// Archive namespace used by the tests.
const NAMESPACE: &str = "e2e-archive/";
/// `--archive.exoware.min-retention-margin` for the test nodes: their 64-block retention must
/// exceed one 8-block segment plus this margin (the dev chain finalizes one block behind).
const RETENTION_MARGIN: u64 = 32;

/// Runtime code: `sstore(0, calldataload(0)); log1(0, 0, calldataload(0))`.
const RUNTIME: [u8; 13] =
    [0x60, 0x00, 0x35, 0x80, 0x60, 0x00, 0x55, 0x60, 0x00, 0x60, 0x00, 0xa1, 0x00];

/// Runtime code reading slot 0 back: `mstore(0, sload(0)); return(0, 32)`. Installed over
/// the contract with a state override, which keeps the contract's storage.
const READER: [u8; 11] = [0x60, 0x00, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3];

/// Init code of a creation call returning `blockhash(number - 1)` and the caller's balance,
/// so a historical call depends on local block hashes and on archived state.
const PROBE: [u8; 19] = [
    0x43, 0x60, 0x01, 0x90, 0x03, 0x40, 0x60, 0x00, 0x52, 0x33, 0x31, 0x60, 0x20, 0x52, 0x60, 0x40,
    0x60, 0x00, 0xf3,
];

/// Init code of a creation call returning `blockhash(number - 1)`.
const HASH_PROBE: [u8; 14] =
    [0x43, 0x60, 0x01, 0x90, 0x03, 0x40, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3];

/// `eth_callMany` index inside an active block: after the deposits and the first user
/// transaction (the deployment in block 1, the transfer after), before the contract call.
const MIDDLE_INDEX: u64 = 3;

/// Init code returning [`RUNTIME`].
fn init_code() -> Bytes {
    let mut code = vec![0x60, 0x0d, 0x60, 0x0c, 0x60, 0x00, 0x39, 0x60, 0x0d, 0x60, 0x00, 0xf3];
    code.extend_from_slice(&RUNTIME);
    code.into()
}

/// The harness's L1 info deposit with a per-block source hash, so hash-keyed receipt lookups
/// before pruning are well defined.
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

/// Archive arguments for a store at `url`.
fn archive_args(url: &str, export: bool) -> ExowareArchiveArgs {
    ExowareArchiveArgs {
        archive_exoware_url: Some(url.to_string()),
        archive_exoware_namespace: NAMESPACE.to_string(),
        archive_exoware_export: export,
        archive_exoware_provision: export,
        archive_exoware_segment_blocks: BLOCKS_PER_SEGMENT,
        archive_exoware_timeout: Duration::from_secs(2),
        archive_exoware_min_retention_margin: RETENTION_MARGIN,
        ..ExowareArchiveArgs::default()
    }
}

/// A node whose history retention is shorter than one archive segment refuses to start: the
/// archive's head trails the node's head by up to a segment plus the finality lag, so such a
/// node could not serve the gap or the reader's fallback reads at the archive head.
#[tokio::test(flavor = "multi_thread")]
async fn retention_shorter_than_a_segment_refuses_to_start() {
    let mut retention = short_retention();
    retention.pruning.minimum_distance = Some(BLOCKS_PER_SEGMENT / 2);
    retention.pruning.account_history_distance = Some(BLOCKS_PER_SEGMENT / 2);
    let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
    let err = TestHarness::builder()
        .with_chain_spec(chain_spec)
        .with_retention(retention)
        .with_ext::<ExowareArchiveExtension>(archive_args("http://127.0.0.1:1", false))
        .build()
        .await
        .expect_err("the node refuses to start");
    assert_eq!(
        format!("{err:#}"),
        "invalid archive config: AccountHistory is kept for 4 blocks; a reader-only node needs \
         more than 40 blocks (--archive.exoware.segment-blocks 8 + \
         --archive.exoware.min-retention-margin 32), assuming an exporter keeps the archive \
         within that many blocks of the head",
        "the refusal names the segment and the required retention"
    );
}

/// Starts a node with the Base transaction override, then the archive extension.
async fn archive_node(
    chain_spec: Arc<BaseChainSpec>,
    retention: LocalNodeRetention,
    args: ExowareArchiveArgs,
    max_logs: Option<u64>,
) -> TestHarness {
    archive_builder(chain_spec, retention, max_logs)
        .with_ext::<TxBaseRpcExtension>(())
        .with_ext::<ExowareArchiveExtension>(args)
        .build()
        .await
        .expect("node starts")
}

/// A harness builder with the eth, debug and trace modules and the given retention and log
/// cap, before any extension is installed.
fn archive_builder(
    chain_spec: Arc<BaseChainSpec>,
    retention: LocalNodeRetention,
    max_logs: Option<u64>,
) -> TestHarnessBuilder {
    let mut builder = TestHarness::builder()
        .with_chain_spec(chain_spec)
        .with_retention(retention)
        .with_rpc_modules(RpcModuleSelection::from([
            RethRpcModule::Eth,
            RethRpcModule::Debug,
            RethRpcModule::Trace,
        ]));
    if let Some(max) = max_logs {
        builder = builder.with_max_logs_per_response(max);
    }
    builder
}

/// Sends one JSON-RPC request and returns the result, or the error code and message as JSON.
async fn call(client: &RpcClient, method: &'static str, params: Value) -> Value {
    match client.request::<_, Value>(method, params.clone()).await {
        Ok(value) => value,
        Err(err) => err.as_error_resp().map_or_else(
            || json!({ "transport": err.to_string(), "method": method, "params": params }),
            |payload| json!({ "code": payload.code, "message": payload.message }),
        ),
    }
}

/// Number-addressed requests over the active blocks. Multi-block log queries are left out
/// when `with_range_logs` is false (a node with a tiny log cap refuses them before pruning too).
fn number_requests(
    blocks: &[(u64, B256)],
    contract: Address,
    with_range_logs: bool,
) -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    for (number, hash) in blocks {
        let tag = format!("0x{number:x}");
        out.push(("eth_getBlockByNumber", json!([tag, true])));
        out.push(("eth_getBlockByNumber", json!([tag, false])));
        out.push(("eth_getBlockTransactionCountByNumber", json!([tag])));
        if *number <= ACTIVE_BLOCKS {
            out.push(("eth_getBlockReceipts", json!([tag])));
            out.push(("eth_getTransactionByBlockNumberAndIndex", json!([tag, "0x1"])));
        }
        for account in [Account::Alice.address(), Account::Bob.address(), contract] {
            out.push(("eth_getBalance", json!([account, tag])));
            out.push(("eth_getTransactionCount", json!([account, tag])));
            out.push(("eth_getCode", json!([account, tag])));
        }
        out.push(("eth_getTransactionCount", json!([Account::Alice.address(), tag, "0x0"])));
        out.push(("eth_getStorageAt", json!([contract, "0x0", tag])));
        out.push(("eth_getBalance", json!([Account::Alice.address(), { "blockHash": hash }])));
        out.push((
            "eth_getStorageAt",
            json!([contract, "0x0", { "blockHash": hash, "requireCanonical": true }]),
        ));
        out.push((
            "eth_getTransactionCount",
            json!([Account::Alice.address(), { "blockNumber": tag }]),
        ));
        out.extend(execution_requests(*number, *hash, contract));
    }
    let last = format!("0x{:x}", blocks.last().expect("blocks").0);
    out.push(("eth_feeHistory", json!(["0x4", last, [10.0, 50.0, 90.0]])));
    out.push(("eth_feeHistory", json!([format!("0x{:x}", blocks.len()), last, [25.0]])));
    if with_range_logs {
        out.push(("eth_getLogs", json!([{ "fromBlock": "0x1", "toBlock": last }])));
        out.push((
            "eth_getLogs",
            json!([{ "fromBlock": "0x1", "toBlock": last, "address": contract }]),
        ));
    }
    out
}

/// Execution requests at block `number` (hash `hash`): calls that read archived state and
/// local block hashes, a bundle replayed after part of the block, and traces of the block.
fn execution_requests(number: u64, hash: B256, contract: Address) -> Vec<(&'static str, Value)> {
    let tag = format!("0x{number:x}");
    let alice = Account::Alice.address();
    let probe = json!({ "from": alice, "input": Bytes::from(PROBE) });
    let reader = json!({ contract.to_string(): { "code": Bytes::from(READER) } });
    let mut out = vec![
        ("eth_call", json!([probe, tag])),
        ("eth_call", json!([probe, { "blockHash": hash }])),
        ("eth_call", json!([{ "to": contract }, tag, reader])),
        ("eth_call", json!([{ "to": contract }, format!("0x{:x}", number - 1), reader])),
        ("trace_block", json!([tag])),
        ("debug_traceBlockByNumber", json!([tag, {}])),
        ("debug_traceBlockByNumber", json!([tag, { "tracer": "callTracer" }])),
    ];
    // `blockhash(number - 1)`, then slot 0 of the contract read through the override.
    let bundle = json!([{ "transactions": [
        { "from": alice, "input": Bytes::from(HASH_PROBE) },
        { "from": alice, "to": contract },
    ] }]);
    let at = |index: u64| json!({ "blockNumber": tag, "transactionIndex": index });
    out.push(("eth_callMany", json!([bundle, at(MIDDLE_INDEX), reader])));
    if number <= ACTIVE_BLOCKS {
        out.push(("eth_callMany", json!([bundle, at(tx_count(number)), reader])));
    }
    out
}

/// Transactions in active block `number`: two deposits, the deployment in block 1, then the
/// transfer and the contract call.
const fn tx_count(number: u64) -> u64 {
    if number == 1 { 5 } else { 4 }
}

/// Value active block `number` stores in the contract's slot 0 (0 before block 1).
fn slot_after(number: u64) -> B256 {
    if number == 0 { B256::ZERO } else { B256::from(U256::from(100 + number)) }
}

/// Exact execution answers at active blocks, while the node still holds them (the parity
/// check then holds them after pruning): a historical call sees the parent's hash through
/// `BLOCKHASH` and the caller's balance at the block; the slot is the block's value at N and
/// the parent's at N - 1; a bundle at the middle index sees the parent's slot and one at the
/// transaction count the block's.
async fn check_execution_values(client: &RpcClient, hashes: &[B256], contract: Address) {
    let alice = Account::Alice.address();
    let word = |value: &Value, at: usize| -> B256 {
        let bytes: Bytes = serde_json::from_value(value.clone()).expect("hex output");
        B256::from_slice(&bytes[at * 32..at * 32 + 32])
    };
    for number in 1..=ACTIVE_BLOCKS {
        let requests = execution_requests(number, hashes[number as usize], contract);
        let parent = hashes[number as usize - 1];
        let balance = call(client, "eth_getBalance", json!([alice, format!("0x{number:x}")])).await;
        let balance: U256 = serde_json::from_value(balance).expect("balance");
        for (method, params) in &requests[..2] {
            let value = call(client, method, params.clone()).await;
            assert_eq!(
                word(&value, 0),
                parent,
                "{method} {params}: BLOCKHASH is the parent's hash"
            );
            assert_eq!(
                U256::from_be_bytes(word(&value, 1).0),
                balance,
                "{method} {params}: the caller's balance at block {number}"
            );
        }
        for (request, slot) in [(&requests[2], number), (&requests[3], number - 1)] {
            let value = call(client, request.0, request.1.clone()).await;
            assert_eq!(word(&value, 0), slot_after(slot), "{} {}: slot 0", request.0, request.1);
        }
        let middle_slot = if number == 1 { B256::ZERO } else { slot_after(number - 1) };
        for (request, slot) in [(&requests[7], middle_slot), (&requests[8], slot_after(number))] {
            let value = call(client, request.0, request.1.clone()).await;
            assert_eq!(
                value,
                json!([[{ "value": parent }, { "value": slot }]]),
                "{} {}: the bundle's exact outputs",
                request.0,
                request.1
            );
        }
    }
}

/// Traces of mined transaction `hash`.
fn transaction_traces(hash: B256) -> Vec<(&'static str, Value)> {
    vec![
        ("debug_traceTransaction", json!([hash, {}])),
        ("debug_traceTransaction", json!([hash, { "tracer": "callTracer" }])),
        ("debug_traceTransaction", json!([hash, { "tracer": "prestateTracer" }])),
    ]
}

/// Hash-addressed requests over the active blocks and transactions.
fn hash_requests(blocks: &[(u64, B256)], tx_hashes: &[B256]) -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    for (number, hash) in blocks {
        out.push(("eth_getBlockByHash", json!([hash, true])));
        out.push(("eth_getBlockByHash", json!([hash, false])));
        out.push(("eth_getBlockTransactionCountByHash", json!([hash])));
        if *number <= ACTIVE_BLOCKS {
            out.push(("eth_getTransactionByBlockHashAndIndex", json!([hash, "0x2"])));
            // Index 0 is the L1 info deposit, whose answer carries deposit fields.
            out.push(("eth_getTransactionByBlockHashAndIndex", json!([hash, "0x0"])));
            out.push(("eth_getBlockReceipts", json!([{ "blockHash": hash }])));
            out.push(("eth_getLogs", json!([{ "blockHash": hash }])));
        }
    }
    let deposits = blocks
        .iter()
        .filter(|(number, _)| *number <= ACTIVE_BLOCKS)
        .map(|(number, _)| alloy_primitives::keccak256(l1_info_deposit(*number)));
    for hash in deposits {
        out.push(("eth_getTransactionByHash", json!([hash])));
        out.push(("eth_getTransactionReceipt", json!([hash])));
    }
    for hash in tx_hashes {
        out.push(("eth_getTransactionByHash", json!([hash])));
        out.push(("eth_getTransactionReceipt", json!([hash])));
        out.extend(transaction_traces(*hash));
    }
    out
}

/// Waits until the archive's highest marker is at least `segment`.
async fn wait_for_segment(store: &ExowareStore, segment: u64) {
    tokio::time::timeout(EXPORT_TIMEOUT, async {
        loop {
            let highest = ExowareArchive::<ExowareStore>::highest_marker(&store.session())
                .await
                .expect("marker read");
            if highest.is_some_and(|h| h.segment >= segment) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("exporter did not publish segment {segment} in time"));
}

/// One retention setup to check for parity.
struct Scenario {
    /// Name for assertion messages.
    name: &'static str,
    /// Node retention.
    retention: LocalNodeRetention,
    /// Prune segment whose checkpoint must cover every compared block.
    pruned: PruneSegment,
    /// `--rpc.max-logs-per-response`.
    max_logs: Option<u64>,
    /// Run the checks that need bodies and state pruned too (warm-cache prune, tags, forged
    /// locators, store down).
    full: bool,
}

/// A pruned node serves every covered `eth_` method from the archive with JSON parity, also
/// right after block 1 is pruned while a reader keeps the caches busy (immediate post-prune
/// parity; it does not force a stale cache entry). Tags stay local, forged block locators keep
/// the node's answer, and with the store down number-addressed reads in the pruned range are
/// 4444 and an unknown hash is `null`. Which methods reached the archive is counted in
/// `archive_requests.rs` (the counter is process-wide).
#[tokio::test(flavor = "multi_thread")]
async fn pruned_node_serves_history_from_archive() {
    let scenario = Scenario {
        name: "full",
        retention: short_retention(),
        pruned: PruneSegment::Bodies,
        max_logs: None,
        full: true,
    };
    tokio::time::timeout(E2E_TIMEOUT, pruned_node_parity(scenario))
        .await
        .expect("e2e run timed out");
}

/// Receipt-only pruning: bodies and state stay local, but every answer with deposit fields
/// and every log comes from the archive.
#[tokio::test(flavor = "multi_thread")]
async fn receipt_only_pruning_serves_deposit_fields_from_archive() {
    let retention = LocalNodeRetention {
        pruning: PruningArgs {
            block_interval: Some(1),
            minimum_distance: Some(RETENTION),
            receipts_distance: Some(RETENTION),
            ..Default::default()
        },
        static_files: short_retention().static_files,
    };
    let scenario = Scenario {
        name: "receipts",
        retention,
        pruned: PruneSegment::Receipts,
        max_logs: None,
        full: false,
    };
    tokio::time::timeout(E2E_TIMEOUT, pruned_node_parity(scenario))
        .await
        .expect("e2e run timed out");
}

/// Transaction-lookup-only pruning: the node cannot place a transaction hash, and Base would
/// default deposit fields; hash reads resolve through the archive's locators.
#[tokio::test(flavor = "multi_thread")]
async fn lookup_only_pruning_resolves_hashes_in_archive() {
    let retention = LocalNodeRetention {
        pruning: PruningArgs {
            block_interval: Some(1),
            transaction_lookup_distance: Some(RETENTION),
            ..Default::default()
        },
        static_files: short_retention().static_files,
    };
    let scenario = Scenario {
        name: "lookup",
        retention,
        pruned: PruneSegment::TransactionLookup,
        max_logs: None,
        full: false,
    };
    tokio::time::timeout(E2E_TIMEOUT, pruned_node_parity(scenario))
        .await
        .expect("e2e run timed out");
}

/// Body-only pruning: state, receipts and the transaction lookup stay local, but blocks and
/// the bodies traces replay come from the archive.
#[tokio::test(flavor = "multi_thread")]
async fn body_only_pruning_serves_blocks_from_archive() {
    let retention = LocalNodeRetention {
        pruning: PruningArgs {
            block_interval: Some(1),
            minimum_distance: Some(RETENTION),
            bodies_distance: Some(RETENTION),
            ..Default::default()
        },
        static_files: short_retention().static_files,
    };
    let scenario = Scenario {
        name: "bodies",
        retention,
        pruned: PruneSegment::Bodies,
        max_logs: None,
        full: false,
    };
    tokio::time::timeout(E2E_TIMEOUT, pruned_node_parity(scenario))
        .await
        .expect("e2e run timed out");
}

/// Unequal retention: account history is kept but storage history is pruned. reth refuses
/// account reads at old blocks as pruned (or with `InsufficientChangesets`) although the
/// account checkpoint says they are local; those refusals go to the archive.
#[tokio::test(flavor = "multi_thread")]
async fn asymmetric_state_retention_serves_refused_state_from_archive() {
    let mut retention = short_retention();
    retention.pruning.account_history_distance = None;
    let scenario = Scenario {
        name: "asymmetric",
        retention,
        pruned: PruneSegment::StorageHistory,
        max_logs: None,
        full: false,
    };
    tokio::time::timeout(E2E_TIMEOUT, pruned_node_parity(scenario))
        .await
        .expect("e2e run timed out");
}

/// The node's `--rpc.max-logs-per-response` applies to the combined archive + local result
/// with reth's error, whether the crossing block is archived or local.
#[tokio::test(flavor = "multi_thread")]
async fn combined_log_limit_matches_reth() {
    let scenario = Scenario {
        name: "limits",
        retention: short_retention(),
        pruned: PruneSegment::Receipts,
        max_logs: Some(2),
        full: false,
    };
    tokio::time::timeout(E2E_TIMEOUT, pruned_node_parity(scenario))
        .await
        .expect("e2e run timed out");
}

/// A TCP listener standing in for the store that counts connections and drops them, so any
/// store call shows up in the count.
async fn counting_store() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&connections);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(stream);
        }
    });
    (url, connections)
}

/// P2: pending-transaction polling never reaches the store. On a node whose transaction
/// lookup is pruned, a pooled hash answers `null` with zero store connections while an
/// unknown hash does consult the store; on an unpruned node an unknown hash makes zero store
/// connections. (A lookup-pruned node still resolves archived hashes through the store:
/// `lookup_only_pruning_resolves_hashes_in_archive`.)
#[tokio::test(flavor = "multi_thread")]
async fn pending_hash_polling_skips_the_store() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let lookup_pruned = LocalNodeRetention {
            pruning: PruningArgs {
                block_interval: Some(1),
                transaction_lookup_distance: Some(RETENTION),
                ..Default::default()
            },
            static_files: short_retention().static_files,
        };
        for (name, retention, pruned) in [
            ("lookup-pruned", lookup_pruned, true),
            ("unpruned", LocalNodeRetention::default(), false),
        ] {
            let (url, connections) = counting_store().await;
            let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
            let harness =
                archive_node(chain_spec, retention, archive_args(&url, false), None).await;
            let client = harness.rpc_client().expect("rpc client");
            let (_, mined) = build_active_blocks(&harness).await;
            if pruned {
                harness.advance_chain(RETENTION + 2 * BLOCKS_PER_SEGMENT).await.expect("advance");
                let checkpoint = harness
                    .blockchain_provider()
                    .get_prune_checkpoint(PruneSegment::TransactionLookup)
                    .expect("checkpoint read")
                    .and_then(|c| c.block_number);
                assert!(checkpoint.is_some(), "{name}: the transaction lookup is pruned");
            }
            let indexed =
                harness.blockchain_provider().transaction_id(mined[1]).expect("index read");
            assert_eq!(
                indexed.is_some(),
                !pruned,
                "{name}: a mined transaction's local index entry exists only when unpruned"
            );
            let (pending, pending_hash) = Account::Alice
                .sign_txn_request(
                    BaseTransactionRequest::default()
                        .to(Account::Bob.address())
                        .value(U256::from(1))
                        .nonce(ACTIVE_BLOCKS * 2),
                )
                .expect("pending tx");
            let sent = call(&client, "eth_sendRawTransaction", json!([pending])).await;
            assert_eq!(sent, json!(pending_hash), "{name}: the transaction enters the pool");
            for _ in 0..3 {
                for method in ["eth_getTransactionReceipt", "eth_getTransactionByHash"] {
                    let value = call(&client, method, json!([pending_hash])).await;
                    if method == "eth_getTransactionReceipt" {
                        assert_eq!(value, Value::Null, "{name}: a pending receipt is null");
                    } else {
                        assert_eq!(
                            (&value["hash"], &value["blockHash"], &value["blockNumber"]),
                            (&json!(pending_hash), &Value::Null, &Value::Null),
                            "{name}: the pending transaction is served by the node, unmined"
                        );
                    }
                }
            }
            assert_eq!(
                connections.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{name}: polling a pooled hash makes zero store connections"
            );
            let unknown = B256::repeat_byte(0x42);
            let value = call(&client, "eth_getTransactionReceipt", json!([unknown])).await;
            assert_eq!(value, Value::Null, "{name}: an unknown hash is null");
            let expected = usize::from(pruned);
            let seen = connections.load(std::sync::atomic::Ordering::SeqCst);
            if pruned {
                assert!(
                    seen >= expected,
                    "{name}: an unplaced hash on a lookup-pruned node consults the store ({seen})"
                );
            } else {
                assert_eq!(
                    seen, 0,
                    "{name}: an unpruned lookup answers an unknown hash with zero store connections"
                );
            }
        }
    })
    .await
    .expect("test timed out");
}

/// An unpruned node with the archive on executes and traces recent blocks successfully with
/// zero store connections.
#[tokio::test(flavor = "multi_thread")]
async fn unpruned_execution_makes_zero_store_reads() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let (url, connections) = counting_store().await;
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let harness = archive_node(
            chain_spec,
            LocalNodeRetention::default(),
            archive_args(&url, false),
            None,
        )
        .await;
        let client = harness.rpc_client().expect("rpc client");
        let (contract, tx_hashes) = build_active_blocks(&harness).await;
        let provider = harness.blockchain_provider();
        let mut requests = Vec::new();
        for number in 1..=ACTIVE_BLOCKS {
            let block = provider.block_by_number(number).expect("read").expect("block exists");
            let hash = alloy_primitives::Sealable::hash_slow(&block.header);
            requests.extend(execution_requests(number, hash, contract));
        }
        for hash in &tx_hashes {
            requests.extend(transaction_traces(*hash));
        }
        for (method, params) in &requests {
            let value = call(&client, method, params.clone()).await;
            assert!(
                value.get("code").is_none() && value.get("transport").is_none() && !value.is_null(),
                "{method} {params} succeeds on an unpruned node, got {value}"
            );
        }
        let hashes: Vec<B256> = (0..=ACTIVE_BLOCKS)
            .map(|n| provider.block_hash(n).expect("read").expect("canonical hash"))
            .collect();
        check_execution_values(&client, &hashes, contract).await;
        assert_eq!(
            connections.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{} recent executions and traces make zero store connections",
            requests.len()
        );
    })
    .await
    .expect("test timed out");
}

/// Hook-level test: archived state opened before an archive prune is refused at its
/// conclusion, also after the prune deleted a posting a later read needed (that read is a
/// miss or a typed refusal, never trusted). No RPC 4444 is asserted here.
///
/// This drives `ExowareHistory` directly: pausing an RPC execution between two of its store
/// reads would need a per-request interposer on the store, but the node's reads and the
/// exporter's writes share one URL and one multiplexed HTTP/2 connection, so a proxy cannot
/// hold one without stalling the prune it waits for. `archived_task`, which every RPC
/// execution over archived state goes through, turns the failed conclusion into 4444 (see
/// its unit tests).
#[tokio::test(flavor = "multi_thread")]
async fn execution_paused_across_an_archive_prune_is_refused() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = Arc::new(
            ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store"),
        );
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let mut args = archive_args(&url, true);
        // Segment 0 stays served until the archive's head reaches segment `RETAIN`; the node
        // prunes block 2 well before that, even when its pruner lags the head.
        const RETAIN: u64 = 16;
        args.archive_exoware_retain_segments = Some(RETAIN);
        args.archive_exoware_prune_grace_segments = 1;
        let harness =
            archive_node(Arc::clone(&chain_spec), short_retention(), args.clone(), None).await;
        build_active_blocks(&harness).await;
        let provider = harness.blockchain_provider();
        let number = 2;
        while provider
            .get_prune_checkpoint(PruneSegment::AccountHistory)
            .expect("checkpoint read")
            .and_then(|c| c.block_number)
            .is_none_or(|pruned| pruned < number)
        {
            harness.advance_chain(BLOCKS_PER_SEGMENT).await.expect("advance");
        }
        let head = harness.latest_block().number;
        wait_for_segment(&store, head / BLOCKS_PER_SEGMENT - 2).await;
        let highest = ExowareArchive::<ExowareStore>::highest_marker(&store.session())
            .await
            .expect("marker read")
            .expect("published")
            .segment;
        assert!(
            highest < RETAIN,
            "segment 0 is still served when the execution starts ({highest})"
        );

        let hash = provider.block_hash(number).expect("read").expect("canonical hash");
        let history = ExowareHistory {
            archive: Arc::new(ArchiveHandle {
                store: Arc::clone(&store),
                node: Arc::new(ProviderSource::new(provider.clone())),
                verifier: BlockVerifier::new(Arc::clone(&chain_spec)),
                chain_id: chain_spec.chain().id(),
                genesis_hash: chain_spec.genesis_hash(),
                limits: ReaderLimits::default(),
                budget: Duration::from_secs(5),
                retry_after: RETENTION_TTL,
                reader: OnceCell::new(),
                open_failed_at: Default::default(),
            }),
            provider: provider.clone(),
            converter: ArchiveConverter::new(Arc::clone(&chain_spec)),
            retention: RetentionCache::new(RETENTION_TTL),
            executor: Arc::new(ArchiveExecutor::new().expect("runtime")),
            call_budget: Duration::from_secs(120),
            trace_budget: Duration::from_secs(120),
            prefetch_bytes: base_exoware_archive::DEFAULT_PREFETCH_BYTES,
            speculative_passes: base_exoware_archive_rpc::DEFAULT_SPECULATIVE_PASSES,
            speculative_reads: Arc::new(tokio::sync::Semaphore::new(
                base_exoware_archive_rpc::DEFAULT_SPECULATIVE_READS,
            )),
            blocks: Arc::new(std::sync::Mutex::new(lru::LruCache::new(
                base_exoware_archive_rpc::RECENT_BLOCKS,
            ))),
            evm_config: base_execution_evm::BaseEvmConfig::base(Arc::clone(&chain_spec)),
        };
        let bob_posting = ArchiveKey::state(&StateKey::account(Account::Bob.address()), 0);
        assert!(
            store.session().get(&bob_posting).await.expect("posting read").is_some(),
            "Bob's segment-0 posting exists before the prune"
        );
        let local = provider
            .history_by_block_number(number)
            .and_then(|state| state.basic_account(&Account::Bob.address()));
        assert!(
            matches!(
                local,
                Err(ProviderError::StateAtBlockPruned(2)
                    | ProviderError::InsufficientChangesets { requested: 2, .. })
            ),
            "the node refuses state at block 2, got {local:?}"
        );
        let started = std::time::Instant::now();
        let PrunedState { state, conclude, deadline, .. } =
            history.state_at(number, hash, ExecutionKind::Call, started).await.expect("archived state opens");
        assert_eq!(
            deadline,
            started + Duration::from_secs(120),
            "the execution budget, from the start, bounds the whole execution"
        );
        let state = Arc::new(std::sync::Mutex::new(state));
        let read = |address: Address| {
            let state = Arc::clone(&state);
            tokio::task::spawn_blocking(move || {
                state.lock().expect("state").basic_account(&address)
            })
        };
        let alice = read(Account::Alice.address()).await.expect("read task");
        assert!(
            alice.as_ref().is_ok_and(|account| account.is_some_and(|a| a.nonce == 4)),
            "Alice sent four transactions by the end of block 2, got {alice:?}"
        );

        // The archive moves past segment 0 and physically deletes its rows.
        let mut deleted = false;
        for _ in 0..2 * RETAIN {
            harness.advance_chain(BLOCKS_PER_SEGMENT).await.expect("advance");
            let head = harness.latest_block().number;
            wait_for_segment(&store, head / BLOCKS_PER_SEGMENT - 2).await;
            if store.session().get(&bob_posting).await.expect("posting read").is_none() {
                deleted = true;
                break;
            }
        }
        assert!(deleted, "the archive physically pruned segment 0");
        // With its posting gone the read either finds no change and falls back to the node at
        // the request's archive head (the silent miss) or, once the node pruned that head too,
        // fails. Neither may become a success.
        let bob = read(Account::Bob.address()).await.expect("read task");
        assert!(
            matches!(bob, Ok(_) | Err(ProviderError::StateAtBlockPruned(2))),
            "the late read is a miss or a typed refusal, got {bob:?}"
        );
        let err = conclude.await.expect_err("the execution is refused at its conclusion");
        // The marker re-check wins over the read's own outcome; the earliest block moves
        // with the exporter, so only the prefix is fixed.
        assert!(
            err.to_string().starts_with(
                "pruned history unavailable: block 2 is pruned from the archive (earliest archived block "
            ),
            "the refusal names the prune, got {err}"
        );
        simulator.abort();
    })
    .await
    .expect("test timed out");
}

/// Forged locators: an unknown block hash never consults the archive, so a forged block-hash
/// locator pointing at block 2 leaves the node's own answer (`null`, or "block not found" for
/// logs). A forged transaction locator is only consulted when the node's transaction lookup
/// is pruned (`lookup_pruned`): it resolves to block 2, index 0, which holds another
/// transaction, so the answer is exactly 4444 naming the mismatch; otherwise the node's
/// answer stands.
async fn check_forged_locators(
    client: &RpcClient,
    store: &ExowareStore,
    name: &str,
    lookup_pruned: bool,
) {
    let forged_block = B256::repeat_byte(0xb1);
    let forged_tx = B256::repeat_byte(0xc1);
    let mut tx_locator = 2u64.to_be_bytes().to_vec();
    tx_locator.extend(0u32.to_be_bytes());
    store
        .put(&[
            (ArchiveKey::block_hash(forged_block, 0), 2u64.to_be_bytes().to_vec().into()),
            (ArchiveKey::tx_hash(forged_tx, 0), tx_locator.into()),
        ])
        .await
        .expect("forge locators");
    // The node keeps every canonical header, so a block hash it does not know is never pruned
    // history: the archive's block-hash locator is not consulted and the node's answer stands
    // (`archive_requests.rs` counts zero store requests for it).
    for (method, params, expected) in [
        ("eth_getBlockByHash", json!([forged_block, true]), Value::Null),
        ("eth_getBlockTransactionCountByHash", json!([forged_block]), Value::Null),
        (
            "eth_getLogs",
            json!([{ "blockHash": forged_block }]),
            json!({ "code": -32001, "message": format!("block not found: hash {forged_block}") }),
        ),
    ] {
        let value = call(client, method, params.clone()).await;
        assert_eq!(
            value, expected,
            "{name}: {method} {params} with a forged locator keeps the node's answer"
        );
    }
    let trace = call(client, "debug_traceTransaction", json!([forged_tx, {}])).await;
    if lookup_pruned {
        assert_eq!(
            trace,
            json!({ "code": PRUNED_HISTORY, "message": format!("pruned history unavailable: archive TxHash unavailable: locator for {forged_tx} points at block 2 index 0, which holds another transaction") }),
            "{name}: tracing a transaction with a forged locator is 4444 naming the mismatch"
        );
    } else {
        assert_eq!(
            trace,
            json!({ "code": -32000, "message": "transaction not found" }),
            "{name}: tracing an unknown transaction keeps reth's error while the lookup is unpruned"
        );
    }
    for (method, params) in [
        ("eth_getTransactionByHash", json!([forged_tx])),
        ("eth_getTransactionReceipt", json!([forged_tx])),
    ] {
        let value = call(client, method, params.clone()).await;
        if lookup_pruned {
            assert_eq!(
                value,
                json!({ "code": PRUNED_HISTORY, "message": format!("pruned history unavailable: archive TxHash unavailable: locator for {forged_tx} points at block 2 index 0, which holds another transaction") }),
                "{name}: {method} {params} with a forged locator is 4444 naming the mismatch"
            );
        } else {
            assert_eq!(
                value,
                Value::Null,
                "{name}: {method} {params} stays null while the lookup is unpruned"
            );
        }
    }
}

/// Builds `ACTIVE_BLOCKS` blocks of transfers and contract calls on `harness`; returns the
/// contract and every transaction hash.
async fn build_active_blocks(harness: &TestHarness) -> (Address, Vec<B256>) {
    let (deploy, contract, deploy_hash) =
        Account::Deployer.create_deployment_tx(init_code(), 0).expect("deployment tx");
    let mut tx_hashes = vec![deploy_hash];
    for number in 1..=ACTIVE_BLOCKS {
        let mut txs = vec![l1_info_deposit(number), base_time_deposit(number)];
        if number == 1 {
            txs.push(deploy.clone());
        }
        let nonce = number - 1;
        let (transfer, transfer_hash) = Account::Alice
            .sign_txn_request(
                BaseTransactionRequest::default()
                    .to(Account::Bob.address())
                    .value(U256::from(1_000 * number))
                    .nonce(nonce * 2),
            )
            .expect("transfer tx");
        let (set, set_hash) = contract_call(contract, 100 + number, nonce * 2 + 1);
        txs.extend([transfer, set]);
        tx_hashes.extend([transfer_hash, set_hash]);
        harness.build_block_from_transactions(txs).await.expect("active block");
    }
    (contract, tx_hashes)
}

/// Alice's call storing and logging `value` in the contract.
fn contract_call(contract: Address, value: u64, nonce: u64) -> (Bytes, B256) {
    Account::Alice
        .sign_txn_request(
            BaseTransactionRequest::default()
                .to(contract)
                .input(B256::from(U256::from(value)).0.to_vec().into())
                .nonce(nonce),
        )
        .expect("contract call tx")
}

/// Body of the parity tests.
async fn pruned_node_parity(scenario: Scenario) {
    let name = scenario.name;
    let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
    let store = ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store");
    let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
    // The full scenario corrupts archived rows mid-run and expects executions to read them.
    // The reader cache keeps rows of immutable segments it already read, so that node runs
    // without it; the other scenarios check parity with the cache on.
    let args = ExowareArchiveArgs {
        archive_exoware_cache_bytes: if scenario.full { 0 } else { DEFAULT_CACHE_BYTES },
        ..archive_args(&url, true)
    };
    let harness = archive_node(chain_spec, scenario.retention, args, scenario.max_logs).await;
    let client = harness.rpc_client().expect("rpc client");
    let (contract, tx_hashes) = build_active_blocks(&harness).await;
    harness.advance_chain(BLOCKS_PER_SEGMENT * 2 - ACTIVE_BLOCKS).await.expect("advance");

    let provider = harness.blockchain_provider();
    let blocks: Vec<(u64, B256)> = (1..=ACTIVE_BLOCKS + 2)
        .map(|n| {
            let block = provider.block_by_number(n).expect("read").expect("block exists");
            (n, alloy_primitives::Sealable::hash_slow(&block.header))
        })
        .collect();
    let requests: Vec<_> = number_requests(&blocks, contract, scenario.max_logs.is_none())
        .into_iter()
        .chain(hash_requests(&blocks, &tx_hashes))
        .collect();
    let genesis = provider.block_hash(0).expect("read").expect("genesis hash");
    let hashes: Vec<B256> =
        std::iter::once(genesis).chain(blocks.iter().map(|(_, hash)| *hash)).collect();
    check_execution_values(&client, &hashes, contract).await;
    let mut expected = Vec::with_capacity(requests.len());
    for (method, params) in &requests {
        expected.push(call(&client, method, params.clone()).await);
    }
    for ((method, params), value) in requests.iter().zip(&expected) {
        assert!(
            value.get("code").is_none() && value.get("transport").is_none() && !value.is_null(),
            "{name}: {method} {params} must succeed before pruning, got {value}"
        );
    }
    let active_logs = call(
        &client,
        "eth_getLogs",
        json!([{ "fromBlock": "0x1", "toBlock": format!("0x{ACTIVE_BLOCKS:x}"), "address": contract }]),
    )
    .await;
    let active_logs = active_logs.as_array().cloned().unwrap_or_else(|| {
        // A log cap below the active log count refuses this before pruning; rebuild it per block.
        Vec::new()
    });
    let mut per_block_logs = Vec::new();
    for (number, hash) in &blocks[..ACTIVE_BLOCKS as usize] {
        let logs =
            call(&client, "eth_getLogs", json!([{ "blockHash": hash, "address": contract }])).await;
        let logs = logs
            .as_array()
            .cloned()
            .unwrap_or_else(|| panic!("{name}: logs of block {number}: {logs}"));
        assert_eq!(logs.len(), 1, "{name}: block {number} has one contract log");
        per_block_logs.extend(logs);
    }
    if scenario.max_logs.is_none() {
        assert_eq!(
            active_logs, per_block_logs,
            "{name}: range and per-block logs agree before pruning"
        );
    }
    let warm_block = blocks[0];
    let warm_requests = [
        ("eth_getBlockByNumber", json!(["0x1", true])),
        ("eth_getTransactionReceipt", json!([tx_hashes[1]])),
    ];
    let warm_expected = [
        call(&client, warm_requests[0].0, warm_requests[0].1.clone()).await,
        call(&client, warm_requests[1].0, warm_requests[1].1.clone()).await,
    ];

    // Export while the chain grows past the retention window: the finalized head trails the
    // head by one block, so segment k is published once block 8k+8 exists.
    wait_for_segment(&store, 0).await;
    let mut warm_checked = false;
    while harness.latest_block().number < TIP {
        let head = harness.latest_block().number;
        if scenario.full && !warm_checked && head + BLOCKS_PER_SEGMENT > RETENTION + 1 {
            // Warm-cache prune: a background reader keeps the node's block cache and the
            // boundary's retention cache warm while the node prunes block 1, so the re-read
            // right after the prune meets caches filled before it. (A wall-clock bound on the
            // cache age is not asserted: block building under parallel tests can exceed the
            // retention TTL; the answer must be exact either way.)
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let warmer = {
                let (client, stop, requests) =
                    (client.clone(), Arc::clone(&stop), warm_requests.clone());
                tokio::spawn(async move {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        for (method, params) in &requests {
                            call(&client, method, params.clone()).await;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
            };
            let mut pruned = false;
            for _ in 0..(4 * BLOCKS_PER_SEGMENT) {
                harness.advance_chain(1).await.expect("advance");
                if matches!(
                    provider.block_by_number(warm_block.0),
                    Err(ProviderError::BlockExpired { requested: 1, .. })
                ) {
                    pruned = true;
                    break;
                }
            }
            let mut after = Vec::new();
            for (method, params) in &warm_requests {
                after.push(call(&client, method, params.clone()).await);
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            warmer.await.expect("warm reader");
            assert!(pruned, "{name}: block 1 is pruned within {} blocks", 4 * BLOCKS_PER_SEGMENT);
            assert_eq!(
                after, warm_expected,
                "{name}: a block pruned under warm caches keeps its deposit fields"
            );
            warm_checked = true;
            let head = harness.latest_block().number;
            wait_for_segment(&store, head / BLOCKS_PER_SEGMENT - 2).await;
            continue;
        }
        harness.advance_chain(BLOCKS_PER_SEGMENT).await.expect("advance");
        let head = harness.latest_block().number;
        wait_for_segment(&store, head / BLOCKS_PER_SEGMENT - 2).await;
    }
    assert_eq!(warm_checked, scenario.full, "{name}: warm-cache check ran exactly when expected");

    // A retained block with a matching log, so log queries span both sides.
    let head = harness.latest_block().number;
    let (retained_call, _) = contract_call(contract, 999, ACTIVE_BLOCKS * 2);
    harness
        .build_block_from_transactions(vec![
            l1_info_deposit(head + 1),
            base_time_deposit(head + 1),
            retained_call,
        ])
        .await
        .expect("retained block");
    let retained = head + 1;
    let retained_hash = alloy_primitives::Sealable::hash_slow(
        &provider.block_by_number(retained).expect("read").expect("retained block").header,
    );
    let retained_logs =
        call(&client, "eth_getLogs", json!([{ "blockHash": retained_hash, "address": contract }]))
            .await;
    let retained_logs = retained_logs.as_array().cloned().expect("retained logs");
    assert_eq!(retained_logs.len(), 1, "{name}: the retained block has one contract log");

    // The node no longer has the compared blocks' data for the scenario's segment.
    // Blocks after the active ones hold no transactions, so the lookup checkpoint stops at
    // the last active block.
    let through = if scenario.pruned == PruneSegment::TransactionLookup {
        ACTIVE_BLOCKS
    } else {
        ACTIVE_BLOCKS + 2
    };
    // The exporting node prunes only up to the archive's head minus the distance, and the
    // archive trails the head by finality and the export round, so build blocks until the
    // pruner catches up.
    let mut checkpoint = None;
    for _ in 0..=(4 * BLOCKS_PER_SEGMENT) {
        checkpoint = provider
            .get_prune_checkpoint(scenario.pruned)
            .expect("checkpoint read")
            .and_then(|c| c.block_number);
        if checkpoint.is_some_and(|c| c >= through) {
            break;
        }
        harness.advance_chain(1).await.expect("advance");
    }
    assert!(
        checkpoint.is_some_and(|c| c >= through),
        "{name}: {:?} is pruned through every compared block within {} blocks, checkpoint \
         {checkpoint:?}",
        scenario.pruned,
        4 * BLOCKS_PER_SEGMENT
    );
    if scenario.full {
        // reth opens pruned state and refuses it on its first read, which is the refusal the
        // execution path probes for before running anything.
        let opened = provider.history_by_block_number(1);
        assert!(opened.is_ok(), "pruned state opens and refuses only when read");
        let pruned_state = opened.and_then(|state| state.basic_account(&Account::Alice.address()));
        assert!(
            matches!(
                pruned_state,
                Err(ProviderError::StateAtBlockPruned(1)
                    | ProviderError::InsufficientChangesets { requested: 1, .. })
            ),
            "state at block 1 must be pruned locally, got {pruned_state:?}"
        );
        let earliest = provider.earliest_block_number().expect("earliest block");
        let pruned_body = provider.block_by_number(1);
        assert!(
            matches!(pruned_body, Err(ProviderError::BlockExpired { requested: 1, earliest_available }) if earliest_available == earliest),
            "the body of block 1 reads as exactly BlockExpired {{ 1, {earliest} }}, got {pruned_body:?}"
        );
        assert!(
            earliest > ACTIVE_BLOCKS + 2,
            "every compared block is pruned (earliest {earliest})"
        );
    }

    for ((method, params), before) in requests.iter().zip(&expected) {
        let after = call(&client, method, params.clone()).await;
        assert_eq!(&after, before, "{name}: {method} {params} must match the pre-pruning response");
    }

    // A log filter installed after pruning returns what `eth_getLogs` returned before.
    if scenario.max_logs.is_none() {
        let filter = json!([{
            "fromBlock": "0x1",
            "toBlock": format!("0x{ACTIVE_BLOCKS:x}"),
            "address": contract
        }]);
        let id = call(&client, "eth_newFilter", filter).await;
        let logs = call(&client, "eth_getFilterLogs", json!([id])).await;
        assert_eq!(
            logs,
            Value::Array(active_logs.clone()),
            "{name}: filter logs over pruned blocks"
        );
        assert_eq!(call(&client, "eth_uninstallFilter", json!([id])).await, json!(true));
    }

    // Split logs: archived and retained matches, in order, with no gap.
    let combined = json!([{ "fromBlock": "0x1", "toBlock": "latest", "address": contract }]);
    let split = call(&client, "eth_getLogs", combined.clone()).await;
    match scenario.max_logs {
        None => {
            let expected: Vec<Value> =
                per_block_logs.iter().chain(&retained_logs).cloned().collect();
            assert_eq!(
                split,
                Value::Array(expected),
                "{name}: archived then retained logs, exactly"
            );
        }
        Some(max) => {
            assert_eq!(
                split,
                json!({ "code": -32602, "message": format!("query exceeds max results {max}, retry with the range 1-2") }),
                "{name}: the cap fails at archived block 3"
            );
            let tail = call(
                &client,
                "eth_getLogs",
                json!([{ "fromBlock": format!("0x{:x}", ACTIVE_BLOCKS - 1), "toBlock": "latest", "address": contract }]),
            )
            .await;
            assert_eq!(
                tail,
                json!({
                    "code": -32602,
                    "message": format!(
                        "query exceeds max results {max}, retry with the range {}-{}",
                        ACTIVE_BLOCKS - 1,
                        retained - 1
                    )
                }),
                "{name}: the cap fails at the retained block after two archived logs"
            );
            let within = call(
                &client,
                "eth_getLogs",
                json!([{ "fromBlock": format!("0x{ACTIVE_BLOCKS:x}"), "toBlock": "latest", "address": contract }]),
            )
            .await;
            let expected: Vec<Value> = per_block_logs[ACTIVE_BLOCKS as usize - 1..]
                .iter()
                .chain(&retained_logs)
                .cloned()
                .collect();
            assert_eq!(
                within,
                Value::Array(expected),
                "{name}: exactly the cap is served across the split"
            );
        }
    }
    if scenario.pruned == PruneSegment::TransactionLookup {
        check_forged_locators(&client, &store, name, true).await;
    }
    if !scenario.full {
        return;
    }
    check_forged_locators(&client, &store, name, false).await;

    // Tags and pending stay local on a pruned node.
    let head = harness.latest_block().number;
    let alice = Account::Alice.address();
    let state_at = |number: u64| {
        let balance = provider
            .history_by_block_number(number)
            .and_then(|state| state.account_balance(&alice))
            .expect("retained state")
            .unwrap_or_default();
        json!(format!("{balance:#x}"))
    };
    for tag in ["latest", "pending", "safe", "finalized"] {
        let resolved = call(&client, "eth_getBlockByNumber", json!([tag, false])).await;
        let number = resolved["number"]
            .as_str()
            .and_then(|n| u64::from_str_radix(n.trim_start_matches("0x"), 16).ok())
            .unwrap_or_else(|| panic!("{tag} resolves to a block, got {resolved}"));
        let value = call(&client, "eth_getBalance", json!([alice, tag])).await;
        // `pending` builds on the head with no new transactions from Alice.
        let expected = state_at(number.min(head));
        assert_eq!(value, expected, "{tag} balance equals the provider's at block {number}");
    }
    let latest = call(&client, "eth_getBlockByNumber", json!(["latest", false])).await;
    assert_eq!(latest["number"], json!(format!("0x{head:x}")), "latest is the head");
    let pending_logs =
        call(&client, "eth_getLogs", json!([{ "fromBlock": "latest", "toBlock": "pending" }]))
            .await;
    let head_logs = call(
        &client,
        "eth_getLogs",
        json!([{ "fromBlock": format!("0x{head:x}"), "toBlock": format!("0x{head:x}") }]),
    )
    .await;
    assert_eq!(pending_logs, head_logs, "a latest..pending log query is the head's logs");
    let next =
        call(&client, "eth_getBlockByNumber", json!([format!("0x{:x}", head + 1), false])).await;
    assert_eq!(next, Value::Null, "block {} does not exist yet", head + 1);

    // Store down: number-addressed reads in the pruned range and hashes the node can place
    // are 4444 with a reason, an unknown hash keeps the node's `null`, and recent blocks are
    // still served locally.
    let down_requests = [
        ("eth_getBlockByNumber", json!(["0x2", true])),
        ("eth_getBalance", json!([alice, "0x2"])),
        ("eth_getStorageAt", json!([contract, "0x0", "0x2"])),
        ("eth_getLogs", json!([{ "fromBlock": "0x1", "toBlock": "0x3" }])),
        ("eth_getBlockByHash", json!([blocks[1].1, true])),
        ("eth_call", execution_requests(2, blocks[1].1, contract)[0].1.clone()),
        ("eth_callMany", execution_requests(2, blocks[1].1, contract)[7].1.clone()),
        ("trace_block", json!(["0x2"])),
        ("debug_traceBlockByNumber", json!(["0x2", {}])),
        ("debug_traceTransaction", json!([tx_hashes[1], {}])),
    ];
    let mut served = Vec::new();
    for (method, params) in &down_requests {
        let value = call(&client, method, params.clone()).await;
        assert!(
            value.get("code").is_none() && !value.is_null(),
            "{method} {params} is served from the archive before the store goes down, got {value}"
        );
        served.push(value);
    }
    // These corrupt archive rows, so they run after the store-down controls above.
    check_failure_mid_execution(&client, &store, contract, &tx_hashes).await;
    check_failure_in_trace_output(&client, &store, tx_hashes[5]).await;

    simulator.abort();
    let _ = simulator.await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    for ((method, params), before) in down_requests.into_iter().zip(served) {
        let value = call(&client, method, params.clone()).await;
        // A full block read before the outage needs no store call afterwards: the node caches
        // the verified block and its deposit metadata, so it answers exactly as before.
        if matches!(method, "eth_getBlockByNumber" | "eth_getBlockByHash") {
            assert_eq!(
                value, before,
                "{method} {params} is served from the node's caches with the store down"
            );
            continue;
        }
        assert_eq!(value["code"], json!(PRUNED_HISTORY), "{method} {params} is 4444, got {value}");
        assert!(
            value["message"]
                .as_str()
                .is_some_and(|m| m.starts_with("pruned history unavailable: store ")),
            "{method} {params} names the store failure, got {value}"
        );
    }
    // A complete local answer (here a non-deposit receipt the node still serves) is never
    // routed to the archive, so it is served exactly as before pruning with the store down.
    let receipt = call(&client, "eth_getTransactionReceipt", json!([tx_hashes[1]])).await;
    assert_eq!(receipt, warm_expected[1], "a complete local receipt is served with the store down");
    let unknown = B256::repeat_byte(0x42);
    for (method, params) in [
        ("eth_getTransactionReceipt", json!([unknown])),
        ("eth_getTransactionByHash", json!([unknown])),
        ("eth_getBlockByHash", json!([unknown, false])),
    ] {
        let value = call(&client, method, params.clone()).await;
        assert_eq!(
            value,
            Value::Null,
            "{method} of an unknown hash stays null with the store down"
        );
    }
    let latest = call(&client, "eth_getBlockByNumber", json!(["latest", false])).await;
    assert_eq!(
        latest["number"],
        json!(format!("0x{head:x}")),
        "recent blocks are served locally with the store down"
    );
}

/// A store row that fails verification only when the EVM reads it: the contract's slot-0
/// posting in segment 0 is overwritten after export. Executions over archived state that
/// read the slot (a call, a bundle, block traces and a prestate trace, which would otherwise
/// swallow the read error) are 4444 with a reason, never a result.
async fn check_failure_mid_execution(
    client: &RpcClient,
    store: &ExowareStore,
    contract: Address,
    tx_hashes: &[B256],
) {
    let at = execution_requests(3, B256::ZERO, contract);
    let requests = [
        ("eth_call", at[2].1.clone()),
        ("eth_callMany", at[7].1.clone()),
        ("trace_block", json!(["0x3"])),
        ("debug_traceBlockByNumber", json!(["0x3", { "tracer": "callTracer" }])),
        ("debug_traceTransaction", json!([tx_hashes[6], { "tracer": "prestateTracer" }])),
    ];
    for (method, params) in &requests {
        let value = call(client, method, params.clone()).await;
        assert!(
            value.get("code").is_none() && !value.is_null(),
            "{method} {params} succeeds before the posting is corrupted, got {value}"
        );
    }
    store
        .put(&[(ArchiveKey::state(&StateKey::storage(contract, B256::ZERO), 0), vec![0xff].into())])
        .await
        .expect("corrupt the posting");
    // Executions prefetch the changesets after their base block and answer a key changed there
    // without its posting. A bad prefetched row ends the window, so corrupting segment 0's
    // storage changesets sends the slot read to its posting, as an execution with no window.
    let mut changesets = Vec::new();
    for number in 1..=BLOCKS_PER_SEGMENT {
        let key = ArchiveKey::block(Family::StorageChanges, number);
        let row = store.session().get(&key).await.expect("changeset read");
        changesets.push((
            key,
            row.unwrap_or_else(|| panic!("block {number} has a storage changeset row")),
        ));
    }
    let corrupt: Vec<_> =
        changesets.iter().map(|(key, _)| (key.clone(), vec![0xff].into())).collect();
    store.put(&corrupt).await.expect("corrupt the storage changesets");
    for (method, params) in requests {
        let value = call(client, method, params.clone()).await;
        assert_eq!(
            value,
            json!({ "code": PRUNED_HISTORY, "message": "pruned history unavailable: archive StateHistory unavailable: offset set: unknown tag" }),
            "{method} {params} over a corrupt posting is 4444 naming the posting"
        );
    }
    store.put(&changesets).await.expect("restore the storage changesets");
}

/// A read failure only trace output reaches: block 3's archived changeset gives a fee
/// recipient a code hash the node has no bytecode for. Executing the block's transfer only
/// credits that account, so its default trace is unchanged; the prestate tracer then loads
/// the code for its output and swallows the error (`code_by_hash_ref(..).ok()`), yet the
/// answer is exactly 4444, never a prestate without the code.
async fn check_failure_in_trace_output(client: &RpcClient, store: &ExowareStore, transfer: B256) {
    let default = call(client, "debug_traceTransaction", json!([transfer, {}])).await;
    assert!(default.get("code").is_none(), "the transfer traces before the change, got {default}");
    let key = ArchiveKey::block(Family::AccountChanges, 3);
    let raw = store.session().get(&key).await.expect("changeset read").expect("block 3 row");
    let mut changes = BlockCodec::decode_account_changes(&raw).expect("changeset decodes");
    let recipient = changes
        .iter_mut()
        .find(|change| {
            change.address != Account::Alice.address()
                && change.address != Account::Bob.address()
                && change.before.is_some_and(|before| before.balance > U256::ZERO)
        })
        .expect("block 3 credits a funded fee recipient");
    let address = recipient.address;
    if let Some(before) = recipient.before.as_mut() {
        before.code_hash = B256::repeat_byte(0xcd);
    }
    let row = BlockCodec::encode_account_changes(3, &changes).expect("changeset encodes");
    store.put(&[(key, row.into())]).await.expect("rewrite the changeset");

    let after = call(client, "debug_traceTransaction", json!([transfer, {}])).await;
    assert_eq!(after, default, "executing the transfer never reads {address}'s code");
    let prestate =
        call(client, "debug_traceTransaction", json!([transfer, { "tracer": "prestateTracer" }]))
            .await;
    assert_eq!(
        prestate,
        json!({
            "code": PRUNED_HISTORY,
            "message": format!(
                "pruned history unavailable: local read failed: bytecode {} is missing on the node",
                B256::repeat_byte(0xcd)
            ),
        }),
        "a code read only the prestate output makes is exactly 4444"
    );
}

/// On an unpruned node, misses (an unmined receipt, an unknown hash, a block above the head)
/// and retained reads answer locally with exact values and zero store connections. An
/// exporter whose shutdown is already signaled does not provision, and one started before the
/// config row exists keeps retrying, then publishes once the row is provisioned.
#[tokio::test(flavor = "multi_thread")]
async fn unpruned_node_with_store_down_answers_locally() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let (counted_url, connections) = counting_store().await;
        let harness = archive_node(
            Arc::clone(&chain_spec),
            LocalNodeRetention::default(),
            archive_args(&counted_url, false),
            None,
        )
        .await;
        harness.advance_chain(BLOCKS_PER_SEGMENT + 2).await.expect("advance");
        let client = harness.rpc_client().expect("rpc client");
        let unknown = B256::repeat_byte(0x42);
        let head = harness.latest_block().number;
        for (method, params) in [
            ("eth_getTransactionReceipt", json!([unknown])),
            ("eth_getTransactionByHash", json!([unknown])),
            ("eth_getBlockByHash", json!([unknown, false])),
            ("eth_getBlockByNumber", json!([format!("0x{:x}", head + 1), false])),
        ] {
            let value = call(&client, method, params.clone()).await;
            assert_eq!(value, Value::Null, "{method} {params} must be a local null");
        }
        let genesis = call(&client, "eth_getBlockByNumber", json!(["0x0", true])).await;
        assert_eq!(genesis["hash"], json!(chain_spec.genesis_hash()), "genesis is served locally");
        let balance =
            call(&client, "eth_getBalance", json!([Account::Alice.address(), "0x1"])).await;
        let local = harness
            .blockchain_provider()
            .history_by_block_number(1)
            .and_then(|state| state.account_balance(&Account::Alice.address()))
            .expect("state at block 1")
            .unwrap_or_default();
        assert_eq!(balance, json!(format!("{local:#x}")), "unpruned state is served locally");
        assert_eq!(
            connections.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "local answers make zero store connections"
        );

        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = Arc::new(
            ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store"),
        );
        let exported = ExowareArchiveExtension::export(
            Arc::clone(&store),
            harness.blockchain_provider(),
            BlockVerifier::new(Arc::clone(&chain_spec)),
            archive_args(&url, true),
            tokio::sync::watch::Sender::new(None),
            std::future::ready(()),
        )
        .await;
        assert_eq!(exported, Ok(()), "a signaled exporter exits cleanly");
        let config = ExowareArchive::<ExowareStore>::read_config(&store.session())
            .await
            .expect("config read");
        assert_eq!(config, None, "a signaled exporter does not provision");

        // A non-provisioning exporter that starts before the config row exists (a rollout
        // race) keeps retrying instead of halting, and still exits cleanly on shutdown.
        let mut waiting = archive_args(&url, true);
        waiting.archive_exoware_provision = false;
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let exporter = tokio::spawn(ExowareArchiveExtension::export(
            Arc::clone(&store),
            harness.blockchain_provider(),
            BlockVerifier::new(Arc::clone(&chain_spec)),
            waiting,
            tokio::sync::watch::Sender::new(None),
            async move {
                let _ = stopped.await;
            },
        ));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!exporter.is_finished(), "a missing config row is retried, not terminal");
        let config = archive_args(&url, true)
            .archive_config(chain_spec.chain().id(), chain_spec.genesis_hash())
            .expect("config");
        ExowareArchive::new(Arc::clone(&store)).provision(&config).await.expect("provision");
        wait_for_segment(&store, 0).await;
        assert!(!exporter.is_finished(), "the same exporter task published segment 0");
        stop.send(()).expect("exporter is still running");
        assert_eq!(
            exporter.await.expect("exporter task joins"),
            Ok(()),
            "a retrying exporter exits cleanly on shutdown"
        );
        simulator.abort();
    })
    .await
    .expect("test timed out");
}

/// Seeds `nonces[alice][7] = 42` into the nonce manager, as the Base transaction RPC test does.
fn genesis_with_channel_nonce() -> Genesis {
    let slot = NonceManagerStorage::nonce_slot(Account::Alice.address(), U256::from(7u64))
        .expect("non-protocol nonce key");
    let mut genesis = build_test_genesis_everest();
    genesis.alloc.insert(
        NonceManagerStorage::ADDRESS,
        GenesisAccount {
            nonce: Some(1),
            storage: Some(BTreeMap::from([(B256::from(slot), B256::from(U256::from(42u64)))])),
            ..Default::default()
        },
    );
    genesis
}

/// With the archive on, `eth_getTransactionCount` answers exactly as the Base transaction
/// override does: the seeded channel value after Everest, the same error before, and the
/// protocol nonce for `nonce_key` 0. The archive extension alone (no Base override installed
/// before it) gives the same answers, so they are its own; the composed node's historical
/// protocol nonces after pruning are checked by the parity tests.
#[tokio::test(flavor = "multi_thread")]
async fn transaction_count_override_is_preserved() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let alice = Account::Alice.address();
        let params = json!([alice, "latest", "0x7"]);
        for (genesis, label) in [
            (genesis_with_channel_nonce as fn() -> Genesis, "everest"),
            (build_test_genesis_cobalt as fn() -> Genesis, "pre-everest"),
        ] {
            let archive = archive_node(
                Arc::new(BaseChainSpec::from_genesis(genesis())),
                LocalNodeRetention::default(),
                archive_args("http://127.0.0.1:1", false),
                None,
            )
            .await;
            let plain = TestHarness::builder()
                .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(genesis())))
                .with_ext::<TxBaseRpcExtension>(())
                .build()
                .await
                .expect("node starts");
            let alone = archive_builder(
                Arc::new(BaseChainSpec::from_genesis(genesis())),
                LocalNodeRetention::default(),
                None,
            )
            .with_ext::<ExowareArchiveExtension>(archive_args("http://127.0.0.1:1", false))
            .build()
            .await
            .expect("node starts");
            let archive_client = archive.rpc_client().expect("rpc client");
            let plain_client = plain.rpc_client().expect("rpc client");
            let alone_client = alone.rpc_client().expect("rpc client");
            for request in
                [params.clone(), json!([alice, "latest"]), json!([alice, "latest", "0x0"])]
            {
                assert_eq!(
                    call(&alone_client, "eth_getTransactionCount", request.clone()).await,
                    call(&plain_client, "eth_getTransactionCount", request.clone()).await,
                    "{label}: the archive alone answers {request} as the Base override"
                );
            }
            let with_archive =
                call(&archive_client, "eth_getTransactionCount", params.clone()).await;
            let base_tx = call(&plain_client, "eth_getTransactionCount", params.clone()).await;
            assert_eq!(
                with_archive, base_tx,
                "{label}: archive must delegate to the Base override"
            );
            if label == "everest" {
                assert_eq!(with_archive, json!("0x2a"), "everest: seeded channel nonce 42");
            } else {
                assert_eq!(
                    with_archive["code"],
                    json!(-32602),
                    "pre-everest: invalid params, got {with_archive}"
                );
            }
            let legacy =
                call(&archive_client, "eth_getTransactionCount", json!([alice, "latest"])).await;
            let zero =
                call(&archive_client, "eth_getTransactionCount", json!([alice, "latest", "0x0"]))
                    .await;
            let plain_legacy =
                call(&plain_client, "eth_getTransactionCount", json!([alice, "latest"])).await;
            assert_eq!(legacy, zero, "{label}: nonce_key 0 equals the protocol nonce");
            assert_eq!(legacy, plain_legacy, "{label}: protocol nonce matches the plain node");
        }
    })
    .await
    .expect("test timed out");
}

/// Environment variable naming the source datadir of [`backfill_child_process`].
const BACKFILL_CHILD_DATADIR: &str = "ARCHIVE_BACKFILL_CHILD_DATADIR";

/// Environment variable holding the space-separated `archive-backfill` flags of
/// [`backfill_child_process`].
const BACKFILL_CHILD_ARGS: &str = "ARCHIVE_BACKFILL_CHILD_ARGS";

/// The `archive-backfill` job as its own OS process, started by
/// [`backfill_from_datadir_serves_a_pruned_reader`] through this test binary: a
/// library-process harness, not the `base archive-backfill` binary. It parses the job's
/// [`ArchiveBackfillArgs`] (not `ArchiveBackfillCommand` or the app's dispatch, which the cli
/// crate's unit tests cover), opens the datadir read-only next to the running node with
/// [`ArchiveBackfill::open_source`] and runs [`ArchiveBackfill::run`], printing whether the
/// datadir uses storage v2 and the outcome. Without the environment variables (a plain
/// `--ignored` run) it does nothing; the parent's assertions then fail.
#[test]
#[ignore = "started as a child process by backfill_from_datadir_serves_a_pruned_reader"]
fn backfill_child_process() {
    use base_exoware_archive_rpc::{ArchiveBackfill, ArchiveBackfillArgs};
    use clap::Parser;
    use reth_provider::{StorageSettingsCache, providers::ReadOnlyConfig};

    #[derive(Debug, Parser)]
    struct Command {
        #[command(flatten)]
        args: ArchiveBackfillArgs,
    }

    let (Ok(datadir), Ok(flags)) =
        (std::env::var(BACKFILL_CHILD_DATADIR), std::env::var(BACKFILL_CHILD_ARGS))
    else {
        return;
    };
    let datadir = std::path::PathBuf::from(datadir);
    let args = Command::try_parse_from(
        std::iter::once("archive-backfill").chain(flags.split_whitespace()),
    )
    .expect("archive-backfill flags parse")
    .args;
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("rt");
    runtime.block_on(async {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let (factory, provider) = ArchiveBackfill::open_source(
            Arc::clone(&chain_spec),
            ReadOnlyConfig::from_dirs(
                &datadir,
                datadir.join("static_files"),
                datadir.join("rocksdb"),
            ),
            reth_tasks::Runtime::test(),
        )
        .expect("datadir opens read-only");
        println!("storage_v2={}", factory.cached_storage_settings().is_v2());
        let job = ArchiveBackfill { args, chain_spec };
        let outcome = job.run(&factory, provider, std::future::pending()).await;
        println!("outcome={outcome:?}");
        outcome.expect("backfill runs");
    });
}

/// Runs [`backfill_child_process`] on `datadir` with `flags` and returns its stdout. Panics
/// with the child's output when it fails.
async fn run_backfill_process(datadir: &std::path::Path, flags: String) -> String {
    let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
    command
        .args(["--ignored", "--exact", "backfill_child_process", "--nocapture", "--test-threads=1"])
        .env(BACKFILL_CHILD_DATADIR, datadir)
        .env(BACKFILL_CHILD_ARGS, flags);
    let output = tokio::task::spawn_blocking(move || command.output())
        .await
        .expect("child joins")
        .expect("child starts");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "archive-backfill process failed: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

/// Waits until `harness`'s datadir has persisted an exact finalized block and an execution
/// head of at least `block` each, advancing the chain one block at a time through `advance`
/// when it stalls; returns the persisted head.
async fn wait_for_persisted_finality<F, Fut>(
    harness: &TestHarness,
    block: u64,
    advance: F,
) -> base_exoware_archive_rpc::PersistedHead
where
    F: Fn(u64) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    use base_exoware_archive_rpc::PersistedHead;
    use reth_storage_api::DatabaseProviderFactory;

    let provider = harness.blockchain_provider();
    for _ in 0..20 {
        for _ in 0..50 {
            let ro = provider.database_provider_ro().expect("read-only provider");
            if let Ok(head) = PersistedHead::read(&ro)
                && head.finalized >= block
                && head.best >= block
            {
                return head;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        advance(1).await;
    }
    panic!("persisted finality never reached block {block}");
}

/// Segment numbers of every stored marker, in order.
async fn stored_markers(store: &ExowareStore) -> Vec<u64> {
    ExowareArchive::<ExowareStore>::range_all(
        &store.session(),
        &ArchiveKey::marker(0),
        &ArchiveKey::marker(u64::MAX),
        1_000,
    )
    .await
    .expect("marker scan")
    .iter()
    .filter_map(|(key, _)| ArchiveKey::number(key))
    .collect()
}

/// Archive backfill, end to end. An unpruned source node with no archive extension (so its
/// answers are local only) and a pruned reader with no exporter build the same chain block for
/// block, with a contract call in block [`RESUMED_BLOCK`] of segment 2. The `archive-backfill`
/// job runs as a separate process on the live source datadir (storage v2, with account and
/// storage changesets), each time after the datadir's persisted finality passes its
/// non-boundary `--to-block` cap by more than a segment: first capped at block 22 (markers
/// exactly 0..=1), then capped at block 77 near the tip, with a window of three, resuming
/// from the highest marker and verifying the published segments first (markers exactly
/// 0..=8). Before the resume the reader has pruned block [`RESUMED_BLOCK`] and refuses its
/// body and its state with 4444, so it can neither serve them locally nor find them in the
/// archive; after it, the
/// reader serves that block, its transaction, log and state change, and the early active
/// blocks from the backfilled archive exactly as the source answers them.
#[tokio::test(flavor = "multi_thread")]
async fn backfill_from_datadir_serves_a_pruned_reader() {
    use reth_storage_api::{ChangeSetReader, StorageChangeSetReader};

    /// Block of segment 2 holding a contract call, published only by the resumed run.
    const RESUMED_BLOCK: u64 = 20;

    tokio::time::timeout(E2E_TIMEOUT, async {
        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store");
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let source = archive_builder(Arc::clone(&chain_spec), LocalNodeRetention::default(), None)
            .with_ext::<TxBaseRpcExtension>(())
            .build()
            .await
            .expect("source starts");
        let reader = archive_node(
            Arc::clone(&chain_spec),
            short_retention(),
            archive_args(&url, false),
            None,
        )
        .await;
        let advance = |n: u64| {
            let (source, reader) = (&source, &reader);
            async move {
                for _ in 0..n {
                    source.advance_chain(1).await.expect("source advances");
                    reader.advance_chain(1).await.expect("reader advances");
                }
                let (a, b) = (source.latest_block(), reader.latest_block());
                assert_eq!(
                    (a.number, a.hash()),
                    (b.number, b.hash()),
                    "both nodes hold the same chain"
                );
            }
        };
        let (contract, mut tx_hashes) = build_active_blocks(&source).await;
        assert_eq!(
            build_active_blocks(&reader).await,
            (contract, tx_hashes.clone()),
            "both nodes get the same active blocks"
        );
        advance(RESUMED_BLOCK - 1 - ACTIVE_BLOCKS).await;
        // Alice's next nonce after the active blocks' two transactions each.
        let (resumed_call, resumed_hash) = contract_call(contract, 777, 2 * ACTIVE_BLOCKS);
        let resumed_txs =
            vec![l1_info_deposit(RESUMED_BLOCK), base_time_deposit(RESUMED_BLOCK), resumed_call];
        for node in [&source, &reader] {
            node.build_block_from_transactions(resumed_txs.clone()).await.expect("resumed block");
        }
        tx_hashes.push(resumed_hash);
        advance(3 * BLOCKS_PER_SEGMENT + 2 - RESUMED_BLOCK).await;
        let provider = source.blockchain_provider();
        let changed = |n| {
            (
                provider.account_block_changeset(n).expect("account changes").len(),
                provider.storage_changeset(n).expect("storage changes").len(),
            )
        };
        for block in [ACTIVE_BLOCKS, RESUMED_BLOCK] {
            let (accounts, slots) = changed(block);
            assert!(
                accounts > 0 && slots > 0,
                "block {block} changes accounts and storage, got {accounts} and {slots}"
            );
        }

        let flags = |extra: &str| {
            format!(
                "--archive.exoware.url {url} --archive.exoware.namespace {NAMESPACE} \
                 --archive.exoware.segment-blocks {BLOCKS_PER_SEGMENT} --archive.exoware.provision \
                 {extra}"
            )
        };
        // Finality covers three segments, so a run ignoring the cap would publish segment 2.
        wait_for_persisted_finality(&source, 3 * BLOCKS_PER_SEGMENT, advance).await;
        let stdout = run_backfill_process(source.datadir(), flags("--to-block 22")).await;
        assert!(stdout.contains("storage_v2=true"), "the source uses storage v2: {stdout}");
        assert!(
            stdout.contains("outcome=Ok(Completed { segments: 2, "),
            "the first run publishes segments 0 and 1 below the cap: {stdout}"
        );
        assert_eq!(stored_markers(&store).await, vec![0, 1], "markers exactly 0..=1");

        let blocks: Vec<(u64, B256)> = (1..=ACTIVE_BLOCKS + 2)
            .chain([RESUMED_BLOCK])
            .map(|n| {
                let block = provider.block_by_number(n).expect("read").expect("block exists");
                (n, alloy_primitives::Sealable::hash_slow(&block.header))
            })
            .collect();
        let resumed_tag = format!("0x{RESUMED_BLOCK:x}");
        let resumed_block_hash = blocks.last().expect("resumed block").1;
        let resumed_requests = vec![
            ("eth_getBlockByNumber", json!([resumed_tag, true])),
            ("eth_getBlockReceipts", json!([resumed_tag])),
            ("eth_getLogs", json!([{ "blockHash": resumed_block_hash }])),
            ("eth_getStorageAt", json!([contract, "0x0", resumed_tag])),
        ];
        let requests: Vec<_> = number_requests(&blocks, contract, true)
            .into_iter()
            .chain(hash_requests(&blocks, &tx_hashes))
            .chain(resumed_requests.clone())
            .collect();
        let source_client = source.rpc_client().expect("source rpc client");
        let mut expected = Vec::with_capacity(requests.len());
        for (method, params) in &requests {
            let value = call(&source_client, method, params.clone()).await;
            assert!(
                value.get("code").is_none() && value.get("transport").is_none() && !value.is_null(),
                "{method} {params} must succeed on the unpruned source, got {value}"
            );
            expected.push(value);
        }
        assert_eq!(
            call(&source_client, "eth_getStorageAt", json!([contract, "0x0", resumed_tag])).await,
            json!(B256::from(U256::from(777))),
            "the resumed block stores 777"
        );

        // Grow past the reader's retention, then resume with a window of three, verifying the
        // published segments first.
        while source.latest_block().number < TIP {
            advance(BLOCKS_PER_SEGMENT).await;
        }
        let reader_provider = reader.blockchain_provider();
        // The reader's pruner runs as blocks persist, so build blocks until it has caught up.
        let reader_checkpoint = |segment| {
            reader_provider
                .get_prune_checkpoint(segment)
                .expect("checkpoint read")
                .and_then(|c| c.block_number)
        };
        for segment in [
            PruneSegment::Bodies,
            PruneSegment::Receipts,
            PruneSegment::AccountHistory,
            PruneSegment::StorageHistory,
        ] {
            let mut extra = 0;
            while reader_checkpoint(segment).is_none_or(|c| c < RESUMED_BLOCK)
                && extra < BLOCKS_PER_SEGMENT
            {
                advance(1).await;
                extra += 1;
            }
            let checkpoint = reader_checkpoint(segment);
            assert!(
                checkpoint.is_some_and(|c| c >= RESUMED_BLOCK),
                "the reader pruned {segment} through every compared block within \
                 {BLOCKS_PER_SEGMENT} extra blocks, got {checkpoint:?}"
            );
        }
        let reader_client = reader.rpc_client().expect("reader rpc client");
        // Receipts of a partly pruned static file may still be local; the block body and the
        // state at the block are not.
        for (method, params) in [&resumed_requests[0], &resumed_requests[3]] {
            let value = call(&reader_client, method, params.clone()).await;
            assert_eq!(
                value["code"],
                json!(PRUNED_HISTORY),
                "before the resume the reader can answer {method} {params} neither locally nor \
                 from the archive, got {value}"
            );
        }
        // Finality passes the cap's segment, so a run ignoring the cap would publish segment 9.
        wait_for_persisted_finality(&source, 11 * BLOCKS_PER_SEGMENT - 1, advance).await;
        let stdout = run_backfill_process(
            source.datadir(),
            flags("--concurrency 3 --verify-existing --from-segment 0 --to-block 77"),
        )
        .await;
        assert!(
            stdout.contains("outcome=Ok(Completed { segments: 7, "),
            "the resumed run publishes segments 2..=8 below the cap: {stdout}"
        );
        assert_eq!(stored_markers(&store).await, (0..=8).collect::<Vec<_>>(), "markers 0..=8");

        for ((method, params), want) in requests.iter().zip(&expected) {
            assert_eq!(
                &call(&reader_client, method, params.clone()).await,
                want,
                "the pruned reader answers {method} {params} from the backfilled archive"
            );
        }
        simulator.abort();
    })
    .await
    .expect("test timed out");
}

/// The five prune segments the archive is built from, with the node's checkpoint block of each.
fn prune_checkpoints(harness: &TestHarness) -> Vec<(PruneSegment, Option<u64>)> {
    let provider = harness.blockchain_provider();
    [
        PruneSegment::AccountHistory,
        PruneSegment::StorageHistory,
        PruneSegment::Bodies,
        PruneSegment::Receipts,
        PruneSegment::TransactionLookup,
    ]
    .into_iter()
    .map(|segment| {
        let checkpoint = provider.get_prune_checkpoint(segment).expect("checkpoint read");
        (segment, checkpoint.and_then(|c| c.block_number))
    })
    .collect()
}

/// No prune segment has advanced.
fn unpruned() -> Vec<(PruneSegment, Option<u64>)> {
    [
        PruneSegment::AccountHistory,
        PruneSegment::StorageHistory,
        PruneSegment::Bodies,
        PruneSegment::Receipts,
        PruneSegment::TransactionLookup,
    ]
    .into_iter()
    .map(|segment| (segment, None))
    .collect()
}

/// [`short_retention`] with the transaction lookup pruned at the same distance too.
fn short_retention_with_lookup() -> LocalNodeRetention {
    let mut retention = short_retention();
    retention.pruning.transaction_lookup_distance = Some(RETENTION);
    retention
}

/// Builds `count` blocks from `first` on with a transfer and a contract call each (the first
/// also deploys the contract), holding the safe and finalized labels at `held`. Returns the
/// contract.
async fn build_held_active_blocks(
    harness: &TestHarness,
    first: u64,
    count: u64,
    held: B256,
) -> Address {
    let (deploy, contract, _) =
        Account::Deployer.create_deployment_tx(init_code(), 0).expect("deployment tx");
    for (index, number) in (first..first + count).enumerate() {
        let index = index as u64;
        let mut txs = vec![l1_info_deposit(number), base_time_deposit(number)];
        if index == 0 {
            txs.push(deploy.clone());
        }
        let (transfer, _) = Account::Alice
            .sign_txn_request(
                BaseTransactionRequest::default()
                    .to(Account::Bob.address())
                    .value(U256::from(1_000 * number))
                    .nonce(index * 2),
            )
            .expect("transfer tx");
        let (set, _) = contract_call(contract, 100 + number, index * 2 + 1);
        txs.extend([transfer, set]);
        harness.build_block_with_labels(txs, held, held).await.expect("held active block");
    }
    contract
}

/// F1: a finality stall while the head keeps advancing does not let the node prune what the
/// archive has not published. Markers 0 and 1 are published, then finality is held at block 16
/// in both forkchoice updates while blocks 17..=22 (segment 2) carry transfers, contract calls,
/// receipts and storage changes and the head runs to block 104, past the prune distance plus
/// three segments (an ungated pruner would prune through block 40). During the stall the
/// markers are exactly 0 and 1 and no prune segment advances. Once finality resumes, the
/// exporter publishes segment 2 from local data and every segment after it, contiguously, to
/// the new finalized boundary; the node then prunes segment 2 and serves it from the archive
/// exactly as it served it locally during the stall.
#[tokio::test(flavor = "multi_thread")]
async fn finality_stall_holds_the_pruner() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store");
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let harness =
            archive_node(chain_spec, short_retention_with_lookup(), archive_args(&url, true), None)
                .await;
        let client = harness.rpc_client().expect("rpc client");
        harness.advance_chain(2 * BLOCKS_PER_SEGMENT).await.expect("advance");
        wait_for_segment(&store, 1).await;
        let held = alloy_primitives::Sealable::hash_slow(&harness.latest_block().header().clone());
        assert_eq!(harness.latest_block().number, 16, "finality is held at block 16");

        let contract = build_held_active_blocks(&harness, 17, 6, held).await;
        while harness.latest_block().number < 16 + RETENTION + 3 * BLOCKS_PER_SEGMENT {
            let number = harness.latest_block().number + 1;
            harness
                .build_block_with_labels(vec![l1_info_deposit(number)], held, held)
                .await
                .expect("held block");
        }
        let stalled_head = harness.latest_block().number;
        assert_eq!(stalled_head, 104, "the head ran past distance plus three segments");
        let requests = [
            ("eth_getBlockByNumber", json!(["0x12", true])),
            ("eth_getBlockReceipts", json!(["0x12"])),
            ("eth_getBalance", json!([Account::Alice.address(), "0x12"])),
            ("eth_getStorageAt", json!([contract, "0x0", "0x12"])),
            ("eth_getLogs", json!([{ "fromBlock": "0x11", "toBlock": "0x16", "address": contract }])),
        ];
        let mut expected = Vec::new();
        for (method, params) in &requests {
            let value = call(&client, method, params.clone()).await;
            assert!(
                value.get("code").is_none() && !value.is_null(),
                "{method} {params} succeeds locally during the stall, got {value}"
            );
            expected.push(value);
        }
        // Give the persistence pruner every chance to run at the stalled head.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            prune_checkpoints(&harness),
            unpruned(),
            "the archive head is block 15, below the prune distance: nothing is pruned"
        );
        assert_eq!(stored_markers(&store).await, vec![0, 1], "no segment is published while finality is held");

        harness.advance_chain(BLOCKS_PER_SEGMENT).await.expect("finality resumes");
        let finalized = harness.latest_block().number - 1;
        let boundary = (finalized + 1) / BLOCKS_PER_SEGMENT - 1;
        assert_eq!(boundary, 13, "finalized block 111 closes segment 13");
        wait_for_segment(&store, boundary).await;
        assert_eq!(
            stored_markers(&store).await,
            (0..=boundary).collect::<Vec<_>>(),
            "markers are contiguous to the new finalized boundary: segment 2 was exported from local data"
        );

        let provider = harness.blockchain_provider();
        // Blocks carry an L1 info deposit, as on Base: reth prunes bodies only up to the block
        // of the last transaction the lookup pruned, so empty blocks would stall it at 22.
        let mut extra = 0;
        while provider
            .get_prune_checkpoint(PruneSegment::Bodies)
            .expect("checkpoint read")
            .and_then(|c| c.block_number)
            .is_none_or(|pruned| pruned < 22)
        {
            assert!(
                extra < 4 * BLOCKS_PER_SEGMENT,
                "the released pruner prunes segment 2, checkpoints {:?}",
                prune_checkpoints(&harness)
            );
            let number = harness.latest_block().number + 1;
            harness
                .build_block_from_transactions(vec![l1_info_deposit(number)])
                .await
                .expect("advance with a deposit");
            extra += 1;
        }
        assert!(
            matches!(provider.block_by_number(18), Err(ProviderError::BlockExpired { requested: 18, .. })),
            "block 18 is pruned locally after recovery"
        );
        for ((method, params), value) in requests.iter().zip(&expected) {
            assert_eq!(
                &call(&client, method, params.clone()).await,
                value,
                "{method} {params} is served from the archive exactly as it was served locally"
            );
        }
        simulator.abort();
    })
    .await
    .expect("e2e run timed out");
}

/// F1: with an empty archive whose store is unreachable, the exporter cannot publish, so the
/// node holds pruning entirely while the head keeps advancing.
#[tokio::test(flavor = "multi_thread")]
async fn empty_archive_with_store_down_holds_pruning() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let harness = archive_node(
            chain_spec,
            short_retention_with_lookup(),
            archive_args("http://127.0.0.1:1", true),
            None,
        )
        .await;
        let tip = RETENTION + 3 * BLOCKS_PER_SEGMENT;
        harness.advance_chain(tip).await.expect("the head advances with the store down");
        assert_eq!(harness.latest_block().number, tip, "every block was built");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(prune_checkpoints(&harness), unpruned(), "no prune checkpoint advances");
    })
    .await
    .expect("e2e run timed out");
}

/// Normalizes one JSON-RPC answer over the authenticated endpoint: the result, or the error's
/// code, message and data.
async fn auth_call(harness: &TestHarness, method: &'static str, params: Value) -> Value {
    let mut array = jsonrpsee::core::params::ArrayParams::new();
    for param in params.as_array().expect("array params") {
        array.insert(param).expect("param");
    }
    match harness.engine().request::<Value>(method, array).await {
        Ok(value) => value,
        Err(jsonrpsee::core::ClientError::Call(err)) => {
            json!({ "code": err.code(), "message": err.message(), "data": err.data().map(|d| d.get()) })
        }
        Err(err) => json!({ "transport": err.to_string(), "method": method }),
    }
}

/// F3b: on a node whose execution client never set a safe or finalized block, every read at
/// `safe` and `finalized` answers exactly as the same Base node without the archive, on the
/// public and the authenticated endpoint (block reads `null`, state, logs and calls reth's
/// block-not-found error), and makes zero store requests.
#[tokio::test(flavor = "multi_thread")]
async fn unset_labels_match_a_node_without_the_archive() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let (url, connections) = counting_store().await;
        let archive = archive_node(
            Arc::clone(&chain_spec),
            LocalNodeRetention::default(),
            archive_args(&url, false),
            None,
        )
        .await;
        let plain = archive_builder(chain_spec, LocalNodeRetention::default(), None)
            .with_ext::<TxBaseRpcExtension>(())
            .build()
            .await
            .expect("plain node starts");
        for harness in [&archive, &plain] {
            for number in 1..=3 {
                let (transfer, _) = Account::Alice
                    .sign_txn_request(
                        BaseTransactionRequest::default()
                            .to(Account::Bob.address())
                            .value(U256::from(number))
                            .nonce(number - 1),
                    )
                    .expect("transfer");
                let txs = vec![l1_info_deposit(number), base_time_deposit(number), transfer];
                harness.build_block_with_labels(txs, B256::ZERO, B256::ZERO).await.expect("block");
            }
        }
        assert_eq!(
            archive.latest_block().hash_slow(),
            plain.latest_block().hash_slow(),
            "both nodes built the same chain"
        );
        let (archive_client, plain_client) =
            (archive.rpc_client().expect("client"), plain.rpc_client().expect("client"));
        for tag in ["safe", "finalized"] {
            let requests = [
                ("eth_getBlockByNumber", json!([tag, false])),
                ("eth_getBlockReceipts", json!([tag])),
                ("eth_getBlockTransactionCountByNumber", json!([tag])),
                ("eth_getTransactionByBlockNumberAndIndex", json!([tag, "0x0"])),
                ("eth_getBalance", json!([Account::Alice.address(), tag])),
                ("eth_getLogs", json!([{ "fromBlock": tag }])),
                ("eth_call", json!([{ "to": Account::Bob.address(), "data": "0x" }, tag])),
            ];
            for (index, (method, params)) in requests.iter().enumerate() {
                let local = call(&plain_client, method, params.clone()).await;
                if index < 4 {
                    assert_eq!(local, Value::Null, "{method} {tag} is null on reth");
                } else {
                    assert_eq!(
                        local["code"],
                        json!(-32001),
                        "{method} {tag} is block-not-found on reth: {local}"
                    );
                }
                assert_eq!(
                    call(&archive_client, method, params.clone()).await,
                    local,
                    "public {method} {tag} matches the node without the archive"
                );
                assert_eq!(
                    auth_call(&archive, method, params.clone()).await,
                    auth_call(&plain, method, params.clone()).await,
                    "authenticated {method} {tag} matches the node without the archive"
                );
            }
        }
        assert_eq!(
            connections.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "unset labels make zero store requests"
        );
    })
    .await
    .expect("e2e run timed out");
}
