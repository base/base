//! The new mempool on a running node. Once on, its head follows the node, each block it converts
//! agrees with the node's state, it answers the inserts, v2 with typed verdicts and the leader
//! bit, the node's own pool refuses every transaction, and the blocks are built from it.

use core::time::Duration;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use alloy_consensus::transaction::Recovered;
use alloy_eips::{BlockNumHash, eip2718::Encodable2718};
use alloy_primitives::{Address, B256, Bytes, TxHash, TxKind, U256};
use alloy_provider::Provider;
use alloy_rpc_types_eth::Block;
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::{
    BuilderApiExtension, BuilderApiExtensionArgs, BuilderApiExtensionConfig, BuilderConfig,
    MempoolFlag,
    test_utils::{
        ChainDriver, ChainDriverExt, Ipc, LocalInstance, LocalInstanceBuilder, ONE_ETH,
        chain_spec_with_upgrade, default_node_config, node_config_with_chain_spec, sign_base_tx,
        validity_expiry,
    },
};
use base_common_consensus::{
    BaseTxEnvelope, BaseTypedTransaction, Call, TxBase, TxBaseConstants, TxBaseSigned, TxDeposit,
};
use base_common_evm::BaseUpgrade;
use base_common_rpc_types::Transaction;
use base_execution_chainspec::BaseChainSpec;
use base_mempool::{Key, Status};
use base_mempool_actor::{ChainSource, Mempool, MempoolMode};
use base_mempool_check::{Head, ValiditySignatureMode};
use base_mempool_reth::RethChain;
use base_mempool_rpc::{
    InsertResponse, MempoolPage, TransactionValidity, ValidatedTransaction, ValidityOperator,
    ValidityPredicate, WireVerdict,
};
use base_node_runner::{BaseNodeExtension, NodeHooks};
use base_txpool_rpc::{TxPoolRpcConfig, TxPoolRpcExtension};
use reth_node_builder::NodeConfig;
use serde_json::Value;

const GWEI: u128 = 1_000_000_000;

/// How long a test waits for the pool before it fails: only a failing test waits that long.
const DEADLINE: Duration = Duration::from_secs(30);

/// How often a test waiting for the pool looks at it again.
const POLL: Duration = Duration::from_millis(10);

