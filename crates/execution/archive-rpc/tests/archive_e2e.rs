#![cfg(feature = "exoware")]
//! End-to-end checks of the Exoware archive on a short-retention dev node.
//!
//! Covers startup retention enforcement, live segment export, local pruning, JSON parity
//! across all archive-backed `eth_` data and state RPCs (including `eth_feeHistory` and
//! `eth_getFilterLogs`), forged locator rejection, store-outage EIP-4444 errors, and the
//! pending-transaction pool short-circuit.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicUsize, Ordering},
    },
    time::Duration,
};

use alloy_consensus::Sealed;
use alloy_eips::{Decodable2718, Encodable2718};
use alloy_genesis::{Genesis, GenesisAccount};
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_rpc_client::RpcClient;
use axum::{
    Router,
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    response::Response,
};
use base_archive::{BlockSource, BlockVerifier};
use base_archive_rpc::{
    ArchiveArgs, ArchiveBackend, ArchiveBackfill, ArchiveBackfillArgs, ArchiveConverter,
    ArchiveExecutor, ArchiveExtension, ArchiveHistory, BackfillError, DEFAULT_MAX_SPECULATIVE_KEYS,
    DEFAULT_SPECULATIVE_PASSES, DEFAULT_SPECULATIVE_READS, ExecutionBudgets, ExowareArchiveArgs,
    ExportServerArgs, NEGATIVE_TX_HASH_CAPACITY, NEGATIVE_TX_HASH_TTL, NegativeTxCache,
    PersistedHead, ProviderSource, RETENTION_TTL, RemoteArchiveArgs, RetentionCache,
    SpeculationConfig,
};
use base_common_consensus::BaseTxEnvelope;
use base_common_precompiles::NonceManagerStorage;
use base_common_rpc_types::BaseTransactionRequest;
use base_execution_base_tx_rpc_node::TxBaseRpcExtension;
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::BaseEvmConfig;
use base_execution_rpc::{ExecutionKind, PrunedHistory, PrunedState};
use base_exoware_archive::{
    ArchiveConfig, ArchiveKey, ArchiveServer, ArchiveServerConfig, ArchiveStore, ArchiveWriter,
    BlockCodec, CONTENT_TYPE_BINARY, ExowareArchive, ExowareExporter, ExowareHistoryReader,
    ExowareReaderOptions, ExowareStore, Family, LogsResponse, PublisherOptions, ROUTE_BLOCK,
    ROUTE_LOGS, ROUTE_STATE_RESOLVE, ReaderLimits, RemoteBlockSource, RemoteBlockSourceOptions,
    ResolveStateResponse, SegmentAuditor, StateChangeLookup, StateKey, StateLookupValue,
    StoreSession,
};
use base_node_runner::test_utils::{
    L1_BLOCK_INFO_DEPOSIT_TX, LocalNodeRetention, RethRpcModule, RpcModuleSelection, TestHarness,
    TestHarnessBuilder,
};
use base_protocol::BaseTimeUpdateTx;
use base_test_utils::{
    Account, build_test_genesis, build_test_genesis_cobalt, build_test_genesis_everest,
};
use clap::Parser;
use futures::{SinkExt, StreamExt};
use reth_chainspec::EthChainSpec;
use reth_node_core::args::{PruningArgs, StaticFilesArgs};
use reth_provider::{
    StaticFileProviderFactory, StaticFileSegment, StorageSettingsCache, providers::ReadOnlyConfig,
};
use reth_prune_types::PruneSegment;
use reth_storage_api::{
    BlockHashReader, BlockNumReader, BlockReader, ChangeSetReader, DatabaseProviderFactory,
    PruneCheckpointReader, StateProviderFactory, StorageChangeSetReader, errors::ProviderError,
};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_tungstenite::{connect_async, tungstenite::Message};

const PRUNED_HISTORY: i64 = 4444;
const BLOCKS_PER_SEGMENT: u64 = 8;
const RETENTION: u64 = 64;
const ACTIVE_BLOCKS: u64 = 6;
const TIP: u64 = 96;
const E2E_TIMEOUT: Duration = Duration::from_secs(300);
const EXPORT_TIMEOUT: Duration = Duration::from_secs(60);
const NAMESPACE: &str = "e2e-archive/";
const RETENTION_MARGIN: u64 = 32;

/// Runtime code: `sstore(0, calldataload(0)); log1(0, 0, calldataload(0))`.
const RUNTIME: [u8; 13] =
    [0x60, 0x00, 0x35, 0x80, 0x60, 0x00, 0x55, 0x60, 0x00, 0x60, 0x00, 0xa1, 0x00];

/// Runtime code reading slot 0 back: `mstore(0, sload(0)); return(0, 32)`.
const READER: [u8; 11] = [0x60, 0x00, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3];

/// Creation init code returning `blockhash(number - 1)` and caller's balance.
const PROBE: [u8; 19] = [
    0x43, 0x60, 0x01, 0x90, 0x03, 0x40, 0x60, 0x00, 0x52, 0x33, 0x31, 0x60, 0x20, 0x52, 0x60, 0x40,
    0x60, 0x00, 0xf3,
];

/// Creation init code returning `blockhash(number - 1)`.
const HASH_PROBE: [u8; 14] =
    [0x43, 0x60, 0x01, 0x90, 0x03, 0x40, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3];

/// `eth_callMany` index inside an active block: after deposits and first user tx, before the
/// contract call.
const MIDDLE_INDEX: u64 = 3;

fn init_code() -> Bytes {
    let mut code = vec![0x60, 0x0d, 0x60, 0x0c, 0x60, 0x00, 0x39, 0x60, 0x0d, 0x60, 0x00, 0xf3];
    code.extend_from_slice(&RUNTIME);
    code.into()
}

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

fn base_time_deposit(number: u64) -> Bytes {
    BaseTimeUpdateTx::new(200)
        .expect("200 ms component is valid")
        .into_deposit_tx(number)
        .encoded_2718()
        .into()
}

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

fn short_retention_with_lookup() -> LocalNodeRetention {
    let mut retention = short_retention();
    retention.pruning.transaction_lookup_distance = Some(RETENTION);
    retention
}

fn archive_builder(
    chain_spec: Arc<BaseChainSpec>,
    retention: LocalNodeRetention,
) -> TestHarnessBuilder {
    TestHarness::builder().with_chain_spec(chain_spec).with_retention(retention).with_rpc_modules(
        RpcModuleSelection::from([RethRpcModule::Eth, RethRpcModule::Debug, RethRpcModule::Trace]),
    )
}

fn archive_args(url: &str, export: bool) -> ArchiveArgs {
    ArchiveArgs {
        exoware: ExowareArchiveArgs {
            archive_exoware_url: Some(url.to_string()),
            archive_exoware_namespace: NAMESPACE.to_string(),
            archive_exoware_export: export,
            archive_exoware_provision: export,
            archive_exoware_segment_blocks: BLOCKS_PER_SEGMENT,
            archive_exoware_timeout: Duration::from_secs(2),
            archive_exoware_min_retention_margin: RETENTION_MARGIN,
            ..ExowareArchiveArgs::default()
        },
        ..ArchiveArgs::default()
    }
}

fn remote_archive_args(url: &str, token: &str) -> ArchiveArgs {
    ArchiveArgs {
        remote: RemoteArchiveArgs {
            archive_remote_url: Some(url.to_string()),
            archive_remote_timeout: Duration::from_secs(2),
            archive_remote_min_retention_blocks: BLOCKS_PER_SEGMENT + RETENTION_MARGIN,
            auth_token_override: Some(token.to_string()),
            ..RemoteArchiveArgs::default()
        },
        ..ArchiveArgs::default()
    }
}

async fn archive_node_with_max_logs(
    chain_spec: Arc<BaseChainSpec>,
    retention: LocalNodeRetention,
    args: ArchiveArgs,
    max_logs: Option<u64>,
) -> TestHarness {
    let mut builder = archive_builder(chain_spec, retention);
    if let Some(max) = max_logs {
        builder = builder.with_max_logs_per_response(max);
    }
    builder
        .with_ext::<TxBaseRpcExtension>(())
        .with_ext::<ArchiveExtension>(args)
        .build()
        .await
        .expect("node starts")
}

async fn archive_node(
    chain_spec: Arc<BaseChainSpec>,
    retention: LocalNodeRetention,
    args: ArchiveArgs,
) -> TestHarness {
    archive_node_with_max_logs(chain_spec, retention, args, None).await
}

async fn counting_store() -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&connections);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (url, connections)
}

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

