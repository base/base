//! Historical RPC and EVM execution parity across pruning modes, corruption refusals, and
//! mid-execution archive prune races.

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_rpc_client::RpcClient;
use base_archive::BlockVerifier;
use base_archive_rpc::{
    ArchiveConverter, ArchiveExecutor, ArchiveHistory, DEFAULT_MAX_SPECULATIVE_KEYS,
    DEFAULT_SPECULATIVE_PASSES, DEFAULT_SPECULATIVE_READS, ExecutionBudgets,
    NEGATIVE_TX_HASH_CAPACITY, NEGATIVE_TX_HASH_TTL, NegativeTxCache, ProviderSource,
    RETENTION_TTL, RetentionCache, SpeculationConfig,
};
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::BaseEvmConfig;
use base_execution_rpc::{ExecutionKind, PrunedHistory, PrunedState};
use base_exoware_archive::{
    ArchiveKey, ArchiveStore, BlockCodec, ExowareArchive, ExowareHistoryReader,
    ExowareReaderOptions, ExowareStore, Family, ReaderLimits, StateKey, StoreSession,
};
use base_node_runner::test_utils::LocalNodeRetention;
use base_test_utils::{Account, build_test_genesis};
use reth_chainspec::EthChainSpec;
use reth_node_core::args::PruningArgs;
use reth_prune_types::PruneSegment;
use reth_storage_api::{
    BlockHashReader, BlockNumReader, BlockReader, PruneCheckpointReader, StateProviderFactory,
    errors::ProviderError,
};
use serde_json::{Value, json};

use crate::helpers::{
    ACTIVE_BLOCKS, BLOCKS_PER_SEGMENT, E2E_TIMEOUT, NAMESPACE, PRUNED_HISTORY, READER, RETENTION,
    TIP, archive_args, archive_node, archive_node_with_max_logs, base_time_deposit,
    build_active_blocks, call, contract_call, counting_store, execution_requests, hash_requests,
    l1_info_deposit, number_requests, short_retention, slot_after, spawn_exporter,
    transaction_traces, wait_for_segment,
};

struct Scenario {
    name: &'static str,
    retention: LocalNodeRetention,
    pruned: PruneSegment,
    max_logs: Option<u64>,
    full: bool,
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
    let store =
        Arc::new(ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store"));
    let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
    let genesis = chain_spec.genesis_hash();
    // The full scenario corrupts archived rows mid-run and expects executions to read them.
    // The reader cache keeps rows of immutable segments it already read, so that node runs
    // without it; the other scenarios check parity with the cache on.
    let mut args = archive_args(&url);
    if scenario.full {
        args.exoware.archive_exoware_cache_bytes = 0;
    }
    let harness = archive_node_with_max_logs(
        Arc::clone(&chain_spec),
        scenario.retention,
        args,
        scenario.max_logs,
    )
    .await;
    let exporter = spawn_exporter(&store, &chain_spec, &harness, None, None);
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
    let head_after_prune = harness.latest_block().number;
    wait_for_segment(&store, head_after_prune / BLOCKS_PER_SEGMENT - 2).await;
    exporter.stop().await.expect("exporter stops cleanly");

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
            archive_node(chain_spec, LocalNodeRetention::default(), archive_args(&url)).await;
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
        const RETAIN: u64 = 16;
        let mut args = archive_args(&url);
        args.exoware.archive_exoware_retain_segments = Some(RETAIN);
        let harness = archive_node(Arc::clone(&chain_spec), short_retention(), args).await;
        let exporter = spawn_exporter(&store, &chain_spec, &harness, Some(RETAIN), Some(1));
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
            let head = harness.latest_block().number;
            if head >= 2 * BLOCKS_PER_SEGMENT {
                wait_for_segment(&store, head / BLOCKS_PER_SEGMENT - 2).await;
            }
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
        exporter.stop().await.expect("exporter stops cleanly");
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