/// Hands the test the node's chain as the mempool reads it, once the node started.
#[derive(derive_more::Debug, Default, Clone)]
struct ChainProbe(#[debug(skip)] Arc<OnceLock<Arc<dyn ChainSource>>>);

impl BaseNodeExtension for ChainProbe {
    fn apply(self: Box<Self>, hooks: NodeHooks) -> NodeHooks {
        hooks.add_node_started_hook(move |node| {
            let chain: Arc<dyn ChainSource> = Arc::new(RethChain::new(node.provider)?);
            assert!(self.0.set(chain).is_ok(), "the node starts once");
            Ok(())
        })
    }
}

/// A node running the mempool as `flag` says, with the builder and pool RPCs, the mempool, and
/// the chain the mempool reads.
async fn instance(
    flag: MempoolFlag,
) -> eyre::Result<(LocalInstance, Mempool, Arc<dyn ChainSource>)> {
    instance_with(flag, default_node_config(), BuilderApiExtensionConfig::default()).await
}

/// [`instance`] on `node` with the builder RPC configured as `rpc`.
async fn instance_with(
    flag: MempoolFlag,
    node: NodeConfig<BaseChainSpec>,
    rpc: BuilderApiExtensionConfig,
) -> eyre::Result<(LocalInstance, Mempool, Arc<dyn ChainSource>)> {
    let probe = ChainProbe::default();
    let config = BuilderConfig::for_tests().with_mempool_flag(flag);
    let reads = TxPoolRpcConfig { mempool: Arc::clone(&config.mempool), ..Default::default() };
    let rpc = BuilderApiExtensionArgs::from(rpc).with_mempool(Arc::clone(&config.mempool));
    let instance = LocalInstanceBuilder::new(config)
        .with_node_config(node)
        .with_extension(Box::new(probe.clone()))
        .install_ext::<BuilderApiExtension>(rpc)
        .install_ext::<TxPoolRpcExtension>(reads)
        .build()
        .await?;
    let mempool = match instance.builder_config().mempool.get() {
        Some(MempoolMode::On(mempool)) => mempool.clone(),
        mode => panic!("the payload service starts the mempool, not {mode:?}"),
    };
    let chain = Arc::clone(probe.0.get().expect("the node started"));
    Ok((instance, mempool, chain))
}

/// `tx` with `validity`, as the ingress sends it to builders.
fn wire(
    tx: &Recovered<BaseTxEnvelope>,
    validity: Vec<ValidityPredicate>,
) -> (TxHash, ValidatedTransaction) {
    let validated = ValidatedTransaction {
        sender: tx.signer(),
        raw: tx.encoded_2718().into(),
        validity: TransactionValidity { validity, validity_signature: None },
    };
    (tx.tx_hash(), validated)
}

/// A transfer from `signer` on chain `chain_id`, as the ingress sends it to builders.
async fn validated(
    driver: &ChainDriver<Ipc>,
    signer: &PrivateKeySigner,
    chain_id: u64,
) -> (TxHash, ValidatedTransaction) {
    let tx = driver.create_transaction().with_signer(signer).with_chain_id(chain_id).build().await;
    wire(&tx, Vec::new())
}

/// A transfer of `value` wei to `to` from `signer`, tipping `tip` gwei per gas.
async fn transfer(
    driver: &ChainDriver<Ipc>,
    signer: &PrivateKeySigner,
    tip: u128,
    to: Address,
    value: u128,
) -> Recovered<BaseTxEnvelope> {
    let tx = driver.create_transaction().with_signer(signer).with_to(to).with_value(value);
    tx.with_max_priority_fee_per_gas(tip * GWEI).build().await
}

/// A Base transaction from `signer` on chain `chain_id`, at position `nonce_sequence` of nonce
/// key `nonce_key`, valid until `valid_before` ms (zero for no bound).
fn base_tx(
    signer: &PrivateKeySigner,
    chain_id: u64,
    nonce_key: U256,
    nonce_sequence: u64,
    valid_before: u64,
) -> eyre::Result<Recovered<BaseTxEnvelope>> {
    let tx = TxBase {
        chain_id,
        nonce_key,
        nonce_sequence,
        valid_before,
        max_fee_per_gas: 10 * GWEI,
        max_priority_fee_per_gas: GWEI,
        gas_limit: 200_000,
        calls: vec![vec![Call { to: Address::random(), value: U256::from(1), data: Bytes::new() }]],
        ..TxBase::default()
    };
    let auth = signer.sign_hash_sync(&tx.sender_signature_hash())?;
    let signed = TxBaseSigned::new(tx, auth.as_bytes().to_vec().into(), Bytes::new());
    Ok(Recovered::new_unchecked(signed.into(), signer.address()))
}

/// Inserts `txs` as one batch, each with its predicates, and returns their hashes once the
/// mempool holds them all.
async fn submit(
    driver: &ChainDriver<Ipc>,
    txs: Vec<(&Recovered<BaseTxEnvelope>, Vec<ValidityPredicate>)>,
) -> eyre::Result<Vec<TxHash>> {
    let (hashes, txs): (Vec<_>, Vec<_>) =
        txs.into_iter().map(|(tx, validity)| wire(tx, validity)).unzip();
    let verdicts = insert(driver, txs).await?;
    assert!(
        verdicts.iter().all(|v| *v == WireVerdict::Held),
        "the mempool holds each: {verdicts:?}"
    );
    Ok(hashes)
}

/// The transactions of `block` among `hashes`, in block order.
fn included(block: &Block<Transaction>, hashes: &[TxHash]) -> Vec<TxHash> {
    block.transactions.hashes().filter(|hash| hashes.contains(hash)).collect()
}

/// Inserts `txs` as one batch, once the mempool applied the node's latest block, and returns
/// the mempool's verdict on each. Without the wait, a block the test just built or funded may
/// not have reached the pool, which then checks the batch against its older head.
async fn insert(
    driver: &ChainDriver<Ipc>,
    txs: Vec<ValidatedTransaction>,
) -> eyre::Result<Vec<WireVerdict>> {
    let provider = driver.provider();
    let latest = provider.get_block_number().await?;
    let caught_up = async {
        loop {
            let snapshot: Result<MempoolPage, _> =
                provider.raw_request("base_mempoolPage".into(), (None::<TxHash>,)).await;
            if snapshot.is_ok_and(|snapshot| snapshot.head >= latest) {
                return;
            }
            tokio::time::sleep(POLL).await;
        }
    };
    tokio::time::timeout(DEADLINE, caught_up)
        .await
        .map_err(|_| eyre::eyre!("the mempool never reached block {latest}"))?;
    let response: InsertResponse =
        provider.raw_request("base_insertValidatedTransactionsV2".into(), (txs, false)).await?;
    Ok(response.verdicts)
}

/// The reason of a refusal.
fn reason(verdict: &WireVerdict) -> &str {
    match verdict {
        WireVerdict::NotNow { reason, .. } | WireVerdict::Final { reason } => reason,
        WireVerdict::Held => panic!("a refusal, not {verdict:?}"),
    }
}

/// Waits for the pool to apply the node's block `id`.
async fn reaches(mempool: &Mempool, id: BlockNumHash) -> bool {
    let reached = async {
        while mempool.head().id() != id {
            tokio::time::sleep(POLL).await;
        }
    };
    tokio::time::timeout(DEADLINE, reached).await.is_ok()
}

#[tokio::test]
async fn once_on_the_head_follows_the_node() -> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(3, ONE_ETH).await?;

    for signer in &accounts {
        let tx = transfer(&driver, signer, 1, Address::random(), 1).await;
        let hashes = submit(&driver, vec![(&tx, Vec::new())]).await?;
        let block = driver.build_new_block().await?;
        assert_eq!(included(&block, &hashes), hashes);
        let id = BlockNumHash::new(block.header.number, block.header.hash);
        assert!(reaches(&mempool, id).await, "the pool stays at {:?}", mempool.head().id());
    }
    Ok(())
}