async fn stored_markers(store: &ExowareStore) -> Vec<u64> {
    ExowareArchive::<ExowareStore>::range_all(
        &store.session(),
        &ArchiveKey::marker(0),
        &ArchiveKey::marker(u64::MAX),
        usize::MAX,
    )
    .await
    .expect("marker scan")
    .into_iter()
    .map(|(key, _)| ArchiveKey::number(&key).expect("marker segment"))
    .collect()
}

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

async fn call(client: &RpcClient, method: &'static str, params: Value) -> Value {
    match client.request::<_, Value>(method, params.clone()).await {
        Ok(value) => value,
        Err(err) => err.as_error_resp().map_or_else(
            || json!({ "transport": err.to_string(), "method": method, "params": params }),
            |payload| json!({ "code": payload.code, "message": payload.message }),
        ),
    }
}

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

const fn tx_count(number: u64) -> u64 {
    if number == 1 { 5 } else { 4 }
}

fn slot_after(number: u64) -> B256 {
    if number == 0 { B256::ZERO } else { B256::from(U256::from(100 + number)) }
}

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
    let fee_count = format!("0x{:x}", blocks.last().expect("blocks").0 + 1);
    let reader = json!({ contract.to_string(): { "code": Bytes::from(READER) } });
    let earliest_bundle =
        json!([{ "transactions": [{ "from": Account::Alice.address(), "to": contract }] }]);
    out.push(("eth_getBlockByNumber", json!(["earliest", false])));
    out.push(("eth_call", json!([{ "to": contract }, "earliest", reader])));
    out.push(("eth_callMany", json!([earliest_bundle, { "blockNumber": "earliest" }, reader])));
    out.push(("eth_callMany", json!([earliest_bundle, { "blockNumber": "0x0" }, reader])));
    out.push(("eth_feeHistory", json!([fee_count, last, [10.0, 50.0, 90.0]])));
    out.push(("eth_feeHistory", json!([format!("0x{:x}", blocks.len()), last, [25.0]])));
    if with_range_logs {
        out.push(("eth_getLogs", json!([{ "fromBlock": "earliest", "toBlock": last }])));
        out.push(("eth_getLogs", json!([{ "fromBlock": "0x1", "toBlock": last }])));
        out.push((
            "eth_getLogs",
            json!([{ "fromBlock": "0x1", "toBlock": last, "address": contract }]),
        ));
    }
    out
}

fn transaction_traces(hash: B256) -> Vec<(&'static str, Value)> {
    vec![
        ("debug_traceTransaction", json!([hash, {}])),
        ("debug_traceTransaction", json!([hash, { "tracer": "callTracer" }])),
        ("debug_traceTransaction", json!([hash, { "tracer": "prestateTracer" }])),
    ]
}

fn hash_requests(blocks: &[(u64, B256)], tx_hashes: &[B256]) -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    for (number, hash) in blocks {
        out.push(("eth_getBlockByHash", json!([hash, true])));
        out.push(("eth_getBlockByHash", json!([hash, false])));
        out.push(("eth_getBlockTransactionCountByHash", json!([hash])));
        if *number <= ACTIVE_BLOCKS {
            out.push(("eth_getTransactionByBlockHashAndIndex", json!([hash, "0x2"])));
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
            assert_eq!(word(&value, 0), parent, "{method} {params}: BLOCKHASH is the parent hash");
            assert_eq!(
                U256::from_be_bytes(word(&value, 1).0),
                balance,
                "{method} {params}: caller balance at block {number}"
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
                "{} {}: bundle outputs",
                request.0,
                request.1
            );
        }
    }
}

struct Scenario {
    name: &'static str,
    retention: LocalNodeRetention,
    pruned: PruneSegment,
    max_logs: Option<u64>,
    full: bool,
}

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
            json!({
                "code": PRUNED_HISTORY,
                "message": format!(
                    "pruned history unavailable: archive TxHash unavailable: locator for {forged_tx} points at block 2 index 0, which holds another transaction"
                ),
            }),
            "{name}: tracing a transaction with a forged locator is 4444 naming the mismatch"
        );
    } else {
        assert_eq!(
            trace,
            json!({ "code": -32000, "message": "transaction not found" }),
            "{name}: tracing an unknown transaction keeps reth's error while lookup is unpruned"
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
                json!({
                    "code": PRUNED_HISTORY,
                    "message": format!(
                        "pruned history unavailable: archive TxHash unavailable: locator for {forged_tx} points at block 2 index 0, which holds another transaction"
                    ),
                }),
                "{name}: {method} {params} with a forged locator is 4444 naming the mismatch"
            );
        } else {
            assert_eq!(
                value,
                Value::Null,
                "{name}: {method} {params} stays null while lookup is unpruned"
            );
        }
    }
}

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
            json!({
                "code": PRUNED_HISTORY,
                "message": "pruned history unavailable: archive StateHistory unavailable: offset set: unknown tag",
            }),
            "{method} {params} over a corrupt posting is 4444 naming the posting"
        );
    }
    store.put(&changesets).await.expect("restore the storage changesets");
}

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

