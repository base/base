//! Shared dev-node fixtures, test contracts, RPC matrices, and exporter helpers for `archive_e2e`.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use alloy_consensus::Sealed;
use alloy_eips::{Decodable2718, Encodable2718};
use alloy_genesis::{Genesis, GenesisAccount};
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_rpc_client::RpcClient;
use base_archive::{ArchiveError, BlockVerifier, HistoryExporter};
use base_archive_rpc::{ArchiveArgs, ArchiveExtension, ExowareArchiveArgs, ProviderSource};
use base_common_consensus::BaseTxEnvelope;
use base_common_precompiles::NonceManagerStorage;
use base_common_rpc_types::BaseTransactionRequest;
use base_execution_base_tx_rpc_node::TxBaseRpcExtension;
use base_execution_chainspec::BaseChainSpec;
use base_exoware_archive::{
    ArchiveConfig, ArchiveKey, ArchiveStore, ExowareArchive, ExowareExporter, ExowareStore,
    PublisherOptions,
};
use base_node_runner::test_utils::{
    L1_BLOCK_INFO_DEPOSIT_TX, LocalNodeRetention, RethRpcModule, RpcModuleSelection, TestHarness,
    TestHarnessBuilder,
};
use base_protocol::BaseTimeUpdateTx;
use base_test_utils::{Account, build_test_genesis_everest};
use reth_chainspec::EthChainSpec;
use reth_node_core::args::{PruningArgs, StaticFilesArgs};
use serde_json::{Value, json};
use tokio::{sync::oneshot, task::JoinHandle};

pub(crate) const PRUNED_HISTORY: i64 = 4444;
pub(crate) const BLOCKS_PER_SEGMENT: u64 = 8;
pub(crate) const RETENTION: u64 = 64;
pub(crate) const ACTIVE_BLOCKS: u64 = 6;
pub(crate) const TIP: u64 = 96;
pub(crate) const E2E_TIMEOUT: Duration = Duration::from_secs(300);
pub(crate) const EXPORT_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const NAMESPACE: &str = "e2e-archive/";
pub(crate) const RETENTION_MARGIN: u64 = 32;

/// Runtime code: `sstore(0, calldataload(0)); log1(0, 0, calldataload(0))`.
pub(crate) const RUNTIME: [u8; 13] =
    [0x60, 0x00, 0x35, 0x80, 0x60, 0x00, 0x55, 0x60, 0x00, 0x60, 0x00, 0xa1, 0x00];

/// Runtime code reading slot 0 back: `mstore(0, sload(0)); return(0, 32)`.
pub(crate) const READER: [u8; 11] =
    [0x60, 0x00, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3];

/// Creation init code returning `blockhash(number - 1)` and caller's balance.
pub(crate) const PROBE: [u8; 19] = [
    0x43, 0x60, 0x01, 0x90, 0x03, 0x40, 0x60, 0x00, 0x52, 0x33, 0x31, 0x60, 0x20, 0x52, 0x60, 0x40,
    0x60, 0x00, 0xf3,
];

/// Creation init code returning `blockhash(number - 1)`.
pub(crate) const HASH_PROBE: [u8; 14] =
    [0x43, 0x60, 0x01, 0x90, 0x03, 0x40, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3];

/// `eth_callMany` index inside an active block: after deposits and first user tx, before the
/// contract call.
pub(crate) const MIDDLE_INDEX: u64 = 3;

/// Background [`ExowareExporter`] handle used to seed segments in reader e2e tests.
pub(crate) struct TestExporter {
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<Result<(), ArchiveError>>>,
}

impl TestExporter {
    /// Signals shutdown and waits for the exporter task to finish.
    pub(crate) async fn stop(mut self) -> Result<(), ArchiveError> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.task.take().expect("exporter task present").await.expect("exporter task joins")
    }
}