/// Every block the pool converts gives the changes the node's state shows between the block's
/// parent and the block, and the head it reads from the block's L1 info is the head read from
/// the block's state.
#[tokio::test]
async fn converted_blocks_agree_with_the_node_state() -> eyre::Result<()> {
    let (instance, mempool, chain) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(4, ONE_ETH).await?;
    for signer in &accounts {
        let mut txs = Vec::new();
        let next = driver.provider().get_transaction_count(signer.address()).await?;
        for nonce in next..next + 3 {
            let tx = driver.create_transaction().with_signer(signer).with_nonce(nonce);
            txs.push(tx.with_to(Address::random()).build().await);
        }
        let hashes = submit(&driver, txs.iter().map(|tx| (tx, Vec::new())).collect()).await?;
        let block = driver.build_new_block().await?;
        assert_eq!(included(&block, &hashes), hashes);
    }

    let head = driver.latest().await?.header.number;
    let mut checked = 0;
    for number in 1..=head {
        let hash = driver.provider().get_block_by_number(number.into()).await?.unwrap().header.hash;
        let Some(block) = chain.block(hash) else { continue };
        let parent = chain.state(block.block().parent)?;
        let state = chain.state(hash)?;
        let changes = &block.block().changes;
        assert!(!changes.accounts.is_empty() && !changes.storage.is_empty(), "block {number}");
        for (address, change) in &changes.accounts {
            assert_eq!(parent.account(*address)?, change.before, "{address} before {number}");
            assert_eq!(state.account(*address)?, change.after, "{address} at {number}");
        }
        for (slot, change) in &changes.storage {
            assert_eq!(parent.storage(*slot)?, change.before, "{slot:?} before {number}");
            assert_eq!(state.storage(*slot)?, change.after, "{slot:?} at {number}");
        }
        let head = block.head();
        let read =
            Head::read(&*state, head.id(), head.timestamp_ms(), head.gas_limit(), head.upgrade())?;
        assert_eq!(read, *head, "head of block {number}");
        checked += 1;
    }
    assert!(chain.block(driver.latest().await?.header.hash).is_some(), "the head is in memory");
    assert!(checked >= 2, "only {checked} blocks in memory");
    assert!(mempool.audit().expect("the pool runs").is_ok());
    Ok(())
}

#[tokio::test]
async fn the_mempool_is_off_by_default() -> eyre::Result<()> {
    let instance = LocalInstanceBuilder::new(BuilderConfig::for_tests()).build().await?;
    assert!(matches!(instance.builder_config().mempool.get(), Some(MempoolMode::Off)));
    Ok(())
}

/// A node that keeps no block in memory would build every block without pool transactions, so
/// it does not start with the mempool on.
#[tokio::test]
async fn once_on_a_node_that_keeps_no_block_in_memory_does_not_start() {
    let mut node = default_node_config();
    node.engine.memory_block_buffer_target = Some(0);

    let Err(error) =
        instance_with(MempoolFlag::On, node, BuilderApiExtensionConfig::default()).await
    else {
        panic!("the node started");
    };

    assert!(format!("{error:#}").contains("--engine.memory-block-buffer-target"), "{error:#}");
}

#[tokio::test]
async fn once_on_the_mempool_answers_inserts() -> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(1, ONE_ETH).await?;
    let chain_id = driver.provider().get_chain_id().await?;
    let (hash, tx) = validated(&driver, &accounts[0], chain_id).await;
    let (_, foreign) = validated(&driver, &accounts[0], chain_id + 1).await;

    assert_eq!(insert(&driver, vec![tx.clone()]).await?, [WireVerdict::Held]);
    assert!(mempool.get(&hash).is_some(), "the mempool holds what it accepted");

    let verdicts = insert(&driver, vec![tx.clone(), foreign]).await?;
    assert_eq!(verdicts[0], WireVerdict::Held, "a transaction the mempool holds is held again");
    assert!(reason(&verdicts[1]).contains("chain"), "a refusal gives its reason: {verdicts:?}");

    let local = driver.provider().send_raw_transaction(&tx.raw).await;
    let error = local.expect_err("the node's own pool is closed").to_string();
    assert!(error.contains("transaction pool is closed"), "{error}");
    Ok(())
}

/// v2 answers each transaction with its verdict class and carries the leader bit the probe
/// keeps; an empty batch answers only the bit.
#[tokio::test]
async fn once_on_v2_answers_each_verdict_and_the_leader_bit() -> eyre::Result<()> {
    let leader = Arc::new(AtomicBool::new(false));
    let config = BuilderConfig::for_tests().with_mempool_flag(MempoolFlag::On);
    let rpc = BuilderApiExtensionConfig::default()
        .with_validity_signature_mode(ValiditySignatureMode::Required);
    let rpc = BuilderApiExtensionArgs::from(rpc)
        .with_mempool(Arc::clone(&config.mempool))
        .with_leader(Arc::clone(&leader));
    let instance =
        LocalInstanceBuilder::new(config).install_ext::<BuilderApiExtension>(rpc).build().await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(2, ONE_ETH).await?;
    let chain_id = driver.provider().get_chain_id().await?;
    let (_, held) = validated(&driver, &accounts[0], chain_id).await;
    let (_, foreign) = validated(&driver, &accounts[0], chain_id + 1).await;
    let broke = transfer(&driver, &PrivateKeySigner::random(), 1, Address::random(), 1).await;
    let unsigned = transfer(&driver, &accounts[1], 1, Address::random(), 1).await;
    let waits = ValidityPredicate::Balance {
        address: accounts[1].address(),
        op: ValidityOperator::GreaterThanOrEqual,
        value: U256::ZERO,
    };
    let batch = vec![held, foreign, wire(&broke, Vec::new()).1, wire(&unsigned, vec![waits]).1];
    let v2 = |txs: Vec<ValidatedTransaction>| async {
        driver
            .provider()
            .raw_request::<_, InsertResponse>(
                "base_insertValidatedTransactionsV2".into(),
                (txs, false),
            )
            .await
    };

    let response = v2(batch).await?;
    assert!(!response.leader);
    let [held, foreign, broke, unsigned] = &response.verdicts[..] else {
        panic!("one verdict per transaction: {response:?}");
    };
    assert_eq!(held, &WireVerdict::Held);
    assert!(
        matches!(foreign, WireVerdict::Final { reason } if reason.contains("chain")),
        "{foreign:?}"
    );
    assert!(
        matches!(broke, WireVerdict::NotNow { reason, .. } if reason.contains("pay")),
        "{broke:?}"
    );
    assert!(
        matches!(unsigned, WireVerdict::Final { reason } if reason.contains("signature")),
        "{unsigned:?}"
    );

    leader.store(true, Ordering::Relaxed);
    assert_eq!(v2(Vec::new()).await?, InsertResponse { leader: true, verdicts: Vec::new() });
    Ok(())
}