async fn pruned_node_parity(scenario: Scenario) {
    let name = scenario.name;
    let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
    let store = ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store");
    let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
    let genesis = chain_spec.genesis_hash();
    // The full scenario corrupts archived rows mid-run and expects executions to read them.
    // The reader cache keeps rows of immutable segments it already read, so that node runs
    // without it; the other scenarios check parity with the cache on.
    let mut args = archive_args(&url, true);
    if scenario.full {
        args.exoware.archive_exoware_cache_bytes = 0;
    }
    let harness =
        archive_node_with_max_logs(chain_spec, scenario.retention, args, scenario.max_logs).await;
    let client = harness.rpc_client().expect("rpc client");

    let (contract, tx_hashes) = build_active_blocks(&harness).await;
    harness.advance_chain(BLOCKS_PER_SEGMENT * 2 - ACTIVE_BLOCKS).await.expect("advance");

    let provider = harness.blockchain_provider();
    let blocks: Vec<(u64, B256)> = (1..=ACTIVE_BLOCKS + 2)
        .map(|n| {
            let block = provider.block_by_number(n).expect("read").expect("block exists");
            (n, block.header.hash_slow())
        })
        .collect();
    let mut requests = number_requests(&blocks, contract, scenario.max_logs.is_none());
    requests.extend(hash_requests(&blocks, &tx_hashes));

    let hashes: Vec<B256> =
        std::iter::once(genesis).chain(blocks.iter().map(|(_, hash)| *hash)).collect();
    check_execution_values(&client, &hashes, contract).await;
    let mut expected = Vec::with_capacity(requests.len());
    for (method, params) in &requests {
        let val = call(&client, method, params.clone()).await;
        assert!(
            val.get("code").is_none() && val.get("transport").is_none() && !val.is_null(),
            "{name}: {method} {params} must succeed before pruning, got {val}"
        );
        expected.push(val);
    }

    let reader = json!({ contract.to_string(): { "code": Bytes::from(READER) } });
    let earliest_bundle =
        json!([{ "transactions": [{ "from": Account::Alice.address(), "to": contract }] }]);
    let earliest_call_many = json!([earliest_bundle, { "blockNumber": "earliest" }, reader]);
    let genesis_call_many = json!([earliest_bundle, { "blockNumber": "0x0" }, reader]);
    assert_eq!(
        call(&client, "eth_callMany", earliest_call_many.clone()).await,
        json!([[{ "value": B256::ZERO }]]),
        "{name}: eth_callMany at earliest must read genesis before pruning"
    );

    let active_logs = call(
        &client,
        "eth_getLogs",
        json!([{ "fromBlock": "0x1", "toBlock": format!("0x{ACTIVE_BLOCKS:x}"), "address": contract }]),
    )
    .await;
    let active_logs = active_logs.as_array().cloned().unwrap_or_default();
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

    wait_for_segment(&store, 0).await;
    let mut warm_checked = false;
    while harness.latest_block().number < TIP {
        let head = harness.latest_block().number;
        if scenario.full && !warm_checked && head + BLOCKS_PER_SEGMENT > RETENTION + 1 {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let warmer = {
                let (client, stop, requests) =
                    (client.clone(), Arc::clone(&stop), warm_requests.clone());
                tokio::spawn(async move {
                    while !stop.load(Ordering::Relaxed) {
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
            stop.store(true, Ordering::Relaxed);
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
    let retained_hash = provider
        .block_by_number(retained)
        .expect("read")
        .expect("retained block")
        .header
        .hash_slow();
    let retained_logs =
        call(&client, "eth_getLogs", json!([{ "blockHash": retained_hash, "address": contract }]))
            .await;
    let retained_logs = retained_logs.as_array().cloned().expect("retained logs");
    assert_eq!(retained_logs.len(), 1, "{name}: the retained block has one contract log");

    let through = if scenario.pruned == PruneSegment::TransactionLookup {
        ACTIVE_BLOCKS
    } else {
        ACTIVE_BLOCKS + 2
    };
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
            matches!(
                pruned_body,
                Err(ProviderError::BlockExpired { requested: 1, earliest_available })
                    if earliest_available == earliest
            ),
            "the body of block 1 reads as BlockExpired {{ 1, {earliest} }}, got {pruned_body:?}"
        );
        assert!(
            earliest > ACTIVE_BLOCKS + 2,
            "every compared block is pruned (earliest {earliest})"
        );
    }

    for ((method, params), before) in requests.iter().zip(&expected) {
        let after = call(&client, method, params.clone()).await;
        assert_eq!(&after, before, "{name}: {method} {params} must match pre-pruning response");
    }
    // Fix #12: `eth_callMany` with `"earliest"` must match block 0 (`0x0`), never the local
    // pruned floor where slot 0 holds `slot_after(ACTIVE_BLOCKS)`.
    assert_eq!(
        call(&client, "eth_callMany", earliest_call_many.clone()).await,
        call(&client, "eth_callMany", genesis_call_many).await,
        "{name}: eth_callMany at earliest must match block 0 after pruning"
    );

    if scenario.max_logs.is_none() {
        let filter = json!([{
            "fromBlock": "0x1",
            "toBlock": format!("0x{ACTIVE_BLOCKS:x}"),
            "address": contract
        }]);
        let id = call(&client, "eth_newFilter", filter).await;
        let logs = call(&client, "eth_getFilterLogs", json!([id])).await;
        assert_eq!(logs, Value::Array(active_logs.clone()), "{name}: filter logs over pruned");
        assert_eq!(call(&client, "eth_uninstallFilter", json!([id])).await, json!(true));
    }

    let combined = json!([{ "fromBlock": "0x1", "toBlock": "latest", "address": contract }]);
    let split = call(&client, "eth_getLogs", combined).await;
    match scenario.max_logs {
        None => {
            let expected: Vec<Value> =
                per_block_logs.iter().chain(&retained_logs).cloned().collect();
            assert_eq!(split, Value::Array(expected), "{name}: archived then retained logs");
        }
        Some(max) => {
            assert_eq!(
                split,
                json!({ "code": -32602, "message": format!("query exceeds max results {max}, retry with the range 1-2") }),
                "{name}: cap fails at archived block 3"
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
                "{name}: cap fails at retained block after two archived logs"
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
            assert_eq!(within, Value::Array(expected), "{name}: exact cap served across split");
        }
    }
    if scenario.pruned == PruneSegment::TransactionLookup {
        check_forged_locators(&client, &store, name, true).await;
        simulator.abort();
        let _ = simulator.await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let unknown = B256::repeat_byte(0xcc);
        let outage = call(&client, "eth_getTransactionReceipt", json!([unknown])).await;
        assert_eq!(
            outage["code"],
            json!(PRUNED_HISTORY),
            "{name}: unknown hash with pruned lookup fails closed with 4444 on store outage: {outage}"
        );
        return;
    }
    if !scenario.full {
        simulator.abort();
        return;
    }
    check_forged_locators(&client, &store, name, false).await;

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
        let expected = state_at(number.min(head));
        assert_eq!(value, expected, "{tag} balance equals provider at block {number}");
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
    assert_eq!(pending_logs, head_logs, "latest..pending logs equal head logs");
    let next =
        call(&client, "eth_getBlockByNumber", json!([format!("0x{:x}", head + 1), false])).await;
    assert_eq!(next, Value::Null, "block {} does not exist yet", head + 1);

    let down_requests = [
        ("eth_getBlockByNumber", json!(["0x2", true])),
        ("eth_getBalance", json!([alice, "0x2"])),
        ("eth_getStorageAt", json!([contract, "0x0", "0x2"])),
        ("eth_getLogs", json!([{ "fromBlock": "0x1", "toBlock": "0x3" }])),
        ("eth_getBlockByHash", json!([blocks[1].1, true])),
        ("eth_call", execution_requests(2, blocks[1].1, contract)[0].1.clone()),
        ("eth_callMany", execution_requests(2, blocks[1].1, contract)[7].1.clone()),
        ("eth_callMany", earliest_call_many),
        ("trace_block", json!(["0x2"])),
        ("debug_traceBlockByNumber", json!(["0x2", {}])),
        ("debug_traceTransaction", json!([tx_hashes[1], {}])),
    ];
    let mut served = Vec::new();
    for (method, params) in &down_requests {
        let value = call(&client, method, params.clone()).await;
        assert!(
            value.get("code").is_none() && !value.is_null(),
            "{method} {params} is served from archive before store goes down, got {value}"
        );
        served.push(value);
    }
    check_failure_mid_execution(&client, &store, contract, &tx_hashes).await;
    check_failure_in_trace_output(&client, &store, tx_hashes[5]).await;

    simulator.abort();
    let _ = simulator.await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    for ((method, params), before) in down_requests.into_iter().zip(served) {
        let value = call(&client, method, params.clone()).await;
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
    let receipt = call(&client, "eth_getTransactionReceipt", json!([tx_hashes[1]])).await;
    assert_eq!(receipt, warm_expected[1], "complete local receipt is served with store down");
    let unknown = B256::repeat_byte(0x42);
    for (method, params) in [
        ("eth_getTransactionReceipt", json!([unknown])),
        ("eth_getTransactionByHash", json!([unknown])),
        ("eth_getBlockByHash", json!([unknown, false])),
    ] {
        let value = call(&client, method, params.clone()).await;
        assert_eq!(value, Value::Null, "{method} of unknown hash stays null with store down");
    }
    let latest = call(&client, "eth_getBlockByNumber", json!(["latest", false])).await;
    assert_eq!(
        latest["number"],
        json!(format!("0x{head:x}")),
        "recent blocks are served locally with store down"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn retention_shorter_than_a_segment_refuses_to_start() {
    let mut retention = short_retention();
    retention.pruning.minimum_distance = Some(BLOCKS_PER_SEGMENT / 2);
    retention.pruning.account_history_distance = Some(BLOCKS_PER_SEGMENT / 2);
    let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
    let err = TestHarness::builder()
        .with_chain_spec(chain_spec)
        .with_retention(retention)
        .with_ext::<ArchiveExtension>(archive_args("http://127.0.0.1:1", false))
        .build()
        .await
        .expect_err("the node refuses to start");
    let msg = format!("{err:#}");
    assert!(msg.contains("AccountHistory"), "refusal names the failing segment: {msg}");
    assert!(msg.contains("40 blocks"), "refusal names the required retention: {msg}");
}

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

#[tokio::test(flavor = "multi_thread")]
async fn unpruned_execution_makes_zero_store_reads() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let (url, connections) = counting_store().await;
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let harness =
            archive_node(chain_spec, LocalNodeRetention::default(), archive_args(&url, false))
                .await;
        let client = harness.rpc_client().expect("rpc client");
        let (contract, tx_hashes) = build_active_blocks(&harness).await;
        let provider = harness.blockchain_provider();
        let mut requests = Vec::new();
        for number in 1..=ACTIVE_BLOCKS {
            let block = provider.block_by_number(number).expect("read").expect("block exists");
            let hash = block.header.hash_slow();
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
            connections.load(Ordering::SeqCst),
            0,
            "{} recent executions and traces make zero store connections",
            requests.len()
        );
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread")]
async fn execution_paused_across_an_archive_prune_is_refused() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = Arc::new(
            ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store"),
        );
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let mut args = archive_args(&url, true);
        const RETAIN: u64 = 16;
        args.exoware.archive_exoware_retain_segments = Some(RETAIN);
        args.exoware.archive_exoware_prune_grace_segments = 1;
        let harness = archive_node(Arc::clone(&chain_spec), short_retention(), args).await;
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
        let reader = Arc::new(ExowareHistoryReader::new(
            Arc::clone(&store),
            Arc::new(ProviderSource::new(provider.clone())),
            BlockVerifier::new(Arc::clone(&chain_spec)),
            chain_spec.chain().id(),
            chain_spec.genesis_hash(),
            ExowareReaderOptions {
                limits: ReaderLimits::default(),
                budget: Duration::from_secs(5),
                retry_after: RETENTION_TTL,
                prefetch_bytes: base_exoware_archive::DEFAULT_PREFETCH_BYTES,
            },
        ));
        let history = ArchiveHistory {
            archive: reader,
            provider: provider.clone(),
            converter: ArchiveConverter::new(Arc::clone(&chain_spec)),
            retention: RetentionCache::new(RETENTION_TTL),
            executor: Arc::new(ArchiveExecutor::new().expect("runtime")),
            budgets: ExecutionBudgets {
                call: Duration::from_secs(120),
                trace: Duration::from_secs(120),
            },
            negative_tx_hashes: Arc::new(NegativeTxCache::new(
                NEGATIVE_TX_HASH_CAPACITY,
                NEGATIVE_TX_HASH_TTL,
            )),
            lookup_pruning: false,
            speculative_passes: DEFAULT_SPECULATIVE_PASSES,
            speculative_reads: Arc::new(tokio::sync::Semaphore::new(DEFAULT_SPECULATIVE_READS)),
            speculative_queue: Arc::new(tokio::sync::Semaphore::new(
                SpeculationConfig::default().queue_capacity(),
            )),
            speculative_runners: Arc::new(tokio::sync::Semaphore::new(DEFAULT_SPECULATIVE_READS)),
            speculative_max_keys: DEFAULT_MAX_SPECULATIVE_KEYS,
            evm_config: BaseEvmConfig::base(Arc::clone(&chain_spec)),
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
        let PrunedState { state, conclude, deadline, .. } = history
            .state_at(number, hash, ExecutionKind::Call, started, None)
            .await
            .expect("archived state opens");
        assert_eq!(
            deadline,
            started + Duration::from_secs(120),
            "execution budget bounds the whole execution"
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
        let bob = read(Account::Bob.address()).await.expect("read task");
        assert!(
            matches!(bob, Ok(_) | Err(ProviderError::StateAtBlockPruned(2))),
            "the late read is a miss or a typed refusal, got {bob:?}"
        );
        let err = conclude.await.expect_err("the execution is refused at its conclusion");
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

#[tokio::test(flavor = "multi_thread")]
async fn unpruned_node_with_store_down_answers_locally() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let (counted_url, connections) = counting_store().await;
        let harness = archive_node(
            Arc::clone(&chain_spec),
            LocalNodeRetention::default(),
            archive_args(&counted_url, false),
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
        assert_eq!(connections.load(Ordering::SeqCst), 0, "local answers make zero store calls");

        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = Arc::new(
            ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store"),
        );
        let exporter = archive_args(&url, true)
            .exoware
            .build_exporter(Arc::clone(&chain_spec))
            .expect("exporter")
            .expect("export enabled");
        let exported = ArchiveExtension::export(
            exporter,
            harness.blockchain_provider(),
            tokio::sync::watch::Sender::new(None),
            std::future::ready(()),
        )
        .await;
        assert_eq!(exported, Ok(()), "a signaled exporter exits cleanly");
        let config = ExowareArchive::<ExowareStore>::read_config(&store.session())
            .await
            .expect("config read");
        assert_eq!(config, None, "a signaled exporter does not provision");

        let mut waiting = archive_args(&url, true);
        waiting.exoware.archive_exoware_provision = false;
        let waiting_exporter = waiting
            .exoware
            .build_exporter(Arc::clone(&chain_spec))
            .expect("exporter")
            .expect("export enabled");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let exporter_task = tokio::spawn(ArchiveExtension::export(
            waiting_exporter,
            harness.blockchain_provider(),
            tokio::sync::watch::Sender::new(None),
            async move {
                let _ = stopped.await;
            },
        ));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!exporter_task.is_finished(), "a missing config row is retried, not terminal");
        let config = archive_args(&url, true)
            .exoware
            .archive_config(chain_spec.chain().id(), chain_spec.genesis_hash())
            .expect("config");
        ExowareArchive::new(Arc::clone(&store)).provision(&config).await.expect("provision");
        wait_for_segment(&store, 0).await;
        assert!(!exporter_task.is_finished(), "the same exporter task published segment 0");
        stop.send(()).expect("exporter is still running");
        assert_eq!(
            exporter_task.await.expect("exporter task joins"),
            Ok(()),
            "a retrying exporter exits cleanly on shutdown"
        );
        simulator.abort();
    })
    .await
    .expect("test timed out");
}

async fn auth_call(harness: &TestHarness, method: &'static str, params: Value) -> Value {
    let mut array = jsonrpsee::core::params::ArrayParams::new();
    for param in params.as_array().expect("array params") {
        array.insert(param).expect("param");
    }
    match harness.engine().request::<Value>(method, array).await {
        Ok(value) => value,
        Err(jsonrpsee::core::ClientError::Call(err)) => {
            json!({
                "code": err.code(),
                "message": err.message(),
                "data": err.data().map(|d| d.get()),
            })
        }
        Err(err) => json!({ "transport": err.to_string(), "method": method }),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unset_labels_match_a_node_without_the_archive() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let (url, connections) = counting_store().await;
        let archive = archive_node(
            Arc::clone(&chain_spec),
            LocalNodeRetention::default(),
            archive_args(&url, false),
        )
        .await;
        let plain = archive_builder(chain_spec, LocalNodeRetention::default())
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
        assert_eq!(connections.load(Ordering::SeqCst), 0, "unset labels make zero store calls");
    })
    .await
    .expect("e2e run timed out");
}

#[tokio::test(flavor = "multi_thread")]
async fn pending_hash_polling_skips_the_store() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let connections = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&connections);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });

        let retention = LocalNodeRetention {
            pruning: PruningArgs {
                block_interval: Some(1),
                transaction_lookup_distance: Some(RETENTION),
                ..Default::default()
            },
            static_files: short_retention().static_files,
        };
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let harness = archive_node(chain_spec, retention, archive_args(&url, false)).await;
        let client = harness.rpc_client().expect("rpc client");
        let (_, _) = build_active_blocks(&harness).await;
        harness.advance_chain(RETENTION + 2 * BLOCKS_PER_SEGMENT).await.expect("advance");
        assert!(
            harness
                .blockchain_provider()
                .get_prune_checkpoint(PruneSegment::TransactionLookup)
                .expect("checkpoint")
                .and_then(|c| c.block_number)
                .is_some(),
            "transaction lookup is pruned"
        );

        let (pending, pending_hash) = Account::Alice
            .sign_txn_request(
                BaseTransactionRequest::default()
                    .to(Account::Bob.address())
                    .value(U256::from(1))
                    .nonce(ACTIVE_BLOCKS * 2),
            )
            .expect("pending tx");
        assert_eq!(
            call(&client, "eth_sendRawTransaction", json!([pending])).await,
            json!(pending_hash)
        );

        for method in ["eth_getTransactionReceipt", "eth_getTransactionByHash"] {
            let val = call(&client, method, json!([pending_hash])).await;
            if method == "eth_getTransactionReceipt" {
                assert_eq!(val, Value::Null);
            } else {
                assert_eq!(val["hash"], json!(pending_hash));
            }
        }
        assert_eq!(connections.load(Ordering::SeqCst), 0, "pooled hash skips store");
    })
    .await
    .expect("test timed out");
}

