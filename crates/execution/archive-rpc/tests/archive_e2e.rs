#![cfg(feature = "exoware")]
//! End-to-end checks of the Exoware archive on a short-retention dev node.
//!
//! Covers startup retention enforcement, live segment export, local pruning, JSON parity
//! across all archive-backed `eth_` data and state RPCs (including `eth_feeHistory` and
//! `eth_getFilterLogs`), forged locator rejection, store-outage EIP-4444 errors, and the
//! pending-transaction pool short-circuit.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicUsize, Ordering},
    },
    time::Duration,
};

use alloy_consensus::Sealed;
use alloy_eips::{Decodable2718, Encodable2718};
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_rpc_client::RpcClient;
use axum::{
    Router,
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    response::Response,
};
use base_archive::BlockVerifier;
use base_archive_rpc::{
    ArchiveArgs, ArchiveExtension, ExowareArchiveArgs, ExportServerArgs, RemoteArchiveArgs,
};
use base_common_consensus::BaseTxEnvelope;
use base_common_rpc_types::BaseTransactionRequest;
use base_execution_base_tx_rpc_node::TxBaseRpcExtension;
use base_execution_chainspec::BaseChainSpec;
use base_exoware_archive::{
    ArchiveConfig, ArchiveKey, ArchiveServer, ArchiveServerConfig, ArchiveStore, ArchiveWriter,
    CONTENT_TYPE_BINARY, ExowareArchive, ExowareExporter, ExowareStore, LogsResponse,
    PublisherOptions, ROUTE_BLOCK, ROUTE_LOGS, ROUTE_STATE_RESOLVE, ReaderLimits,
    RemoteBlockSource, RemoteBlockSourceOptions, ResolveStateResponse, SegmentAuditor,
    StateChangeLookup, StateLookupValue,
};
use base_node_runner::test_utils::{
    L1_BLOCK_INFO_DEPOSIT_TX, LocalNodeRetention, RethRpcModule, RpcModuleSelection, TestHarness,
};
use base_protocol::BaseTimeUpdateTx;
use base_test_utils::{Account, build_test_genesis};
use reth_chainspec::EthChainSpec;
use reth_node_core::args::{PruningArgs, StaticFilesArgs};
use reth_prune_types::PruneSegment;
use reth_storage_api::{
    BlockReader, PruneCheckpointReader, TransactionsProvider, errors::ProviderError,
};
use serde_json::{Value, json};
use tokio::sync::watch;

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