/// Once on, the mempool applies the node's admission policy: the most gas one transaction may
/// reserve, the smallest tip, and the largest transaction.
#[tokio::test]
async fn once_on_the_mempool_applies_the_node_txpool_policy() -> eyre::Result<()> {
    let mut node = default_node_config();
    node.txpool.max_tx_gas_limit = Some(100_000);
    node.txpool.minimum_priority_fee = Some(GWEI);
    node.txpool.max_tx_input_bytes = 1_000;
    let rpc = BuilderApiExtensionConfig::default();
    let (instance, _, _) = instance_with(MempoolFlag::On, node, rpc).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(4, ONE_ETH).await?;
    let tx =
        |n: usize| driver.create_transaction().with_signer(&accounts[n]).with_gas_limit(60_000);
    let fits = tx(0).with_max_priority_fee_per_gas(GWEI).build().await;
    let heavy = tx(1).with_max_priority_fee_per_gas(GWEI).with_gas_limit(150_000).build().await;
    let cheap = tx(2).with_max_priority_fee_per_gas(GWEI / 2).build().await;
    let large = tx(3)
        .with_max_priority_fee_per_gas(GWEI)
        .with_gas_limit(100_000)
        .with_input(Bytes::from(vec![1; 2_000]))
        .build()
        .await;
    let txs = [&fits, &heavy, &cheap, &large].map(|tx| wire(tx, Vec::new()).1);

    let verdicts = insert(&driver, txs.to_vec()).await?;
    assert_eq!(verdicts[0], WireVerdict::Held, "{verdicts:?}");
    for (verdict, refusal) in verdicts[1..].iter().zip(["gas", "priority fee", "bytes"]) {
        assert!(reason(verdict).contains(refusal), "{verdict:?}");
    }
    Ok(())
}

#[tokio::test]
async fn once_on_blocks_take_the_best_tip_first() -> eyre::Result<()> {
    let (instance, _, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(3, ONE_ETH).await?;
    let mut txs = Vec::new();
    for (signer, tip) in accounts.iter().zip([1, 3, 2]) {
        txs.push(transfer(&driver, signer, tip, Address::random(), 1).await);
    }
    let hashes = submit(&driver, txs.iter().map(|tx| (tx, Vec::new())).collect()).await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[1], hashes[2], hashes[0]]);
    Ok(())
}

#[tokio::test]
async fn once_on_a_lane_joins_in_nonce_order_once_its_gap_fills() -> eyre::Result<()> {
    let (instance, _, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let signer = &driver.fund_accounts(1, ONE_ETH).await?[0];
    let nonce = driver.provider().get_transaction_count(signer.address()).await?;
    let next = driver.create_transaction().with_signer(signer).with_nonce(nonce + 1).build().await;
    let first = driver.create_transaction().with_signer(signer).with_nonce(nonce).build().await;

    let later = submit(&driver, vec![(&next, Vec::new())]).await?;
    let block = driver.build_new_block().await?;
    assert!(included(&block, &later).is_empty(), "a transaction after a gap waits");

    let first = submit(&driver, vec![(&first, Vec::new())]).await?;
    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &[later[0], first[0]]), [first[0], later[0]]);
    Ok(())
}

#[tokio::test]
async fn once_on_what_a_full_block_leaves_out_joins_the_next() -> eyre::Result<()> {
    // A transfer uses 21k gas, and the block reserves each transaction's whole limit.
    const TRANSFER_GAS: u64 = 21_000;
    const RESERVED: u64 = 150_000;
    let (instance, _, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(3, ONE_ETH).await?;
    // Block room for the L1 info deposit, two transfers and the reserve of a third, not three.
    let system = driver.build_new_block().await?.header.gas_used;
    let driver = driver.with_gas_limit(system + TRANSFER_GAS + RESERVED + TRANSFER_GAS / 2);
    let mut txs = Vec::new();
    for (signer, tip) in accounts.iter().zip([3, 2, 1]) {
        let tx = driver.create_transaction().with_signer(signer).with_gas_limit(RESERVED);
        let tx = tx.with_to(Address::random()).with_max_priority_fee_per_gas(tip * GWEI);
        txs.push(tx.build().await);
    }
    let hashes = submit(&driver, txs.iter().map(|tx| (tx, Vec::new())).collect()).await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[0], hashes[1]]);
    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[2]]);
    Ok(())
}

