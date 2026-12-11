//! RPC routing, retention startup enforcement, transport filtering, and exporter lifecycle tests.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use alloy_genesis::Genesis;
use alloy_primitives::{B256, U256};
use base_archive::{ArchiveError, BlockSource, BlockVerifier, HistoryExporter};
use base_archive_rpc::{ArchiveExtension, ProviderSource};
use base_common_rpc_types::BaseTransactionRequest;
use base_execution_base_tx_rpc_node::TxBaseRpcExtension;
use base_execution_chainspec::BaseChainSpec;
use base_exoware_archive::{
    ArchiveStore, ExowareArchive, ExowareExporter, ExowareStore, PublisherOptions,
};
use base_node_runner::test_utils::{
    LocalNodeRetention, RethRpcModule, RpcModuleSelection, TestHarness,
};
use base_test_utils::{Account, build_test_genesis, build_test_genesis_cobalt};
use futures::{SinkExt, StreamExt};
use reth_chainspec::EthChainSpec;
use reth_node_core::args::PruningArgs;
use reth_prune_types::PruneSegment;
use reth_storage_api::{BlockReader, PruneCheckpointReader, StateProviderFactory};
use serde_json::{Value, json};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::helpers::{
    ACTIVE_BLOCKS, BLOCKS_PER_SEGMENT, E2E_TIMEOUT, NAMESPACE, PRUNED_HISTORY, RETENTION,
    archive_args, archive_builder, archive_node, auth_call, base_time_deposit, build_active_blocks,
    call, counting_store, genesis_with_channel_nonce, l1_info_deposit, short_retention,
    spawn_exporter, wait_for_segment,
};

#[tokio::test(flavor = "multi_thread")]
async fn retention_shorter_than_a_segment_refuses_to_start() {
    let mut retention = short_retention();
    retention.pruning.minimum_distance = Some(BLOCKS_PER_SEGMENT / 2);
    retention.pruning.account_history_distance = Some(BLOCKS_PER_SEGMENT / 2);
    let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
    let err = TestHarness::builder()
        .with_chain_spec(chain_spec)
        .with_retention(retention)
        .with_ext::<ArchiveExtension>(archive_args("http://127.0.0.1:1"))
        .build()
        .await
        .expect_err("the node refuses to start");
    let msg = format!("{err:#}");
    assert!(msg.contains("AccountHistory"), "refusal names the failing segment: {msg}");
    assert!(msg.contains("40 blocks"), "refusal names the required retention: {msg}");
}

#[tokio::test(flavor = "multi_thread")]
async fn unpruned_node_with_store_down_answers_locally() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let (counted_url, connections) = counting_store().await;
        let harness = archive_node(
            Arc::clone(&chain_spec),
            LocalNodeRetention::default(),
            archive_args(&counted_url),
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
        let config = archive_args(&url)
            .exoware
            .archive_config(chain_spec.chain().id(), chain_spec.genesis_hash())
            .expect("config");
        let export_source = Arc::new(
            ProviderSource::for_export(harness.blockchain_provider()).expect("export source"),
        );
        let preflight = |source: Arc<ProviderSource<_>>| {
            Box::new(move |next| match source.export_availability()?.first_missing(next) {
                Some((family, earliest)) => {
                    Err(ArchiveError::ExportGap { block: next, family, earliest })
                }
                None => Ok(()),
            })
        };
        let exporter = ExowareExporter {
            store: Arc::clone(&store),
            verifier: BlockVerifier::new(Arc::clone(&chain_spec)),
            config,
            options: PublisherOptions::default(),
            provision: true,
        };
        let exported = Box::new(exporter)
            .run(
                Arc::clone(&export_source) as Arc<dyn BlockSource>,
                preflight(Arc::clone(&export_source)),
                tokio::sync::watch::Sender::new(None),
                Box::pin(std::future::ready(())),
            )
            .await;
        assert_eq!(exported, Ok(()), "a signaled exporter exits cleanly");
        let stored_config = ExowareArchive::<ExowareStore>::read_config(&store.session())
            .await
            .expect("config read");
        assert_eq!(stored_config, None, "a signaled exporter does not provision");

        let waiting_exporter = ExowareExporter {
            store: Arc::clone(&store),
            verifier: BlockVerifier::new(Arc::clone(&chain_spec)),
            config,
            options: PublisherOptions {
                idle_interval: Duration::from_millis(50),
                ..PublisherOptions::default()
            },
            provision: false,
        };
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let exporter_task = tokio::spawn(Box::new(waiting_exporter).run(
            Arc::clone(&export_source) as Arc<dyn BlockSource>,
            preflight(export_source),
            tokio::sync::watch::Sender::new(None),
            Box::pin(async move {
                let _ = stopped.await;
            }),
        ));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!exporter_task.is_finished(), "a missing config row is retried, not terminal");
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

#[tokio::test(flavor = "multi_thread")]
async fn unset_labels_match_a_node_without_the_archive() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let (url, connections) = counting_store().await;
        let archive = archive_node(
            Arc::clone(&chain_spec),
            LocalNodeRetention::default(),
            archive_args(&url),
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
        let harness = archive_node(chain_spec, retention, archive_args(&url)).await;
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
            .with_ext::<ArchiveExtension>(archive_args("http://127.0.0.1:1"))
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
                archive_args("http://127.0.0.1:1"),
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
            .with_ext::<ArchiveExtension>(archive_args("http://127.0.0.1:1"))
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
        let store = Arc::new(
            ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store"),
        );
        let retention = LocalNodeRetention {
            pruning: PruningArgs {
                block_interval: Some(1),
                receipts_distance: Some(RETENTION),
                ..Default::default()
            },
            static_files: short_retention().static_files,
        };
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let harness = archive_builder(Arc::clone(&chain_spec), retention)
            .with_rpc_cache_blocks(4)
            .with_ext::<TxBaseRpcExtension>(())
            .with_ext::<ArchiveExtension>(archive_args(&url))
            .build()
            .await
            .expect("node starts");
        let exporter = spawn_exporter(&store, &chain_spec, &harness, None, None);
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
        exporter.stop().await.expect("exporter exits cleanly");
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