async fn archive_node(
    chain_spec: Arc<BaseChainSpec>,
    retention: LocalNodeRetention,
    args: ArchiveArgs,
) -> TestHarness {
    TestHarness::builder()
        .with_chain_spec(chain_spec)
        .with_retention(retention)
        .with_rpc_modules(RpcModuleSelection::from([
            RethRpcModule::Eth,
            RethRpcModule::Debug,
            RethRpcModule::Trace,
        ]))
        .with_ext::<TxBaseRpcExtension>(())
        .with_ext::<ArchiveExtension>(args)
        .build()
        .await
        .expect("node starts")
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

fn eth_requests(
    blocks: &[(u64, B256)],
    tx_hashes: &[B256],
    contract: Address,
) -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    for (number, hash) in blocks {
        let tag = format!("0x{number:x}");
        out.push(("eth_getBlockByNumber", json!([tag, true])));
        out.push(("eth_getBlockByNumber", json!([tag, false])));
        out.push(("eth_getBlockByHash", json!([hash, true])));
        out.push(("eth_getBlockTransactionCountByNumber", json!([tag])));
        out.push(("eth_getBlockTransactionCountByHash", json!([hash])));
        if *number <= ACTIVE_BLOCKS {
            out.push(("eth_getBlockReceipts", json!([tag])));
            out.push(("eth_getBlockReceipts", json!([{ "blockHash": hash }])));
            out.push(("eth_getTransactionByBlockNumberAndIndex", json!([tag, "0x1"])));
            out.push(("eth_getTransactionByBlockHashAndIndex", json!([hash, "0x0"])));
            out.push(("eth_getLogs", json!([{ "blockHash": hash }])));
        }
        for account in [Account::Alice.address(), contract] {
            out.push(("eth_getBalance", json!([account, tag])));
            out.push(("eth_getTransactionCount", json!([account, tag])));
            out.push(("eth_getCode", json!([account, tag])));
        }
        out.push(("eth_getTransactionCount", json!([Account::Alice.address(), tag, "0x0"])));
        out.push(("eth_getStorageAt", json!([contract, "0x0", tag])));
        out.push(("eth_getBalance", json!([Account::Alice.address(), { "blockHash": hash }])));
        let probe = json!({ "from": Account::Alice.address(), "input": Bytes::from(PROBE) });
        let reader = json!({ contract.to_string(): { "code": Bytes::from(READER) } });
        out.push(("eth_call", json!([probe, tag])));
        out.push(("eth_call", json!([{ "to": contract }, tag, reader])));
        if *number <= 2 {
            let bundle =
                json!([{ "transactions": [{ "from": Account::Alice.address(), "to": contract }] }]);
            out.push((
                "eth_callMany",
                json!([bundle, { "blockNumber": tag, "transactionIndex": 3 }, reader]),
            ));
            out.push(("trace_block", json!([tag])));
            out.push(("debug_traceBlockByNumber", json!([tag, { "tracer": "callTracer" }])));
        }
    }
    let last = format!("0x{:x}", blocks.last().expect("blocks").0);
    let reader = json!({ contract.to_string(): { "code": Bytes::from(READER) } });
    out.push(("eth_getBlockByNumber", json!(["earliest", false])));
    out.push(("eth_call", json!([{ "to": contract }, "earliest", reader])));
    out.push(("eth_feeHistory", json!(["0x4", last, [10.0, 50.0, 90.0]])));
    out.push((
        "eth_getLogs",
        json!([{ "fromBlock": "earliest", "toBlock": last, "address": contract }]),
    ));
    out.push((
        "eth_getLogs",
        json!([{ "fromBlock": "0x1", "toBlock": last, "address": contract }]),
    ));
    for number in 1..=ACTIVE_BLOCKS {
        let deposit = alloy_primitives::keccak256(l1_info_deposit(number));
        out.push(("eth_getTransactionByHash", json!([deposit])));
        out.push(("eth_getTransactionReceipt", json!([deposit])));
    }
    for (idx, hash) in tx_hashes.iter().enumerate() {
        out.push(("eth_getTransactionByHash", json!([hash])));
        out.push(("eth_getTransactionReceipt", json!([hash])));
        if idx < 2 {
            out.push(("debug_traceTransaction", json!([hash, { "tracer": "callTracer" }])));
        }
    }
    out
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
async fn pruned_node_serves_eth_data_and_state_from_archive() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store");
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let harness = archive_node(chain_spec, short_retention(), archive_args(&url, true)).await;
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

        let requests = eth_requests(&blocks, &tx_hashes, contract);
        let mut expected = Vec::with_capacity(requests.len());
        for (method, params) in &requests {
            let val = call(&client, method, params.clone()).await;
            assert!(
                val.get("code").is_none() && val.get("transport").is_none() && !val.is_null(),
                "{method} {params} must succeed before pruning, got {val}"
            );
            expected.push(val);
        }

        // Advance past retention while exporting segments.
        wait_for_segment(&store, 0).await;
        while harness.latest_block().number < TIP {
            harness.advance_chain(BLOCKS_PER_SEGMENT).await.expect("advance");
            let head = harness.latest_block().number;
            wait_for_segment(&store, head / BLOCKS_PER_SEGMENT - 2).await;
        }

        // Add one retained block with a matching log to test cross-boundary log queries.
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
        let retained_num = head + 1;

        assert!(
            matches!(provider.block_by_number(1), Err(ProviderError::BlockExpired { .. })),
            "block 1 body must be pruned locally"
        );

        // Post-prune exact JSON parity across all covered eth_ methods.
        for ((method, params), pre_prune) in requests.iter().zip(&expected) {
            let post_prune = call(&client, method, params.clone()).await;
            assert_eq!(
                &post_prune, pre_prune,
                "{method} {params} post-prune response diverged from pre-prune"
            );
        }

        // Cross-boundary eth_getFilterLogs spanning archived + retained blocks.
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
            ACTIVE_BLOCKS + 1,
            "eth_getFilterLogs returns archived + retained logs"
        );

        // Forged transaction locator pointing at block 2 index 0 must be refused (4444) when
        // lookup is pruned, and forged block locator stays null.
        let forged_block = B256::repeat_byte(0xAA);
        let forged_tx = B256::repeat_byte(0xBB);
        let mut locator = [0u8; 12];
        locator[..8].copy_from_slice(&2u64.to_be_bytes());
        store
            .put(&[
                (
                    ArchiveKey::block_hash(forged_block, 0),
                    Bytes::copy_from_slice(&2u64.to_be_bytes()).into(),
                ),
                (ArchiveKey::tx_hash(forged_tx, 0), Bytes::copy_from_slice(&locator).into()),
            ])
            .await
            .expect("insert forged locators");
        assert_eq!(
            call(&client, "eth_getBlockByHash", json!([forged_block, true])).await,
            Value::Null,
            "forged block locator must not match"
        );
        let tx_resp = call(&client, "eth_getTransactionByHash", json!([forged_tx])).await;
        if provider.transaction_id(tx_hashes[0]).expect("index").is_none() {
            assert_eq!(tx_resp["code"], json!(PRUNED_HISTORY));
        }

        // Store outage: pruned number-addressed read fails with EIP-4444; unknown hash stays null.
        simulator.abort();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let uncached_outage = call(&client, "eth_getStorageAt", json!([contract, "0x1", "0x1"])).await;
        assert_eq!(
            uncached_outage["code"],
            json!(PRUNED_HISTORY),
            "pruned read on store outage returns 4444: {uncached_outage}"
        );
        let unknown = B256::repeat_byte(0xCC);
        assert_eq!(
            call(&client, "eth_getTransactionReceipt", json!([unknown])).await,
            Value::Null,
            "unknown hash stays null on store outage"
        );
    })
    .await
    .expect("e2e test timed out");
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

        let requests = eth_requests(&blocks, &tx_hashes, contract);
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
        harness.advance_chain(BLOCKS_PER_SEGMENT * 2 - ACTIVE_BLOCKS).await.expect("advance");

        let provider = harness.blockchain_provider();
        let blocks: Vec<(u64, B256)> = (1..=ACTIVE_BLOCKS)
            .map(|n| {
                let block = provider.block_by_number(n).expect("read").expect("block exists");
                (n, block.header.hash_slow())
            })
            .collect();
        let requests = eth_requests(&blocks, &tx_hashes, contract);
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