/// A block with less gas left than a transfer needs still takes a Base transaction that fits it:
/// the walk stops only once no type of transaction can fit.
#[tokio::test]
async fn once_on_a_base_transaction_fills_the_gas_a_transfer_cannot() -> eyre::Result<()> {
    // Below a transfer's 21k gas, above the Base transaction's sender floor (about 17.2k).
    const BASE_TX_GAS: u64 = 21_000 - 1;
    // The block must also hold the gas limit of the driver's L1 info deposit.
    const FILLER_GAS: u64 = 210_000;
    let node = node_config_with_chain_spec(chain_spec_with_upgrade(BaseUpgrade::Everest));
    let (instance, _, _) =
        instance_with(MempoolFlag::On, node, BuilderApiExtensionConfig::default()).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(2, ONE_ETH).await?;
    let system = driver.build_new_block().await?.header.gas_used;
    let driver = driver.with_gas_limit(system + FILLER_GAS + BASE_TX_GAS);
    // Init code that hits `INVALID` burns its whole gas limit and is still included.
    let filler = driver.create_transaction().with_signer(&accounts[0]).with_create();
    let filler = filler.with_input(Bytes::from_static(&[0xfe])).with_gas_limit(FILLER_GAS);
    let mut txs = vec![filler.with_max_priority_fee_per_gas(3 * GWEI).build().await];
    let signer = &accounts[1];
    let tx = TxBase {
        chain_id: driver.provider().get_chain_id().await?,
        nonce_sequence: driver.provider().get_transaction_count(signer.address()).await?,
        max_fee_per_gas: 10 * GWEI,
        max_priority_fee_per_gas: GWEI,
        gas_limit: BASE_TX_GAS,
        calls: vec![vec![Call { to: signer.address(), value: U256::ZERO, data: Bytes::new() }]],
        ..TxBase::default()
    };
    let auth = signer.sign_hash_sync(&tx.sender_signature_hash())?;
    let signed = TxBaseSigned::new(tx, auth.as_bytes().to_vec().into(), Bytes::new());
    txs.push(Recovered::new_unchecked(signed.into(), signer.address()));
    let hashes = submit(&driver, txs.iter().map(|tx| (tx, Vec::new())).collect()).await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), hashes);
    Ok(())
}

/// A transaction waiting on a balance joins the block right after the transfer that meets its
/// condition, ahead of a better-paying transaction it outbids.
#[tokio::test]
async fn once_on_a_backrun_lands_right_after_the_write_it_waits_for() -> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(4, ONE_ETH).await?;
    let target = Address::random();
    let waits = ValidityPredicate::Balance {
        address: target,
        op: ValidityOperator::GreaterThanOrEqual,
        value: U256::from(1),
    };
    let expiry = validity_expiry(driver.provider().get_block_number().await?);
    let backrun = transfer(&driver, &accounts[0], 10, Address::random(), 1).await;
    let before = transfer(&driver, &accounts[1], 5, Address::random(), 1).await;
    let write = transfer(&driver, &accounts[2], 3, target, 1).await;
    let after = transfer(&driver, &accounts[3], 1, Address::random(), 1).await;
    let hashes = submit(
        &driver,
        vec![
            (&backrun, vec![waits, expiry]),
            (&before, Vec::new()),
            (&write, Vec::new()),
            (&after, Vec::new()),
        ],
    )
    .await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[1], hashes[2], hashes[0], hashes[3]]);
    assert!(mempool.audit().expect("the pool runs").is_ok());
    Ok(())
}

/// Two transfers write one balance in one block: each write wakes from the value the one
/// before it left, so the transaction waiting for both joins after the second.
#[tokio::test]
async fn once_on_a_transaction_waiting_on_two_writes_joins_after_the_second() -> eyre::Result<()> {
    let (instance, _, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(4, ONE_ETH).await?;
    let target = Address::random();
    let waits = ValidityPredicate::Balance {
        address: target,
        op: ValidityOperator::GreaterThanOrEqual,
        value: U256::from(2),
    };
    let expiry = validity_expiry(driver.provider().get_block_number().await?);
    let backrun = transfer(&driver, &accounts[0], 10, Address::random(), 1).await;
    let first = transfer(&driver, &accounts[1], 5, target, 1).await;
    let second = transfer(&driver, &accounts[2], 3, target, 1).await;
    let after = transfer(&driver, &accounts[3], 1, Address::random(), 1).await;
    let hashes = submit(
        &driver,
        vec![
            (&backrun, vec![waits, expiry]),
            (&first, Vec::new()),
            (&second, Vec::new()),
            (&after, Vec::new()),
        ],
    )
    .await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[1], hashes[2], hashes[0], hashes[3]]);
    Ok(())
}