/// Fix #9: archive overrides replace only methods already registered on each transport.
/// When HTTP omits `eth` (`--http.api net`) and WS enables `eth` (`--ws.api eth`), HTTP rejects
/// `eth_*` with Method Not Found (`-32601`) while WS serves `eth_getBlockByNumber`.
#[tokio::test(flavor = "multi_thread")]
async fn archive_methods_respect_per_transport_modules() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let expected_genesis = chain_spec.genesis_hash();
        let harness = TestHarness::builder()
            .with_chain_spec(chain_spec)
            .with_http_rpc_modules(RpcModuleSelection::from([RethRpcModule::Net]))
            .with_ws_rpc_modules(RpcModuleSelection::from([RethRpcModule::Eth]))
            .with_ext::<ArchiveExtension>(archive_args("http://127.0.0.1:1", false))
            .build()
            .await
            .expect("node starts");

        let http_client = harness.rpc_client().expect("http client");
        let net_version = call(&http_client, "net_version", json!([])).await;
        assert!(
            net_version.is_string(),
            "HTTP keeps configured net_version method, got {net_version}"
        );
        let http_eth = call(&http_client, "eth_getBlockByNumber", json!(["0x0", false])).await;
        assert_eq!(
            http_eth["code"],
            json!(-32601),
            "HTTP without eth must reject eth_getBlockByNumber as Method not found: {http_eth}"
        );

        let (mut ws, _) = connect_async(harness.ws_url()).await.expect("ws connects");
        ws.send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "eth_getBlockByNumber",
                "params": ["0x0", false],
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("ws send");
        let reply = loop {
            match ws.next().await.expect("ws message").expect("ws ok") {
                Message::Text(text) => break serde_json::from_str::<Value>(&text).expect("json"),
                _ => continue,
            }
        };
        assert_eq!(
            reply["result"]["hash"],
            json!(expected_genesis),
            "WS with eth must serve eth_getBlockByNumber: {reply}"
        );
    })
    .await
    .expect("test timed out");
}