impl Drop for TestExporter {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Spawns a background [`ExowareExporter`] over `harness`'s provider targeting `store`.
pub(crate) fn spawn_exporter(
    store: &Arc<ExowareStore>,
    chain_spec: &Arc<BaseChainSpec>,
    harness: &TestHarness,
    retain_segments: Option<u64>,
    prune_grace_segments: Option<u64>,
) -> TestExporter {
    let (stop, shutdown) = oneshot::channel::<()>();
    let mut options = PublisherOptions {
        idle_interval: Duration::from_millis(50),
        ..PublisherOptions::default()
    };
    if let Some(grace) = prune_grace_segments {
        options.prune_grace_segments = grace;
    }
    let exporter = ExowareExporter {
        store: Arc::clone(store),
        verifier: BlockVerifier::new(Arc::clone(chain_spec)),
        config: ArchiveConfig::new(
            chain_spec.chain().id(),
            chain_spec.genesis_hash(),
            BLOCKS_PER_SEGMENT,
            0,
            retain_segments,
        )
        .expect("archive config"),
        options,
        provision: true,
    };
    let source =
        Arc::new(ProviderSource::for_export(harness.blockchain_provider()).expect("export source"));
    let task = tokio::spawn(Box::new(exporter).run(
        source,
        Box::new(|_| Ok(())),
        tokio::sync::watch::Sender::new(None),
        Box::pin(async move {
            let _ = shutdown.await;
        }),
    ));
    TestExporter { stop: Some(stop), task: Some(task) }
}

pub(crate) fn init_code() -> Bytes {
    let mut code = vec![0x60, 0x0d, 0x60, 0x0c, 0x60, 0x00, 0x39, 0x60, 0x0d, 0x60, 0x00, 0xf3];
    code.extend_from_slice(&RUNTIME);
    code.into()
}

pub(crate) fn l1_info_deposit(number: u64) -> Bytes {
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

pub(crate) fn base_time_deposit(number: u64) -> Bytes {
    BaseTimeUpdateTx::new(200)
        .expect("200 ms component is valid")
        .into_deposit_tx(number)
        .encoded_2718()
        .into()
}

pub(crate) fn short_retention() -> LocalNodeRetention {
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

pub(crate) fn archive_builder(
    chain_spec: Arc<BaseChainSpec>,
    retention: LocalNodeRetention,
) -> TestHarnessBuilder {
    TestHarness::builder().with_chain_spec(chain_spec).with_retention(retention).with_rpc_modules(
        RpcModuleSelection::from([RethRpcModule::Eth, RethRpcModule::Debug, RethRpcModule::Trace]),
    )
}

pub(crate) fn archive_args(url: &str) -> ArchiveArgs {
    ArchiveArgs {
        exoware: ExowareArchiveArgs {
            archive_exoware_url: Some(url.to_string()),
            archive_exoware_namespace: NAMESPACE.to_string(),
            archive_exoware_segment_blocks: BLOCKS_PER_SEGMENT,
            archive_exoware_timeout: Duration::from_secs(2),
            archive_exoware_min_retention_margin: RETENTION_MARGIN,
            ..ExowareArchiveArgs::default()
        },
        ..ArchiveArgs::default()
    }
}

pub(crate) async fn archive_node_with_max_logs(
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

pub(crate) async fn archive_node(
    chain_spec: Arc<BaseChainSpec>,
    retention: LocalNodeRetention,
    args: ArchiveArgs,
) -> TestHarness {
    archive_node_with_max_logs(chain_spec, retention, args, None).await
}

pub(crate) async fn counting_store() -> (String, Arc<AtomicUsize>) {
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

pub(crate) async fn stored_markers(store: &ExowareStore) -> Vec<u64> {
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

pub(crate) fn genesis_with_channel_nonce() -> Genesis {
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

pub(crate) async fn call(client: &RpcClient, method: &'static str, params: Value) -> Value {
    match client.request::<_, Value>(method, params.clone()).await {
        Ok(value) => value,
        Err(err) => err.as_error_resp().map_or_else(
            || json!({ "transport": err.to_string(), "method": method, "params": params }),
            |payload| json!({ "code": payload.code, "message": payload.message }),
        ),
    }
}

pub(crate) async fn auth_call(harness: &TestHarness, method: &'static str, params: Value) -> Value {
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

pub(crate) fn contract_call(contract: Address, value: u64, nonce: u64) -> (Bytes, B256) {
    Account::Alice
        .sign_txn_request(
            BaseTransactionRequest::default()
                .to(contract)
                .input(B256::from(U256::from(value)).0.to_vec().into())
                .nonce(nonce),
        )
        .expect("contract call tx")
}

pub(crate) async fn build_active_blocks(harness: &TestHarness) -> (Address, Vec<B256>) {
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

pub(crate) async fn wait_for_segment(store: &ExowareStore, segment: u64) {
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

pub(crate) const fn tx_count(number: u64) -> u64 {
    if number == 1 { 5 } else { 4 }
}

pub(crate) fn slot_after(number: u64) -> B256 {
    if number == 0 { B256::ZERO } else { B256::from(U256::from(100 + number)) }
}

pub(crate) fn execution_requests(
    number: u64,
    hash: B256,
    contract: Address,
) -> Vec<(&'static str, Value)> {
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
    out.push((
        "eth_simulateV1",
        json!([
            {
                "blockStateCalls": [{
                    "stateOverrides": reader,
                    "calls": [{ "from": alice, "to": contract }],
                }],
                "validation": false,
            },
            tag,
        ]),
    ));
    out
}

pub(crate) fn number_requests(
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

pub(crate) fn transaction_traces(hash: B256) -> Vec<(&'static str, Value)> {
    vec![
        ("debug_traceTransaction", json!([hash, {}])),
        ("debug_traceTransaction", json!([hash, { "tracer": "callTracer" }])),
        ("debug_traceTransaction", json!([hash, { "tracer": "prestateTracer" }])),
    ]
}

pub(crate) fn hash_requests(
    blocks: &[(u64, B256)],
    tx_hashes: &[B256],
) -> Vec<(&'static str, Value)> {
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