/// One transfer writes the sender's nonce and the target's balance: the transaction waiting on
/// both, filed under the first, is woken by that transfer and lands right after it. One whose
/// nonce condition the transfer leaves false is woken too: a false wake, skipped.
#[tokio::test]
async fn once_on_a_transaction_waiting_on_two_keys_one_write_meets_joins_after_it()
-> eyre::Result<()> {
    let (instance, _, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(4, ONE_ETH).await?;
    let writer = accounts[1].address();
    let nonce = driver.provider().get_transaction_count(writer).await?;
    let target = Address::random();
    let expiry = validity_expiry(driver.provider().get_block_number().await?);
    let waits = |nonce: u64| {
        vec![
            ValidityPredicate::Balance {
                address: target,
                op: ValidityOperator::GreaterThanOrEqual,
                value: U256::from(1),
            },
            ValidityPredicate::Nonce {
                address: writer,
                op: ValidityOperator::Equal,
                value: U256::from(nonce),
            },
            expiry.clone(),
        ]
    };
    let backrun = transfer(&driver, &accounts[0], 10, Address::random(), 1).await;
    let write = transfer(&driver, &accounts[1], 5, target, 1).await;
    let after = transfer(&driver, &accounts[2], 1, Address::random(), 1).await;
    let stuck = transfer(&driver, &accounts[3], 9, Address::random(), 1).await;
    let hashes = submit(
        &driver,
        vec![
            (&backrun, waits(nonce + 1)),
            (&write, Vec::new()),
            (&after, Vec::new()),
            (&stuck, waits(nonce + 2)),
        ],
    )
    .await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[1], hashes[0], hashes[2]]);
    Ok(())
}

/// A false wake, a transaction a write wakes and whose conditions fail, is not woken again until it
/// has been Ready: after the block, it is filed under no key, while a transaction that was not
/// woken stays filed.
#[tokio::test]
async fn once_on_a_false_wake_is_not_filed_again() -> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(4, ONE_ETH).await?;
    let (target, other) = (Address::random(), Address::random());
    let balance = |address, value: u64| ValidityPredicate::Balance {
        address,
        op: ValidityOperator::Equal,
        value: U256::from(value),
    };
    let expiry = validity_expiry(driver.provider().get_block_number().await?);
    let false_wake = transfer(&driver, &accounts[0], 10, Address::random(), 1).await;
    let filed = transfer(&driver, &accounts[1], 9, Address::random(), 1).await;
    let to_other = transfer(&driver, &accounts[2], 5, other, 1).await;
    let to_target = transfer(&driver, &accounts[3], 3, target, 1).await;
    let hashes = submit(
        &driver,
        vec![
            (&false_wake, vec![balance(target, 1), balance(other, 0), expiry.clone()]),
            (&filed, vec![balance(other, 5), expiry]),
            (&to_other, Vec::new()),
            (&to_target, Vec::new()),
        ],
    )
    .await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[2], hashes[3]]);
    let id = BlockNumHash::new(block.header.number, block.header.hash);
    assert!(reaches(&mempool, id).await);
    let record = mempool.get(&hashes[0]).expect("the pool keeps it");
    assert_eq!(record.status, Status::Parked);
    let wake_index = mempool.wake_index(Key::Balance(other), id.hash);
    assert_eq!(wake_index.len(), 1, "only the transaction no write woke is filed");
    Ok(())
}

/// A woken transaction whose conditions held but that did not fit the block, here one over the
/// DA limit per transaction, is not reported: after the block, it is still filed under the key
/// it waits on, so a later block's write can wake it again.
#[tokio::test]
async fn once_on_a_woken_transaction_that_did_not_fit_stays_filed() -> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(3, ONE_ETH).await?;
    let receiver = accounts[2].address();
    let funds = driver.provider().get_balance(receiver).await?;
    let funded = ValidityPredicate::Balance {
        address: receiver,
        op: ValidityOperator::GreaterThan,
        value: funds,
    };
    let expiry = validity_expiry(driver.provider().get_block_number().await?);
    let input: Vec<u8> = (0..64).flat_map(|_| B256::random().0).collect();
    let large = driver
        .create_transaction()
        .with_signer(&accounts[0])
        .with_to(Address::random())
        .with_input(input.into())
        .with_max_priority_fee_per_gas(5 * GWEI)
        .build()
        .await;
    let fund = transfer(&driver, &accounts[1], 10, receiver, 1_000).await;
    let spend = transfer(&driver, &accounts[2], 1, Address::random(), 1_000).await;
    let hashes = submit(
        &driver,
        vec![(&large, vec![funded, expiry]), (&fund, Vec::new()), (&spend, Vec::new())],
    )
    .await?;

    instance.builder_config().da_config.set_max_da_size(1_000, 0);
    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[1], hashes[2]]);
    let id = BlockNumHash::new(block.header.number, block.header.hash);
    assert!(reaches(&mempool, id).await);
    assert_eq!(mempool.get(&hashes[0]).expect("the pool keeps it").status, Status::Parked);
    assert_eq!(mempool.wake_index(Key::Balance(receiver), id.hash).len(), 1, "still filed");
    Ok(())
}

/// A Ready transaction whose condition a better-paying transaction of the same block falsifies
/// is skipped, unreported: the pool parks it from the next block, as its condition fails there.
#[tokio::test]
async fn once_on_a_ready_transaction_an_earlier_write_falsifies_is_skipped() -> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(2, ONE_ETH).await?;
    let writer = accounts[1].address();
    let nonce = driver.provider().get_transaction_count(writer).await?;
    let waits = ValidityPredicate::Nonce {
        address: writer,
        op: ValidityOperator::Equal,
        value: U256::from(nonce),
    };
    let expiry = validity_expiry(driver.provider().get_block_number().await?);
    let falsified = transfer(&driver, &accounts[0], 1, Address::random(), 1).await;
    let write = transfer(&driver, &accounts[1], 5, Address::random(), 1).await;
    let hashes =
        submit(&driver, vec![(&falsified, vec![waits, expiry]), (&write, Vec::new())]).await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[1]]);
    let id = BlockNumHash::new(block.header.number, block.header.hash);
    assert!(reaches(&mempool, id).await);
    let record = mempool.get(&hashes[0]).expect("the pool keeps it");
    assert_eq!(record.status, Status::Parked, "its condition fails from this block on");
    Ok(())
}