/// With the archive on, `eth_getTransactionCount` answers exactly as the Base transaction
/// override does: the seeded channel value after Everest, the same error before, and the
/// protocol nonce for `nonce_key` 0.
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
            )
            .with_ext::<ArchiveExtension>(archive_args("http://127.0.0.1:1", false))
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

/// Fix #10: when only receipts are pruned (bodies retained), reth returns `InvalidBlockRange`
/// rather than 4444 for `eth_feeHistory` with reward percentiles. The archive override must
/// still route over validated bounds and a fresh body/receipt floor.
#[tokio::test(flavor = "multi_thread")]
async fn fee_history_over_receipt_only_pruned_blocks_serves_from_archive() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store");
        let retention = LocalNodeRetention {
            pruning: PruningArgs {
                block_interval: Some(1),
                receipts_distance: Some(RETENTION),
                ..Default::default()
            },
            static_files: short_retention().static_files,
        };
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let harness = archive_builder(chain_spec, retention)
            .with_rpc_cache_blocks(4)
            .with_ext::<TxBaseRpcExtension>(())
            .with_ext::<ArchiveExtension>(archive_args(&url, true))
            .build()
            .await
            .expect("node starts");
        let client = harness.rpc_client().expect("rpc client");

        let _ = build_active_blocks(&harness).await;
        // Starts at block 0 so reth's in-memory FeeHistoryCache (whose lower bound starts at
        // block 1) misses and exercises the local receipt read path.
        let query = json!(["0x7", "0x6", [10.0, 50.0, 90.0]]);
        let before = call(&client, "eth_feeHistory", query.clone()).await;
        assert!(
            before.get("code").is_none() && before["reward"].is_array(),
            "eth_feeHistory succeeds before receipt pruning: {before}"
        );

        let provider = harness.blockchain_provider();
        while provider
            .get_prune_checkpoint(PruneSegment::Receipts)
            .expect("checkpoint")
            .and_then(|c| c.block_number)
            .is_none_or(|pruned| pruned < ACTIVE_BLOCKS)
        {
            harness.advance_chain(BLOCKS_PER_SEGMENT).await.expect("advance");
            let head = harness.latest_block().number;
            if head >= 2 * BLOCKS_PER_SEGMENT {
                wait_for_segment(&store, head / BLOCKS_PER_SEGMENT - 2).await;
            }
        }
        assert!(
            provider.block_by_number(1).expect("body read").is_some(),
            "bodies must remain retained so only receipts are pruned"
        );
        let after = call(&client, "eth_feeHistory", query).await;
        assert_eq!(
            after, before,
            "eth_feeHistory with reward percentiles over receipt-only pruned range must match pre-prune"
        );
        // Invalid percentiles and beyond-head ranges keep reth's local error instead of routing.
        let invalid_pct = call(&client, "eth_feeHistory", json!(["0x7", "0x6", [90.0, 10.0]])).await;
        assert!(
            invalid_pct["code"].is_i64() && invalid_pct["code"] != json!(PRUNED_HISTORY),
            "unsorted percentiles must keep local invalid-params error, got {invalid_pct}"
        );
        let beyond_head = call(&client, "eth_feeHistory", json!(["0x7", "0x99999", [50.0]])).await;
        assert!(
            beyond_head["code"].is_i64() && beyond_head["code"] != json!(PRUNED_HISTORY),
            "beyond-head range must keep local error, got {beyond_head}"
        );
        simulator.abort();
    })
    .await
    .expect("e2e test timed out");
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
            archive_node(chain_spec, short_retention_with_lookup(), archive_args(&url, true)).await;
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
        assert_eq!(
            stored_markers(&store).await,
            vec![0, 1],
            "no segment is published while finality is held"
        );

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
            matches!(
                provider.block_by_number(18),
                Err(ProviderError::BlockExpired { requested: 18, .. })
            ),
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

const BACKFILL_CHILD_DATADIR: &str = "BASE_ARCHIVE_BACKFILL_TEST_DATADIR";
const BACKFILL_CHILD_ARGS: &str = "BASE_ARCHIVE_BACKFILL_TEST_ARGS";

#[derive(Debug, Parser)]
struct BackfillChildCommand {
    #[command(flatten)]
    args: ArchiveBackfillArgs,
}