/// A transaction the builder's resource limits excluded for good, here one in the rejection cache,
/// is skipped in the block and rejected, so it leaves the pool, so it does not stay Ready for ever.
#[tokio::test]
async fn once_on_a_transaction_no_block_can_include_leaves_the_pool() -> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let signer = &driver.fund_accounts(1, ONE_ETH).await?[0];
    let tx = transfer(&driver, signer, 1, Address::random(), 1).await;
    instance.builder_config().rejection_cache.mark_rejected(&[tx.tx_hash()]);
    let hashes = submit(&driver, vec![(&tx, Vec::new())]).await?;

    let block = driver.build_new_block().await?;
    assert!(included(&block, &hashes).is_empty());
    let gone = async {
        while mempool.get(&hashes[0]).is_some() {
            tokio::time::sleep(POLL).await;
        }
    };
    assert!(tokio::time::timeout(DEADLINE, gone).await.is_ok(), "the pool still holds it");
    Ok(())
}

/// A transaction over the DA limit per transaction is skipped and stays pooled: the limit is
/// set at run time, and once it is raised the transaction joins the next block.
#[tokio::test]
async fn once_on_a_transaction_over_the_da_limit_waits_for_it_to_rise() -> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let signer = &driver.fund_accounts(1, ONE_ETH).await?[0];
    let tx = transfer(&driver, signer, 1, Address::random(), 1).await;
    let hashes = submit(&driver, vec![(&tx, Vec::new())]).await?;

    let da = &instance.builder_config().da_config;
    da.set_max_da_size(1, 0);
    let block = driver.build_new_block().await?;
    assert!(included(&block, &hashes).is_empty());
    let id = BlockNumHash::new(block.header.number, block.header.hash);
    assert!(reaches(&mempool, id).await);
    assert!(mempool.get(&hashes[0]).is_some(), "the pool keeps it");

    da.set_max_da_size(0, 0);
    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), hashes);
    Ok(())
}

/// A transaction that reserves more gas than one payload's gas limit is skipped and stays
/// pooled: the limit comes with each payload, and the next one with block room includes it.
#[tokio::test]
async fn once_on_a_transaction_over_a_payload_gas_limit_waits_for_room() -> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let signer = &driver.fund_accounts(1, ONE_ETH).await?[0];
    let tx = driver
        .create_transaction()
        .with_signer(signer)
        .with_to(Address::random())
        .with_gas_limit(1_500_000)
        .build()
        .await;
    let hashes = submit(&driver, vec![(&tx, Vec::new())]).await?;

    let small = instance.driver().await?.with_gas_limit(1_000_000);
    let block = small.build_new_block().await?;
    assert!(included(&block, &hashes).is_empty());
    let id = BlockNumHash::new(block.header.number, block.header.hash);
    assert!(reaches(&mempool, id).await);
    assert!(mempool.get(&hashes[0]).is_some(), "the pool keeps it");

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), hashes);
    Ok(())
}

/// A transaction whose nonce a deposit of the same block used fails, with the rest of its lane
/// skipped in that block; the next one of its lane joins the next block. The build's report
/// removes it at the build's parent, before the node imports the block that consumed its
/// nonce.
#[tokio::test]
async fn once_on_a_transaction_the_evm_refuses_leaves_the_pool() -> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let signer = &driver.fund_accounts(1, ONE_ETH).await?[0];
    let nonce = driver.provider().get_transaction_count(signer.address()).await?;
    let used = driver.create_transaction().with_signer(signer).with_nonce(nonce).build().await;
    let next = driver.create_transaction().with_signer(signer).with_nonce(nonce + 1).build().await;
    let hashes = submit(&driver, vec![(&used, Vec::new()), (&next, Vec::new())]).await?;

    let deposit = TxDeposit {
        source_hash: B256::random(),
        from: signer.address(),
        to: TxKind::Call(Address::random()),
        mint: 0,
        value: U256::ZERO,
        gas_limit: 100_000,
        is_system_transaction: false,
        input: Bytes::new(),
    };
    let deposit =
        sign_base_tx(&PrivateKeySigner::random(), BaseTypedTransaction::Deposit(deposit))?;
    // Seen gone while the node's head is still the parent: the block is not imported yet, so
    // only the build's report can have removed it.
    let parent = driver.provider().get_block_number().await?;
    let (pool, provider, refused) = (mempool.clone(), driver.provider().clone(), hashes[0]);
    let removal = tokio::spawn(async move {
        while pool.get(&refused).is_some() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        provider.get_block_number().await
    });
    let block = driver.build_new_block_with_txs(vec![deposit.encoded_2718().into()]).await?;
    assert!(included(&block, &hashes).is_empty(), "the deposit used the nonce");
    assert_eq!(removal.await??, parent, "removed by the build's report, before the import");

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[1]]);
    assert!(mempool.get(&hashes[0]).is_none(), "the pool dropped the transaction");
    Ok(())
}

/// Once on, the node's own pool is closed, so the pending reads come from the mempool. The
/// pending nonce counts the pooled transactions that follow the account's nonce without a gap,
/// not one after the gap nor a nonce-free one; a pooled transaction reads by hash, pending, and
/// its status is known. The other tags, and mined transactions, read the chain.
#[tokio::test]
async fn once_on_the_pending_reads_come_from_the_mempool() -> eyre::Result<()> {
    let node = node_config_with_chain_spec(chain_spec_with_upgrade(BaseUpgrade::Everest));
    let (instance, _, _) =
        instance_with(MempoolFlag::On, node, BuilderApiExtensionConfig::default()).await?;
    let driver = instance.driver().await?;
    let provider = driver.provider();
    let signer = &driver.fund_accounts(1, ONE_ETH).await?[0];
    let address = signer.address();
    let nonce = provider.get_transaction_count(address).latest().await?;
    let mut txs = Vec::new();
    for n in [nonce, nonce + 1, nonce + 3] {
        txs.push(driver.create_transaction().with_signer(signer).with_nonce(n).build().await);
    }
    let head_ms = driver.latest().await?.header.timestamp * 1_000;
    let chain_id = provider.get_chain_id().await?;
    txs.push(base_tx(signer, chain_id, TxBaseConstants::NONCE_KEY_MAX, 0, head_ms + 10_000)?);
    let hashes = submit(&driver, txs.iter().map(|tx| (tx, Vec::new())).collect()).await?;

    assert_eq!(provider.get_transaction_count(address).pending().await?, nonce + 2);
    assert_eq!(provider.get_transaction_count(address).latest().await?, nonce);
    for hash in &hashes {
        let tx = provider.get_transaction_by_hash(*hash).await?.expect("the mempool holds it");
        assert_eq!(tx.block_number, None, "pending");
    }
    let status: Value = provider.raw_request("base_transactionStatus".into(), (hashes[3],)).await?;
    assert_eq!(status["status"], "Known");
    let status: Value =
        provider.raw_request("base_transactionStatus".into(), (B256::ZERO,)).await?;
    assert_eq!(status["status"], "Unknown");

    driver.build_new_block().await?;
    assert_eq!(provider.get_transaction_count(address).latest().await?, nonce + 2);
    assert_eq!(provider.get_transaction_count(address).pending().await?, nonce + 2);
    let mined = provider.get_transaction_by_hash(hashes[0]).await?.expect("mined");
    assert!(mined.block_number.is_some(), "a mined transaction reads from its block");
    Ok(())
}

/// Two nonce channels of one sender share its balance and fill blocks side by side: a gap on
/// one leaves the other in, and once filled, both join the same block. The channel nonce reads
/// from state through the three-argument `eth_getTransactionCount`, and channel transactions do
/// not count toward the pending account nonce.
#[tokio::test]
async fn once_on_nonce_channels_of_one_sender_fill_blocks_independently() -> eyre::Result<()> {
    const A: u64 = 1;
    const B: u64 = 2;
    let node = node_config_with_chain_spec(chain_spec_with_upgrade(BaseUpgrade::Everest));
    let (instance, _, _) =
        instance_with(MempoolFlag::On, node, BuilderApiExtensionConfig::default()).await?;
    let driver = instance.driver().await?;
    let provider = driver.provider();
    let chain_id = provider.get_chain_id().await?;
    let signer = &driver.fund_accounts(1, ONE_ETH).await?[0];
    let address = signer.address();
    let nonce = provider.get_transaction_count(address).latest().await?;
    let channel_nonce = |key: u64| async move {
        let count: U256 = provider
            .raw_request("eth_getTransactionCount".into(), (address, "latest", U256::from(key)))
            .await?;
        eyre::Ok(count)
    };

    let txs = [
        base_tx(signer, chain_id, U256::from(A), 0, 0)?,
        base_tx(signer, chain_id, U256::from(A), 1, 0)?,
    ];
    let gapped = base_tx(signer, chain_id, U256::from(B), 1, 0)?;
    let first = submit(&driver, vec![(&txs[0], Vec::new()), (&txs[1], Vec::new())]).await?;
    let gapped = submit(&driver, vec![(&gapped, Vec::new())]).await?[0];
    assert_eq!(provider.get_transaction_count(address).pending().await?, nonce);

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &[first[0], first[1], gapped]), first, "the gap holds only B");
    assert_eq!(channel_nonce(A).await?, U256::from(2));
    assert_eq!(channel_nonce(B).await?, U256::ZERO);
    assert_eq!(provider.get_transaction_count(address).latest().await?, nonce);

    let fill = base_tx(signer, chain_id, U256::from(B), 0, 0)?;
    let next = base_tx(signer, chain_id, U256::from(A), 2, 0)?;
    let both = submit(&driver, vec![(&fill, Vec::new()), (&next, Vec::new())]).await?;
    let block = driver.build_new_block().await?;
    let order = included(&block, &[both[0], gapped, both[1]]);
    assert_eq!(order.len(), 3, "both channels join one block: {order:?}");
    let position = |hash| order.iter().position(|other| *other == hash);
    assert!(position(both[0]) < position(gapped), "a channel joins in nonce order");
    assert_eq!(channel_nonce(A).await?, U256::from(3));
    assert_eq!(channel_nonce(B).await?, U256::from(2));
    assert_eq!(provider.get_transaction_count(address).latest().await?, nonce);
    Ok(())
}