/// Child entry point invoked by [`run_backfill_process`] so `archive-backfill` opens the live
/// source datadir read-only in a separate OS process (MDBX + static files + `RocksDB` secondary).
#[test]
#[ignore = "started as a child process by backfill_from_datadir_serves_a_pruned_reader"]
fn backfill_child_process() {
    let (Ok(datadir), Ok(flags)) =
        (std::env::var(BACKFILL_CHILD_DATADIR), std::env::var(BACKFILL_CHILD_ARGS))
    else {
        return;
    };
    let datadir = std::path::PathBuf::from(datadir);
    let args = BackfillChildCommand::try_parse_from(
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

async fn wait_for_persisted_finality<F, Fut>(
    harness: &TestHarness,
    block: u64,
    advance: F,
) -> PersistedHead
where
    F: Fn(u64) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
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

/// Archive backfill end to end: backfills from a live storage-v2 source datadir in a separate
/// read-only process with non-boundary `--to-block` caps, resumes with `--concurrency 3` and
/// `--verify-existing`, and verifies exact JSON parity from a pruned reader node.
#[tokio::test(flavor = "multi_thread")]
async fn backfill_from_datadir_serves_a_pruned_reader() {
    const RESUMED_BLOCK: u64 = 20;

    tokio::time::timeout(E2E_TIMEOUT, async {
        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store");
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let source = archive_builder(Arc::clone(&chain_spec), LocalNodeRetention::default())
            .with_ext::<TxBaseRpcExtension>(())
            .build()
            .await
            .expect("source starts");
        let reader =
            archive_node(Arc::clone(&chain_spec), short_retention(), archive_args(&url, false))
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
        let (resumed_call, resumed_hash) = contract_call(contract, 777, 2 * ACTIVE_BLOCKS);
        let resumed_txs =
            vec![l1_info_deposit(RESUMED_BLOCK), base_time_deposit(RESUMED_BLOCK), resumed_call];
        for node in [&source, &reader] {
            node.build_block_from_transactions(resumed_txs.clone()).await.expect("resumed block");
        }
        tx_hashes.push(resumed_hash);
        advance(3 * BLOCKS_PER_SEGMENT + 2 - RESUMED_BLOCK).await;
        let provider = source.blockchain_provider();
        for block in [ACTIVE_BLOCKS, RESUMED_BLOCK] {
            let accounts = provider.account_block_changeset(block).expect("account changes").len();
            let slots = provider.storage_changeset(block).expect("storage changes").len();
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
                (n, block.header.hash_slow())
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

        while source.latest_block().number < TIP {
            advance(BLOCKS_PER_SEGMENT).await;
        }
        let reader_provider = reader.blockchain_provider();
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
        for (method, params) in [&resumed_requests[0], &resumed_requests[3]] {
            let value = call(&reader_client, method, params.clone()).await;
            assert_eq!(
                value["code"],
                json!(PRUNED_HISTORY),
                "before the resume the reader can answer {method} {params} neither locally nor \
                 from the archive, got {value}"
            );
        }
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

fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) {
    std::fs::create_dir_all(dst).expect("create dst dir");
    for entry in std::fs::read_dir(src).expect("read src dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_dir_recursive(&path, &target);
        } else {
            std::fs::copy(&path, &target).expect("copy file");
        }
    }
}

/// Fix #14: a missing interior changeset static file (with intact outer files at both ends of
/// `first..=last`) must be rejected by both `SourceEligibility::check` (publishing zero markers)
/// and per-block `ProviderSource` reads, while genuinely empty blocks in intact jars still return
/// `Ok(Vec::new())`.
#[tokio::test(flavor = "multi_thread")]
async fn backfill_refuses_missing_interior_changeset_file_without_publishing() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store");
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let retention = LocalNodeRetention {
            pruning: PruningArgs::default(),
            static_files: StaticFilesArgs {
                blocks_per_file_account_change_sets: Some(BLOCKS_PER_SEGMENT),
                blocks_per_file_storage_change_sets: Some(BLOCKS_PER_SEGMENT),
                ..Default::default()
            },
        };
        let source = archive_builder(Arc::clone(&chain_spec), retention)
            .with_ext::<TxBaseRpcExtension>(())
            .build()
            .await
            .expect("source starts");
        build_active_blocks(&source).await;
        source.advance_chain(3 * BLOCKS_PER_SEGMENT + 2 - ACTIVE_BLOCKS).await.expect("advance");
        wait_for_persisted_finality(&source, 3 * BLOCKS_PER_SEGMENT, |n| {
            let source = &source;
            async move {
                source.advance_chain(n).await.expect("advance");
            }
        })
        .await;

        let datadir = source.datadir().to_path_buf();
        let damaged = tempfile::tempdir().expect("tempdir");
        copy_dir_recursive(&datadir, damaged.path());
        let csoff_damaged = tempfile::tempdir().expect("tempdir");
        copy_dir_recursive(&datadir, csoff_damaged.path());
        drop(source);

        // Remove only the interior 8..=15 account-change-sets files.
        let sf_dir = damaged.path().join("static_files");
        let mut removed = 0usize;
        for entry in std::fs::read_dir(&sf_dir).expect("read static_files") {
            let entry = entry.expect("entry");
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("static_file_account-change-sets_8_15") {
                std::fs::remove_file(entry.path()).expect("remove interior jar file");
                removed += 1;
            }
        }
        assert!(removed > 0, "interior 8..=15 account-change-sets static files must exist");

        let (factory, provider) = ArchiveBackfill::open_source(
            Arc::clone(&chain_spec),
            ReadOnlyConfig::from_dirs(
                damaged.path(),
                damaged.path().join("static_files"),
                damaged.path().join("rocksdb"),
            ),
            reth_tasks::Runtime::test(),
        )
        .expect("damaged datadir opens read-only");
        assert!(factory.cached_storage_settings().is_v2(), "datadir must use storage v2");
        let files = factory.static_file_provider();
        assert_eq!(
            files.get_lowest_range_start(StaticFileSegment::AccountChangeSets),
            Some(0),
            "lowest static file still starts at block 0"
        );
        assert!(
            files.get_highest_static_file_block(StaticFileSegment::AccountChangeSets)
                >= Some(3 * BLOCKS_PER_SEGMENT - 1),
            "highest static file still covers segment 2"
        );

        // Preflight rejects the interior gap and leaves the store completely empty.
        let args = ArchiveArgs {
            exoware: ExowareArchiveArgs {
                archive_exoware_url: Some(url.clone()),
                archive_exoware_namespace: NAMESPACE.to_string(),
                archive_exoware_provision: true,
                archive_exoware_segment_blocks: BLOCKS_PER_SEGMENT,
                archive_exoware_timeout: Duration::from_secs(2),
                ..ExowareArchiveArgs::default()
            },
            ..ArchiveArgs::default()
        };
        let job = ArchiveBackfill {
            args: ArchiveBackfillArgs {
                archive: args,
                from_segment: Some(0),
                to_block: Some(3 * BLOCKS_PER_SEGMENT - 1),
                concurrency: 1,
                verify_existing: false,
            },
            chain_spec: Arc::clone(&chain_spec),
        };
        let err = job
            .run(&factory, provider.clone(), std::future::pending())
            .await
            .expect_err("backfill must refuse missing interior account-change-sets jar");
        assert!(
            matches!(
                err,
                BackfillError::SourceIneligible { block: 8, family: "account changesets", .. }
            ),
            "refusal must name block 8 and account changesets, got {err:?}"
        );
        assert_eq!(
            stored_markers(&store).await,
            Vec::<u64>::new(),
            "no marker may be published when an interior changeset file is missing"
        );

        // Even bypassing preflight, per-block reads must fail on the missing interior jar rather
        // than returning a silent empty changeset, while genuinely empty blocks in intact jars
        // still return Ok(Vec::new()).
        let block_source = ProviderSource::new(provider);
        assert!(
            block_source.account_changes(10).is_err(),
            "per-block account_changes read in missing interior jar must error, not return empty"
        );
        assert_eq!(
            block_source.storage_changes(17).expect("intact empty block storage changes"),
            Vec::new(),
            "genuinely empty block in intact jar must still return Ok(empty)"
        );

        // Removing only the `.csoff` sidecar for an interior storage-change-sets jar must also
        // fail both preflight and per-block reads.
        let csoff_path =
            csoff_damaged.path().join("static_files/static_file_storage-change-sets_8_15.csoff");
        assert!(csoff_path.exists(), "storage-change-sets 8..=15 .csoff sidecar must exist");
        std::fs::remove_file(&csoff_path).expect("remove .csoff sidecar");
        let (factory2, provider2) = ArchiveBackfill::open_source(
            Arc::clone(&chain_spec),
            ReadOnlyConfig::from_dirs(
                csoff_damaged.path(),
                csoff_damaged.path().join("static_files"),
                csoff_damaged.path().join("rocksdb"),
            ),
            reth_tasks::Runtime::test(),
        )
        .expect("csoff-damaged datadir opens read-only");
        let err = job
            .run(&factory2, provider2.clone(), std::future::pending())
            .await
            .expect_err("backfill must refuse missing .csoff sidecar");
        assert!(
            matches!(
                err,
                BackfillError::SourceIneligible { block: 8, family: "storage changesets", .. }
            ),
            "refusal must name block 8 and storage changesets, got {err:?}"
        );
        assert_eq!(stored_markers(&store).await, Vec::<u64>::new(), "still no marker published");
        assert!(
            ProviderSource::new(provider2).storage_changes(10).is_err(),
            "per-block storage_changes read without .csoff sidecar must error"
        );

        simulator.abort();
    })
    .await
    .expect("test timed out");
}

struct TamperState {
    mode: AtomicU8,
    h2_requests: AtomicUsize,
}

async fn tamper_middleware(
    State(state): State<Arc<TamperState>>,
    req: Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    if req.version() == axum::http::Version::HTTP_2 {
        state.h2_requests.fetch_add(1, Ordering::SeqCst);
    }
    let path = req.uri().path().to_string();
    match state.mode.load(Ordering::SeqCst) {
        1 if path == ROUTE_BLOCK => {
            // Substitute a request for block 2 so the server returns cryptographically valid
            // block 2 rows for a block 1 query; only local canonical_hash(1) rejects it.
            let (parts, _) = req.into_parts();
            let substituted = Request::from_parts(
                parts,
                Body::from(base_exoware_archive::BlockRequest { number: 2 }.encode()),
            );
            next.run(substituted).await
        }
        2 if path == ROUTE_STATE_RESOLVE => {
            let forged = ResolveStateResponse {
                values: vec![StateLookupValue::Storage(StateChangeLookup::UnchangedAt {
                    head_block: 87,
                    head_hash: B256::repeat_byte(0xEE),
                })],
            }
            .encode();
            Response::builder()
                .status(StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, CONTENT_TYPE_BINARY)
                .body(Body::from(forged))
                .expect("forged response")
        }
        3 if path == ROUTE_LOGS => {
            let omitted = LogsResponse { blocks: Vec::new() }.encode();
            Response::builder()
                .status(StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, CONTENT_TYPE_BINARY)
                .body(Body::from(omitted))
                .expect("omitted response")
        }
        4 => Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Body::empty())
            .expect("401 response"),
        _ => next.run(req).await,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pruned_remote_node_serves_eth_data_and_state_via_standalone_reader() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let (simulator, sim_url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = Arc::new(
            ExowareStore::connect(&sim_url, NAMESPACE, Duration::from_secs(5)).expect("store"),
        );
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let token = "e2e-standalone-reader-token";
        let server = ArchiveServer::lazy(
            Arc::clone(&store),
            BlockVerifier::new(Arc::clone(&chain_spec)),
            chain_spec.chain().id(),
            chain_spec.genesis_hash(),
            ArchiveServerConfig {
                auth_token: Some(token.to_string()),
                reader_limits: ReaderLimits::default(),
                request_timeout: Duration::from_secs(5),
                retry_after: Duration::from_millis(100),
                max_concurrent_requests: 64,
                ..ArchiveServerConfig::default()
            },
        );
        let tamper = Arc::new(TamperState {
            mode: AtomicU8::new(0),
            h2_requests: AtomicUsize::new(0),
        });
        let router: Router = server.router().layer(axum::middleware::from_fn_with_state(
            Arc::clone(&tamper),
            tamper_middleware,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let reader_url = format!("http://{}", listener.local_addr().expect("addr"));
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let harness = archive_node(
            Arc::clone(&chain_spec),
            short_retention(),
            remote_archive_args(&reader_url, token),
        )
        .await;
        let client = harness.rpc_client().expect("rpc client");

        let (contract, tx_hashes) = build_active_blocks(&harness).await;
        // Build two additional non-empty blocks (7 and 8) that are never queried pre-prune so
        // they are absent from reth's in-memory block cache when testing remote tampering/auth.
        for extra in 1..=2u64 {
            let num = ACTIVE_BLOCKS + extra;
            let (extra_call, _) =
                contract_call(contract, 200 + extra, ACTIVE_BLOCKS * 2 + extra - 1);
            harness
                .build_block_from_transactions(vec![
                    l1_info_deposit(num),
                    base_time_deposit(num),
                    extra_call,
                ])
                .await
                .expect("uncached active block");
        }
        harness
            .advance_chain(BLOCKS_PER_SEGMENT * 2 - (ACTIVE_BLOCKS + 2))
            .await
            .expect("advance");

        let provider = harness.blockchain_provider();
        let blocks: Vec<(u64, B256)> = (1..=ACTIVE_BLOCKS)
            .map(|n| {
                let block = provider.block_by_number(n).expect("read").expect("block exists");
                (n, block.header.hash_slow())
            })
            .collect();

        let requests: Vec<_> = number_requests(&blocks, contract, true)
            .into_iter()
            .chain(hash_requests(&blocks, &tx_hashes))
            .collect();
        let mut expected = Vec::with_capacity(requests.len());
        for (method, params) in &requests {
            let val = call(&client, method, params.clone()).await;
            assert!(
                val.get("code").is_none() && val.get("transport").is_none() && !val.is_null(),
                "{method} {params} must succeed before pruning, got {val}"
            );
            expected.push(val);
        }

        // Run a background exporter populating Exoware (independent of the remote reader node).
        let exporter = Box::new(ExowareExporter {
            store: Arc::clone(&store),
            verifier: BlockVerifier::new(Arc::clone(&chain_spec)),
            config: ArchiveConfig::new(
                chain_spec.chain().id(),
                chain_spec.genesis_hash(),
                BLOCKS_PER_SEGMENT,
                0,
                None,
            )
            .expect("config"),
            options: PublisherOptions::default(),
            provision: true,
        });
        let (hold_tx, _hold_rx) = watch::channel(None);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let exporter_task = tokio::spawn(ArchiveExtension::export(
            exporter,
            provider.clone(),
            hold_tx,
            async move {
                let _ = stop_rx.await;
            },
        ));

        wait_for_segment(&store, 0).await;
        while harness.latest_block().number < TIP {
            harness.advance_chain(BLOCKS_PER_SEGMENT).await.expect("advance");
            let head = harness.latest_block().number;
            wait_for_segment(&store, head / BLOCKS_PER_SEGMENT - 2).await;
        }

        // Add one retained block with a matching log to test cross-boundary log queries.
        let head = harness.latest_block().number;
        let (retained_call, _) = contract_call(contract, 999, ACTIVE_BLOCKS * 2 + 2);
        harness
            .build_block_from_transactions(vec![
                l1_info_deposit(head + 1),
                base_time_deposit(head + 1),
                retained_call,
            ])
            .await
            .expect("retained block");
        let retained_num = head + 1;

        assert!(
            matches!(provider.block_by_number(1), Err(ProviderError::BlockExpired { .. })),
            "block 1 body must be pruned locally"
        );

        // Post-prune exact JSON parity served over HTTP/2 from the standalone reader.
        for ((method, params), pre_prune) in requests.iter().zip(&expected) {
            let post_prune = call(&client, method, params.clone()).await;
            assert_eq!(
                &post_prune, pre_prune,
                "{method} {params} remote post-prune response diverged from pre-prune"
            );
        }
        assert!(
            tamper.h2_requests.load(Ordering::SeqCst) > 0,
            "remote reader traffic must use HTTP/2"
        );

        // Cross-boundary eth_getFilterLogs spanning remote archived + local retained blocks.
        let filter_id = call(
            &client,
            "eth_newFilter",
            json!([{ "fromBlock": "0x1", "toBlock": format!("0x{retained_num:x}"), "address": contract }]),
        )
        .await;
        let filter_logs = call(&client, "eth_getFilterLogs", json!([filter_id])).await;
        let filter_arr = filter_logs.as_array().expect("filter logs array");
        assert_eq!(
            filter_arr.len() as u64,
            ACTIVE_BLOCKS + 3,
            "eth_getFilterLogs returns remote archived + local retained logs"
        );

        // Tamper 1: standalone reader substitutes valid block 2 rows for an uncached pruned
        // non-empty block 7 request -> local canonical_hash(7) verification rejects it with 4444.
        tamper.mode.store(1, Ordering::SeqCst);
        let forged_block = call(&client, "eth_getBlockByNumber", json!(["0x7", true])).await;
        assert_eq!(
            forged_block["code"],
            json!(PRUNED_HISTORY),
            "wrong block substituted by standalone reader must fail closed: {forged_block}"
        );

        // Tamper 2: standalone reader forges UnchangedAt head_hash -> local canonical_hash check
        // refuses to read node state at an unverified anchor.
        tamper.mode.store(2, Ordering::SeqCst);
        let forged_head = call(&client, "eth_getStorageAt", json!([contract, "0x1", "0x1"])).await;
        assert_eq!(
            forged_head["code"],
            json!(PRUNED_HISTORY),
            "forged UnchangedAt head hash must fail closed: {forged_head}"
        );

        // Tamper 3: standalone reader omits blocks from a wildcard log query -> client rejects
        // incomplete response instead of returning empty logs.
        tamper.mode.store(3, Ordering::SeqCst);
        let omitted_logs =
            call(&client, "eth_getLogs", json!([{ "fromBlock": "0x1", "toBlock": "0x3" }])).await;
        assert_eq!(
            omitted_logs["code"],
            json!(PRUNED_HISTORY),
            "omitted wildcard logs must fail closed: {omitted_logs}"
        );

        // Tamper 4: unauthorized / credential mismatch on uncached non-empty block 8 -> pruned
        // read returns 4444, unknown tx hash stays null.
        tamper.mode.store(4, Ordering::SeqCst);
        let unauth_read = call(&client, "eth_getBlockByNumber", json!(["0x8", true])).await;
        assert_eq!(
            unauth_read["code"],
            json!(PRUNED_HISTORY),
            "unauthorized remote reader must fail closed: {unauth_read}"
        );
        let unknown = B256::repeat_byte(0xCD);
        assert_eq!(
            call(&client, "eth_getTransactionReceipt", json!([unknown])).await,
            Value::Null,
            "unknown hash stays null on remote auth failure"
        );

        // Recovery: restoring the honest standalone reader immediately serves block 7 cleanly.
        tamper.mode.store(0, Ordering::SeqCst);
        let recovered = call(&client, "eth_getBlockByNumber", json!(["0x7", true])).await;
        assert_eq!(recovered["number"], json!("0x7"), "honest block 7 served after tamper clears");

        let _ = stop_tx.send(());
        let _ = exporter_task.await;
        server_task.abort();
        simulator.abort();
    })
    .await
    .expect("remote e2e test timed out");
}

#[tokio::test(flavor = "multi_thread")]
async fn pruned_node_serves_export_endpoint_for_standalone_writer_while_reading_archive() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        // 1. Prune safety: an export-server node refuses Full pruning and short prune distances
        //    at or below --archive.export-server.min-retention-blocks at startup.
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let too_short_args = ArchiveArgs {
            export_server: ExportServerArgs {
                archive_export_server_listen: Some("127.0.0.1:0".parse().unwrap()),
                ..ExportServerArgs::default()
            },
            ..ArchiveArgs::default()
        };
        let short_err = TestHarness::builder()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_retention(short_retention())
            .with_ext::<ArchiveExtension>(too_short_args)
            .build()
            .await
            .expect_err("export-server node with distance <= min-retention-blocks must refuse");
        assert!(
            format!("{short_err:#}").contains("min-retention-blocks"),
            "refusal must name min-retention-blocks: {short_err:#}"
        );

        let mut full_prune = short_retention();
        full_prune.pruning.storage_history_distance = None;
        full_prune.pruning.storage_history_full = true;
        let bad_args = ArchiveArgs {
            export_server: ExportServerArgs {
                archive_export_server_listen: Some("127.0.0.1:0".parse().unwrap()),
                archive_export_server_min_retention_blocks: BLOCKS_PER_SEGMENT + 2,
                ..ExportServerArgs::default()
            },
            ..ArchiveArgs::default()
        };
        let err = TestHarness::builder()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_retention(full_prune)
            .with_ext::<ArchiveExtension>(bad_args)
            .build()
            .await
            .expect_err("export-server node with Full storage pruning must refuse to start");
        assert!(
            format!("{err:#}").contains("StorageHistory"),
            "refusal must name StorageHistory: {err:#}"
        );

        // 2. Stand up Exoware simulator + standalone reader server.
        let (simulator, sim_url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = Arc::new(
            ExowareStore::connect(&sim_url, NAMESPACE, Duration::from_secs(5)).expect("store"),
        );
        let reader_token = "e2e-reader-bearer-token";
        let export_token = "e2e-export-bearer-token";
        let reader_server = ArchiveServer::lazy(
            Arc::clone(&store),
            BlockVerifier::new(Arc::clone(&chain_spec)),
            chain_spec.chain().id(),
            chain_spec.genesis_hash(),
            ArchiveServerConfig {
                auth_token: Some(reader_token.to_string()),
                reader_limits: ReaderLimits::default(),
                request_timeout: Duration::from_secs(5),
                retry_after: Duration::from_millis(100),
                ..ArchiveServerConfig::default()
            },
        );
        let reader_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let reader_url = format!("http://{}", reader_listener.local_addr().expect("addr"));
        let (reader_stop_tx, reader_stop_rx) = tokio::sync::oneshot::channel::<()>();
        let reader_task = tokio::spawn(async move {
            let _ = reader_server
                .serve(reader_listener, async move {
                    let _ = reader_stop_rx.await;
                })
                .await;
        });

        // Reserve an ephemeral port for the node's read-only --archive.export-server.listen.
        let export_probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let export_addr = export_probe.local_addr().expect("addr");
        drop(export_probe);
        let export_url = format!("http://{export_addr}");

        // 3. Launch a pruned full node with BOTH remote archive reader AND read-only export
        //    server enabled simultaneously (and NO in-process exporter / NO ExEx WAL).
        let mut combined_args = remote_archive_args(&reader_url, reader_token);
        combined_args.export_server = ExportServerArgs {
            archive_export_server_listen: Some(export_addr),
            archive_export_server_min_retention_blocks: BLOCKS_PER_SEGMENT + 2,
            auth_token_override: Some(export_token.to_string()),
            ..ExportServerArgs::default()
        };
        let harness = archive_node(Arc::clone(&chain_spec), short_retention(), combined_args).await;
        let client = harness.rpc_client().expect("rpc client");

        let (contract, tx_hashes) = build_active_blocks(&harness).await;
        harness.advance_chain(BLOCKS_PER_SEGMENT * 2 - (ACTIVE_BLOCKS + 2)).await.expect("advance");

        let provider = harness.blockchain_provider();
        let blocks: Vec<(u64, B256)> = (1..=ACTIVE_BLOCKS)
            .map(|n| {
                let block = provider.block_by_number(n).expect("read").expect("block exists");
                (n, block.header.hash_slow())
            })
            .collect();
        let requests: Vec<_> = number_requests(&blocks, contract, true)
            .into_iter()
            .chain(hash_requests(&blocks, &tx_hashes))
            .collect();
        let mut expected = Vec::with_capacity(requests.len());
        for (method, params) in &requests {
            let val = call(&client, method, params.clone()).await;
            assert!(
                val.get("code").is_none() && val.get("transport").is_none() && !val.is_null(),
                "{method} {params} must succeed before pruning, got {val}"
            );
            expected.push(val);
        }

        // 4. Start standalone ArchiveWriter configured with a multi-node pool containing a dead
        //    primary upstream + the live base-reth-node export endpoint (verifying automatic
        //    failover + Bearer auth + HTTP/2 block/changeset export with zero in-process writer).
        let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let dead_url = format!("http://{}", dead_listener.local_addr().expect("addr"));
        drop(dead_listener);

        let config = ArchiveConfig::new(
            chain_spec.chain().id(),
            chain_spec.genesis_hash(),
            BLOCKS_PER_SEGMENT,
            0,
            None,
        )
        .expect("config");
        let writer_source = Arc::new(
            RemoteBlockSource::connect(
                &[dead_url, export_url.clone()],
                BlockVerifier::new(Arc::clone(&chain_spec)),
                chain_spec.chain().id(),
                chain_spec.genesis_hash(),
                RemoteBlockSourceOptions {
                    auth_token: Some(export_token.to_string()),
                    cooldown: Duration::from_secs(30),
                    ..RemoteBlockSourceOptions::default()
                },
            )
            .expect("remote block source"),
        );
        let writer = ArchiveWriter {
            store: Arc::clone(&store),
            source: writer_source,
            verifier: BlockVerifier::new(Arc::clone(&chain_spec)),
            config,
            options: PublisherOptions {
                idle_interval: Duration::from_millis(50),
                ..PublisherOptions::default()
            },
            provision: true,
        };
        let (writer_stop_tx, writer_stop_rx) = tokio::sync::oneshot::channel::<()>();
        let writer_task = tokio::spawn(writer.run_until(async move {
            let _ = writer_stop_rx.await;
        }));

        // Advance the node past local retention while the standalone writer archives segments.
        wait_for_segment(&store, 0).await;
        while harness.latest_block().number < TIP {
            harness.advance_chain(BLOCKS_PER_SEGMENT).await.expect("advance");
            let head = harness.latest_block().number;
            wait_for_segment(&store, head / BLOCKS_PER_SEGMENT - 2).await;
        }

        assert!(
            matches!(provider.block_by_number(1), Err(ProviderError::BlockExpired { .. })),
            "block 1 body must be pruned locally"
        );

        // 5. Pruned node serves every covered RPC over standalone-writer-archived data with exact
        //    JSON parity against pre-prune responses.
        for ((method, params), pre_prune) in requests.iter().zip(&expected) {
            let post_prune = call(&client, method, params.clone()).await;
            assert_eq!(
                &post_prune, pre_prune,
                "{method} {params} post-prune response diverged when archived by standalone writer"
            );
        }

        // 6. Stop writer, audit every published segment, and verify idempotent restart does not
        //    corrupt or regress markers.
        let _ = writer_stop_tx.send(());
        writer_task.await.expect("writer joins").expect("writer stops cleanly");
        let highest_before = ExowareArchive::<ExowareStore>::highest_marker(&store.session())
            .await
            .expect("read marker")
            .expect("segments published");
        let auditor = SegmentAuditor::new(
            ExowareArchive::new(Arc::clone(&store)),
            config,
            BlockVerifier::new(Arc::clone(&chain_spec)),
        );
        for seg in 0..=highest_before.segment {
            assert!(auditor.audit_segment(seg).await.expect("audit").is_clean(), "segment {seg}");
        }

        // Restart a fresh standalone writer against the already-populated store; it resumes at
        // highest + 1 without rewriting or altering any committed segment.
        let rerun_src = Arc::new(
            RemoteBlockSource::connect(
                std::slice::from_ref(&export_url),
                BlockVerifier::new(Arc::clone(&chain_spec)),
                chain_spec.chain().id(),
                chain_spec.genesis_hash(),
                RemoteBlockSourceOptions {
                    auth_token: Some(export_token.to_string()),
                    ..RemoteBlockSourceOptions::default()
                },
            )
            .expect("rerun source"),
        );
        let rerun = ArchiveWriter {
            store: Arc::clone(&store),
            source: rerun_src,
            verifier: BlockVerifier::new(Arc::clone(&chain_spec)),
            config,
            options: PublisherOptions {
                idle_interval: Duration::from_millis(50),
                ..PublisherOptions::default()
            },
            provision: true,
        };
        let (rerun_stop_tx, rerun_stop_rx) = tokio::sync::oneshot::channel::<()>();
        let rerun_task = tokio::spawn(rerun.run_until(async move {
            let _ = rerun_stop_rx.await;
        }));
        tokio::time::sleep(Duration::from_millis(250)).await;
        let _ = rerun_stop_tx.send(());
        rerun_task.await.expect("rerun joins").expect("rerun stops cleanly");
        let highest_after = ExowareArchive::<ExowareStore>::highest_marker(&store.session())
            .await
            .expect("read marker")
            .expect("segments present");
        assert!(highest_after.segment >= highest_before.segment);
        for seg in 0..=highest_after.segment {
            assert!(
                auditor.audit_segment(seg).await.expect("audit after rerun").is_clean(),
                "segment {seg} clean after idempotent rerun"
            );
        }

        let _ = reader_stop_tx.send(());
        let _ = reader_task.await;
        simulator.abort();
    })
    .await
    .expect("standalone writer e2e test timed out");
}
