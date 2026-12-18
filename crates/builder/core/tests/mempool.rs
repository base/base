//! The new mempool on a running node. Once on, its head follows the node, each block it converts
//! agrees with the node's state, it answers v2 inserts according to its role,
//! the node's own pool refuses every transaction, and the blocks are built from it.

use core::{num::NonZeroUsize, time::Duration};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use alloy_consensus::{TxEip7702, transaction::Recovered};
use alloy_eips::{BlockNumHash, eip2718::Encodable2718, eip7702::Authorization};
use alloy_primitives::{Address, B256, Bytes, TxHash, TxKind, U256};
use alloy_provider::Provider;
use alloy_rpc_types_eth::Block;
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::{
    BuilderConfig, MempoolFlag, ReplicaApiExtension, ReplicaApiExtensionArgs,
    ReplicaApiExtensionConfig,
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
use base_mempool::{BudgetLimits, Key, Status};
use base_mempool_actor::{ChainSource, Mempool, MempoolConfig, MempoolMode};
use base_mempool_check::{Head, ValiditySignatureMode};
use base_mempool_reth::RethChain;
use base_mempool_rpc::{
    InsertResponse, MempoolPage, ReplicaTx, SubmitError, TransactionValidity, ValidityOperator,
    ValidityPredicate, WireVerdict,
};
use base_node_runner::{BaseNodeExtension, NodeHooks};
use base_txpool_rpc::{TxPoolRpcConfig, TxPoolRpcExtension};
use reth_node_builder::NodeConfig;
use serde_json::{Value, json};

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
    instance_with(flag, default_node_config(), ReplicaApiExtensionConfig::default()).await
}

/// [`instance`] on `node` with the replica RPC configured as `rpc`.
async fn instance_with(
    flag: MempoolFlag,
    node: NodeConfig<BaseChainSpec>,
    rpc: ReplicaApiExtensionConfig,
) -> eyre::Result<(LocalInstance, Mempool, Arc<dyn ChainSource>)> {
    instance_from(BuilderConfig::for_tests().with_mempool_flag(flag), node, rpc).await
}

/// [`instance_with`] from the builder configuration `config`.
async fn instance_from(
    config: BuilderConfig,
    node: NodeConfig<BaseChainSpec>,
    rpc: ReplicaApiExtensionConfig,
) -> eyre::Result<(LocalInstance, Mempool, Arc<dyn ChainSource>)> {
    let probe = ChainProbe::default();
    let reads = TxPoolRpcConfig { mempool: Arc::clone(&config.mempool), ..Default::default() };
    let rpc = ReplicaApiExtensionArgs::from(rpc)
        .with_mempool(Arc::clone(&config.mempool))
        .with_leader(Arc::new(AtomicBool::new(true)));
    let instance = LocalInstanceBuilder::new(config)
        .with_node_config(node)
        .with_extension(Box::new(probe.clone()))
        .install_ext::<ReplicaApiExtension>(rpc)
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
fn wire(tx: &Recovered<BaseTxEnvelope>, validity: Vec<ValidityPredicate>) -> (TxHash, ReplicaTx) {
    let validated = ReplicaTx {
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
) -> (TxHash, ReplicaTx) {
    let tx = driver.create_transaction().with_signer(signer).with_chain_id(chain_id).build().await;
    wire(&tx, Vec::new())
}

/// A transfer of `value` wei to `to` from `signer`, with a max priority fee of
/// `max_priority_fee_per_gas_gwei` gwei per gas.
async fn transfer(
    driver: &ChainDriver<Ipc>,
    signer: &PrivateKeySigner,
    max_priority_fee_per_gas_gwei: u128,
    to: Address,
    value: u128,
) -> Recovered<BaseTxEnvelope> {
    let tx = driver.create_transaction().with_signer(signer).with_to(to).with_value(value);
    tx.with_max_priority_fee_per_gas(max_priority_fee_per_gas_gwei * GWEI).build().await
}

/// A Base transaction from `signer` on chain `chain_id`, at position `nonce_sequence` of nonce
/// key `nonce_key`, valid until `valid_before` ms (zero for no bound), with a max priority fee of
/// one gwei per gas.
fn base_tx(
    signer: &PrivateKeySigner,
    chain_id: u64,
    nonce_key: U256,
    nonce_sequence: u64,
    valid_before: u64,
) -> eyre::Result<Recovered<BaseTxEnvelope>> {
    base_tx_tipping(signer, chain_id, nonce_key, nonce_sequence, valid_before, 1)
}

/// [`base_tx`] with a max priority fee of `max_priority_fee_per_gas_gwei` gwei per gas.
fn base_tx_tipping(
    signer: &PrivateKeySigner,
    chain_id: u64,
    nonce_key: U256,
    nonce_sequence: u64,
    valid_before: u64,
    max_priority_fee_per_gas_gwei: u128,
) -> eyre::Result<Recovered<BaseTxEnvelope>> {
    let tx = TxBase {
        chain_id,
        nonce_key,
        nonce_sequence,
        valid_before,
        max_fee_per_gas: 10 * GWEI,
        max_priority_fee_per_gas: max_priority_fee_per_gas_gwei * GWEI,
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

/// Waits for the mempool to see the latest block, including any funding deposits.
async fn wait_for_head(driver: &ChainDriver<Ipc>) -> eyre::Result<()> {
    let provider = driver.provider();
    let latest = provider.get_block_number().await?;
    let caught_up = async {
        loop {
            let page: Result<MempoolPage, _> =
                provider.raw_request("base_mempoolPage".into(), (None::<TxHash>,)).await;
            if page.is_ok_and(|page| page.head >= latest) {
                return;
            }
            tokio::time::sleep(POLL).await;
        }
    };
    tokio::time::timeout(DEADLINE, caught_up)
        .await
        .map_err(|_| eyre::eyre!("the mempool never reached block {latest}"))
}

/// Inserts `txs` as one batch and returns the leader's verdict on each.
async fn insert(driver: &ChainDriver<Ipc>, txs: Vec<ReplicaTx>) -> eyre::Result<Vec<WireVerdict>> {
    wait_for_head(driver).await?;
    let provider = driver.provider();
    let response: InsertResponse =
        provider.raw_request("base_insertValidatedTransactionsV2".into(), (txs, false)).await?;
    let InsertResponse::Leader(verdicts) = response else {
        eyre::bail!("expected verdicts from the leader");
    };
    Ok(verdicts)
}

/// The error of a refusal.
fn refusal(verdict: &WireVerdict) -> &SubmitError {
    match verdict {
        WireVerdict::Refused { error } => error,
        WireVerdict::Held | WireVerdict::Failed { .. } => panic!("a refusal, not {verdict:?}"),
    }
}

/// The `data.reason` of a refusal.
fn reason(verdict: &WireVerdict) -> &str {
    let data = refusal(verdict).data.as_ref().expect("a refusal carries data");
    data["reason"].as_str().expect("a reason")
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
        instance_with(MempoolFlag::On, node, ReplicaApiExtensionConfig::default()).await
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
    assert_eq!(reason(&verdicts[1]), "invalidChainId", "a refusal gives its reason: {verdicts:?}");
    assert_eq!(refusal(&verdicts[1]).code, SubmitError::INVALID_INPUT);

    let local = driver.provider().send_raw_transaction(&tx.raw).await;
    let error = local.expect_err("the node's own pool is closed").to_string();
    assert!(error.contains("transaction pool is closed"), "{error}");
    Ok(())
}

/// A replica processes the entire batch but only returns verdicts once promoted.
#[tokio::test]
async fn v2_counts_until_promoted_then_answers_in_order_as_leader() -> eyre::Result<()> {
    let leader = Arc::new(AtomicBool::new(false));
    let config = BuilderConfig::for_tests().with_mempool_flag(MempoolFlag::On);
    let rpc = ReplicaApiExtensionConfig::default()
        .with_validity_signature_mode(ValiditySignatureMode::Required);
    let rpc = ReplicaApiExtensionArgs::from(rpc)
        .with_mempool(Arc::clone(&config.mempool))
        .with_leader(Arc::clone(&leader));
    let instance =
        LocalInstanceBuilder::new(config).install_ext::<ReplicaApiExtension>(rpc).build().await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(2, ONE_ETH).await?;
    let chain_id = driver.provider().get_chain_id().await?;
    let (hash, held) = validated(&driver, &accounts[0], chain_id).await;
    let (_, foreign) = validated(&driver, &accounts[0], chain_id + 1).await;
    let broke = transfer(&driver, &PrivateKeySigner::random(), 1, Address::random(), 1).await;
    let unsigned = transfer(&driver, &accounts[1], 1, Address::random(), 1).await;
    let waits = ValidityPredicate::Balance {
        address: accounts[1].address(),
        op: ValidityOperator::GreaterThanOrEqual,
        value: U256::ZERO,
    };
    let batch = vec![foreign, wire(&unsigned, vec![waits]).1, wire(&broke, Vec::new()).1, held];
    let v2 = |txs: Vec<ReplicaTx>| async {
        driver
            .provider()
            .raw_request::<_, InsertResponse>(
                "base_insertValidatedTransactionsV2".into(),
                (txs, false),
            )
            .await
    };

    wait_for_head(&driver).await?;
    assert_eq!(v2(Vec::new()).await?, InsertResponse::Follower(0));
    assert_eq!(v2(batch.clone()).await?, InsertResponse::Follower(batch.len()));
    let Some(MempoolMode::On(pool)) = instance.builder_config().mempool.get() else {
        panic!("the payload service starts the mempool");
    };
    assert!(pool.get(&hash).is_some(), "the replica holds the last transaction");

    leader.store(true, Ordering::Relaxed);
    assert_eq!(v2(Vec::new()).await?, InsertResponse::Leader(Vec::new()));
    let InsertResponse::Leader(verdicts) = v2(batch).await? else {
        panic!("expected verdicts after promotion");
    };
    let [foreign, unsigned, broke, held] = &verdicts[..] else {
        panic!("one verdict per transaction: {verdicts:?}");
    };
    assert_eq!(held, &WireVerdict::Held);
    assert_eq!(reason(foreign), "invalidChainId");
    // The account that cannot pay, its balance and the cost, as facts.
    let broke = refusal(broke);
    assert_eq!(broke.code, SubmitError::REJECTED);
    assert!(broke.message.starts_with("insufficient funds for gas * price + value"), "{broke:?}");
    let data = broke.data.as_ref().expect("data");
    assert_eq!(
        (data["reason"].as_str(), data["balance"].as_str()),
        (Some("insufficientFunds"), Some("0x0"))
    );
    // The replica RPC's own signature policy answers as with the mempool off: the label as data.
    let unsigned = refusal(unsigned);
    assert_eq!(unsigned.code, SubmitError::INVALID_PARAMS);
    assert_eq!(unsigned.message, "validity predicates require a sender signature");
    assert_eq!(unsigned.data, Some(Value::from("missing")));
    Ok(())
}

/// A refusal carries the fact that decided it, as the sender sees it: the same bytes with other
/// predicates, a nonce channel at its account limit, a replacement below its fee floor, and a full
/// pool with a lower bound on the coinbase payment per gas, all from a pool with small limits on the node's
/// chain. Sending the same bytes and predicates again is held, whatever the pool holds.
#[tokio::test]
async fn a_refusal_carries_its_facts() -> eyre::Result<()> {
    let (instance, _, chain) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(3, ONE_ETH).await?;
    let chain_id = driver.provider().get_chain_id().await?;
    let mut config = MempoolConfig::new(chain_id);
    config.pool.max_account_txs = NonZeroUsize::new(2).unwrap();
    config.pool.regular = BudgetLimits { max_count: 3, max_bytes: 1 << 20 };
    config.workers = NonZeroUsize::MIN;
    let (pool, threads) = Mempool::start(config, chain)?;
    let mut next = Vec::new();
    for account in &accounts {
        next.push(driver.provider().get_transaction_count(account.address()).await?);
    }
    // The `nonce`th transaction after what the chain holds of `signer`'s.
    let tx = |signer: &PrivateKeySigner, nonce: u64, max_priority_fee_per_gas: u128| {
        let first = accounts.iter().position(|account| account == signer).map(|n| next[n]);
        driver
            .create_transaction()
            .with_signer(signer)
            .with_nonce(first.expect("a funded account") + nonce)
            .with_max_fee_per_gas(100 * GWEI)
            .with_max_priority_fee_per_gas(max_priority_fee_per_gas)
            .build()
    };
    let submit = |txs: Vec<&ReplicaTx>| {
        let pool = pool.clone();
        let txs: Vec<_> = txs.into_iter().map(ReplicaTx::submission).collect();
        async move { pool.submit(txs).await.iter().map(WireVerdict::from).collect::<Vec<_>>() }
    };
    let data = |verdict: &WireVerdict| refusal(verdict).data.clone().expect("data");
    let (alice, bob, carol) = (&accounts[0], &accounts[1], &accounts[2]);

    let (_, a0) = wire(&tx(alice, 0, 2 * GWEI).await, Vec::new());
    let (_, a1) = wire(&tx(alice, 1, 2 * GWEI).await, Vec::new());
    assert_eq!(submit(vec![&a0, &a1]).await, [WireVerdict::Held, WireVerdict::Held]);

    // The same bytes and predicates again are held; with other predicates they are refused,
    // in words a wallet does not take for success.
    let expiry = validity_expiry(driver.provider().get_block_number().await?);
    let (_, other) = wire(&tx(alice, 0, 2 * GWEI).await, vec![expiry]);
    let verdicts = submit(vec![&a0, &other]).await;
    assert_eq!(verdicts[0], WireVerdict::Held);
    assert_eq!(data(&verdicts[1]), json!({ "reason": "heldWithOtherPredicates" }));
    assert!(!refusal(&verdicts[1]).message.contains("already known"), "{verdicts:?}");

    // A replacement names the least max fee and max priority fee that would replace, and the account at its limit is named.
    let (_, same) = wire(&tx(alice, 1, 2 * GWEI + 1).await, Vec::new());
    let (_, gapped) = wire(&tx(alice, 5, 2 * GWEI).await, Vec::new());
    let verdicts = submit(vec![&same, &gapped]).await;
    let replacement = refusal(&verdicts[0]);
    assert_eq!(replacement.code, SubmitError::INVALID_INPUT);
    assert!(replacement.message.starts_with("replacement transaction underpriced"));
    assert_eq!(data(&verdicts[0])["reason"], "replacementUnderpriced");
    assert_eq!(
        data(&verdicts[1]),
        json!({ "reason": "accountLimitReached", "account": alice.address(), "limit": "0x2" })
    );

    // The pool is full: one below the bound is refused, with the bound.
    let (_, b0) = wire(&tx(bob, 0, 2 * GWEI).await, Vec::new());
    assert_eq!(submit(vec![&b0]).await, [WireVerdict::Held]);
    let (_, cheap) = wire(&tx(carol, 0, 2 * GWEI).await, Vec::new());
    let verdicts = submit(vec![&cheap]).await;
    let full = refusal(&verdicts[0]);
    assert_eq!(full.code, SubmitError::REJECTED);
    assert!(full.message.starts_with("txpool is full"), "{full:?}");
    let bound = 2 * GWEI + 1;
    assert_eq!(
        data(&verdicts[0]),
        json!({ "reason": "poolFull", "minEffectiveTipPerGas": format!("{bound:#x}") })
    );
    // Here one eviction makes room, so the bound admits.
    let (_, outbids) = wire(&tx(carol, 0, bound).await, Vec::new());
    assert_eq!(submit(vec![&outbids]).await, [WireVerdict::Held]);

    pool.stop();
    threads.join().expect("no mempool thread panicked");
    Ok(())
}

/// Once on, the mempool applies the node's admission policy: the most gas one transaction may
/// reserve, the smallest max priority fee, and the largest transaction.
#[tokio::test]
async fn once_on_the_mempool_applies_the_node_txpool_policy() -> eyre::Result<()> {
    let mut node = default_node_config();
    node.txpool.max_tx_gas_limit = Some(100_000);
    node.txpool.minimum_priority_fee = Some(GWEI);
    node.txpool.max_tx_input_bytes = 1_000;
    let rpc = ReplicaApiExtensionConfig::default();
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
    let reasons = ["gasAboveTransactionCap", "priorityFeeBelowMinimum", "oversized"];
    for (verdict, expected) in verdicts[1..].iter().zip(reasons) {
        assert_eq!(reason(verdict), expected, "{verdict:?}");
    }
    // The node's minimum, exact, under the phrase wallets read as underpriced.
    let cheap = refusal(&verdicts[2]);
    assert!(cheap.message.starts_with("transaction underpriced"), "{cheap:?}");
    let minimum = &cheap.data.as_ref().expect("data")["minPriorityFeePerGas"];
    assert_eq!(minimum.as_str(), Some(format!("{GWEI:#x}").as_str()));
    Ok(())
}

/// Once on, the mempool takes the node's replacement price bump: a replacement clearing the default
/// 10 % but not the operator's 50 % is refused with the operator's floors, which then replace.
#[tokio::test]
async fn once_on_the_mempool_applies_the_node_replacement_price_bump() -> eyre::Result<()> {
    let mut node = default_node_config();
    node.txpool.price_bump = 50;
    let rpc = ReplicaApiExtensionConfig::default();
    let (instance, _, _) = instance_with(MempoolFlag::On, node, rpc).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(1, ONE_ETH).await?;
    let nonce = driver.provider().get_transaction_count(accounts[0].address()).await?;
    let tx = |max_fee_per_gas: u128, max_priority_fee_per_gas: u128| {
        driver
            .create_transaction()
            .with_signer(&accounts[0])
            .with_nonce(nonce)
            .with_max_fee_per_gas(max_fee_per_gas)
            .with_max_priority_fee_per_gas(max_priority_fee_per_gas)
            .build()
    };
    let pooled = wire(&tx(100 * GWEI, 2 * GWEI).await, Vec::new()).1;
    assert_eq!(insert(&driver, vec![pooled]).await?, [WireVerdict::Held]);

    let (min_max_fee_per_gas, min_max_priority_fee_per_gas) = (150 * GWEI, 3 * GWEI);
    let by_default = wire(&tx(120 * GWEI, 12 * GWEI / 5).await, Vec::new()).1;
    let verdicts = insert(&driver, vec![by_default]).await?;
    assert_eq!(
        refusal(&verdicts[0]).data,
        Some(json!({
            "reason": "replacementUnderpriced",
            "minMaxFeePerGas": format!("{min_max_fee_per_gas:#x}"),
            "minMaxPriorityFeePerGas": format!("{min_max_priority_fee_per_gas:#x}"),
        })),
        "{verdicts:?}"
    );

    let bumped = wire(&tx(min_max_fee_per_gas, min_max_priority_fee_per_gas).await, Vec::new()).1;
    assert_eq!(insert(&driver, vec![bumped]).await?, [WireVerdict::Held]);
    Ok(())
}

#[tokio::test]
async fn once_on_blocks_take_the_best_paying_first() -> eyre::Result<()> {
    let (instance, _, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(3, ONE_ETH).await?;
    let mut txs = Vec::new();
    for (signer, max_priority_fee_per_gas_gwei) in accounts.iter().zip([1, 3, 2]) {
        txs.push(
            transfer(&driver, signer, max_priority_fee_per_gas_gwei, Address::random(), 1).await,
        );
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
    for (signer, max_priority_fee_per_gas_gwei) in accounts.iter().zip([3, 2, 1]) {
        let tx = driver.create_transaction().with_signer(signer).with_gas_limit(RESERVED);
        let tx = tx
            .with_to(Address::random())
            .with_max_priority_fee_per_gas(max_priority_fee_per_gas_gwei * GWEI);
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
        instance_with(MempoolFlag::On, node, ReplicaApiExtensionConfig::default()).await?;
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

/// A lane whose first transaction waits on a balance brings the transactions behind it that were
/// Parked only because of it: once the transfer meets the condition, the lane joins the block
/// after it in nonce order, ahead of a lower-paying transaction. Each still passes its own
/// checks: the third, whose condition the transfer falsified, is left out, and the fourth with it.
#[tokio::test]
async fn once_on_a_woken_lane_brings_its_successors_in_nonce_order() -> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(3, ONE_ETH).await?;
    let (sender, target) = (&accounts[0], Address::random());
    let balance = |op, value: u64| ValidityPredicate::Balance {
        address: target,
        op,
        value: U256::from(value),
    };
    let expiry = validity_expiry(driver.provider().get_block_number().await?);
    let nonce = driver.provider().get_transaction_count(sender.address()).await?;
    let lane = |offset: u64, fee: u128| {
        driver
            .create_transaction()
            .with_signer(sender)
            .with_nonce(nonce + offset)
            .with_to(Address::random())
            .with_max_priority_fee_per_gas(fee * GWEI)
            .build()
    };
    let (head, next) = (lane(0, 10).await, lane(1, 9).await);
    let (falsified, after) = (lane(2, 8).await, lane(3, 7).await);
    let write = transfer(&driver, &accounts[1], 5, target, 1).await;
    let low = transfer(&driver, &accounts[2], 1, Address::random(), 1).await;
    let hashes = submit(
        &driver,
        vec![
            (&head, vec![balance(ValidityOperator::GreaterThanOrEqual, 1), expiry.clone()]),
            (&next, Vec::new()),
            (&falsified, vec![balance(ValidityOperator::Equal, 0), expiry]),
            (&after, Vec::new()),
            (&write, Vec::new()),
            (&low, Vec::new()),
        ],
    )
    .await?;
    assert_eq!(mempool.get(&hashes[1]).expect("pooled").status, Status::Parked);

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[4], hashes[0], hashes[1], hashes[5]]);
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
/// nonce condition remains false wakes too, then waits on that condition.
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

/// Two transactions each wait on two balances, met by two transfers of one block. The first
/// transfer wakes one of them, whose other condition still fails, so it is evaluated and reparked;
/// the second brings it back and wakes the other. Each is executed once, after the second
/// transfer, best-paying first.
#[tokio::test]
async fn once_on_transactions_waiting_on_two_writes_of_a_block_join_after_the_last()
-> eyre::Result<()> {
    let (instance, _, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(4, ONE_ETH).await?;
    let (a, b) = (Address::random(), Address::random());
    let funded = |address| ValidityPredicate::Balance {
        address,
        op: ValidityOperator::GreaterThanOrEqual,
        value: U256::from(1),
    };
    let expiry = validity_expiry(driver.provider().get_block_number().await?);
    let a_first = transfer(&driver, &accounts[0], 10, Address::random(), 1).await;
    let b_first = transfer(&driver, &accounts[1], 9, Address::random(), 1).await;
    let to_a = transfer(&driver, &accounts[2], 5, a, 1).await;
    let to_b = transfer(&driver, &accounts[3], 3, b, 1).await;
    let hashes = submit(
        &driver,
        vec![
            (&a_first, vec![funded(a), funded(b), expiry.clone()]),
            (&b_first, vec![funded(b), funded(a), expiry]),
            (&to_a, Vec::new()),
            (&to_b, Vec::new()),
        ],
    )
    .await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[2], hashes[3], hashes[0], hashes[1]]);
    Ok(())
}

/// One write wakes two transactions on the same balance, and the better-paying one falsifies it:
/// the other is evaluated and reparked, not executed, in that block, and the pool keeps it Parked.
/// A write of a later block that makes its condition true again wakes it into that block.
#[tokio::test]
async fn once_on_a_woken_condition_the_first_of_two_falsifies_holds_the_second_until_restored()
-> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(4, ONE_ETH).await?;
    let target = &accounts[2];
    let funds = driver.provider().get_balance(target.address()).await?;
    let credited = ValidityPredicate::Balance {
        address: target.address(),
        op: ValidityOperator::GreaterThanOrEqual,
        value: funds + U256::from(1),
    };
    let expiry = validity_expiry(driver.provider().get_block_number().await?);
    // The target spends value and gas, falling back below its credited balance.
    let first = transfer(&driver, target, 10, Address::random(), 1).await;
    let second = transfer(&driver, &accounts[1], 9, Address::random(), 1).await;
    let credit = transfer(&driver, &accounts[3], 5, target.address(), 1).await;
    let hashes = submit(
        &driver,
        vec![
            (&first, vec![credited.clone(), expiry.clone()]),
            (&second, vec![credited, expiry]),
            (&credit, Vec::new()),
        ],
    )
    .await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[2], hashes[0]]);
    let id = BlockNumHash::new(block.header.number, block.header.hash);
    assert!(reaches(&mempool, id).await);
    assert_eq!(mempool.get(&hashes[1]).expect("the pool keeps it").status, Status::Parked);

    let restore = transfer(&driver, &accounts[3], 5, target.address(), ONE_ETH / 10).await;
    let restore = submit(&driver, vec![(&restore, Vec::new())]).await?;
    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &[restore[0], hashes[1]]), [restore[0], hashes[1]]);
    Ok(())
}

/// A Ready transaction whose condition a better-paying write falsifies is reparked, and its
/// sender's next nonce waits behind it. A later write of the same block restores the condition,
/// so the lane resumes in that block right after it, in nonce order, each executed once.
#[tokio::test]
async fn once_on_a_lane_whose_first_condition_a_block_falsifies_then_restores_resumes_after_it()
-> eyre::Result<()> {
    let (instance, _, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(3, ONE_ETH).await?;
    let (sender, target) = (&accounts[1], &accounts[2]);
    let funds = driver.provider().get_balance(target.address()).await?;
    let at_most = ValidityPredicate::Balance {
        address: target.address(),
        op: ValidityOperator::LessThanOrEqual,
        value: funds,
    };
    let expiry = validity_expiry(driver.provider().get_block_number().await?);
    let nonce = driver.provider().get_transaction_count(sender.address()).await?;
    let lane = |nonce| {
        driver
            .create_transaction()
            .with_signer(sender)
            .with_nonce(nonce)
            .with_to(Address::random())
            .with_max_priority_fee_per_gas(5 * GWEI)
            .build()
    };
    let (head, next) = (lane(nonce).await, lane(nonce + 1).await);
    let falsify = transfer(&driver, &accounts[0], 10, target.address(), 1).await;
    // The target spends value and gas, falling back below what it held when the lane was sent.
    let restore = transfer(&driver, target, 3, Address::random(), 1).await;
    let hashes = submit(
        &driver,
        vec![
            (&head, vec![at_most, expiry]),
            (&next, Vec::new()),
            (&falsify, Vec::new()),
            (&restore, Vec::new()),
        ],
    )
    .await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[2], hashes[3], hashes[0], hashes[1]]);
    Ok(())
}

/// With a zero predicate evaluation budget, the first state predicate evaluated spends it, so a
/// later transaction with a state predicate is deferred to the next block, whose budget starts
/// fresh. Transactions without predicates, whose writes nothing waits on, and one whose only
/// predicate is on the block number still join the block.
#[tokio::test]
async fn once_on_a_spent_evaluation_budget_defers_only_state_predicates() -> eyre::Result<()> {
    let config = BuilderConfig::for_tests()
        .with_mempool_flag(MempoolFlag::On)
        .with_predicate_eval_hard_cutoff_ms(0);
    let (instance, _, _) =
        instance_from(config, default_node_config(), ReplicaApiExtensionConfig::default()).await?;
    let driver = instance.driver().await?;
    let accounts = driver.fund_accounts(5, ONE_ETH).await?;
    // Holds at every block of the test: each sender keeps most of its funds.
    let funded = |signer: &PrivateKeySigner| ValidityPredicate::Balance {
        address: signer.address(),
        op: ValidityOperator::GreaterThanOrEqual,
        value: U256::from(1),
    };
    let expiry = validity_expiry(driver.provider().get_block_number().await?);
    let evaluated = transfer(&driver, &accounts[0], 10, Address::random(), 1).await;
    let plain = transfer(&driver, &accounts[1], 9, Address::random(), 1).await;
    let deferred = transfer(&driver, &accounts[2], 8, Address::random(), 1).await;
    let block_number_only = transfer(&driver, &accounts[3], 7, Address::random(), 1).await;
    let later_plain = transfer(&driver, &accounts[4], 6, Address::random(), 1).await;
    let hashes = submit(
        &driver,
        vec![
            (&evaluated, vec![funded(&accounts[0]), expiry.clone()]),
            (&plain, Vec::new()),
            (&deferred, vec![funded(&accounts[2]), expiry.clone()]),
            (&block_number_only, vec![expiry]),
            (&later_plain, Vec::new()),
        ],
    )
    .await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[0], hashes[1], hashes[3], hashes[4]]);
    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[2]]);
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
    assert_eq!(
        mempool.wakeables(Key::Balance(receiver), id.hash, u64::MAX).len(),
        1,
        "still filed"
    );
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

/// A transaction the EVM refuses after a write of its block stays pooled: a deposit of the same
/// block drains its sender, so the build skips it, and once the sender is funded again it joins
/// a block.
#[tokio::test]
async fn once_on_a_transaction_a_write_of_its_block_makes_the_evm_refuse_stays_pooled()
-> eyre::Result<()> {
    let node = node_config_with_chain_spec(chain_spec_with_upgrade(BaseUpgrade::Everest));
    let (instance, mempool, _) =
        instance_with(MempoolFlag::On, node, ReplicaApiExtensionConfig::default()).await?;
    let driver = instance.driver().await?;
    let chain_id = driver.provider().get_chain_id().await?;
    let signer = &driver.fund_accounts(1, ONE_ETH).await?[0];
    // A nonce channel, so the deposit's use of the account nonce leaves it valid.
    let tx = base_tx(signer, chain_id, U256::from(1), 0, 0)?;
    let hashes = submit(&driver, vec![(&tx, Vec::new())]).await?;

    let drain = TxDeposit {
        source_hash: B256::random(),
        from: signer.address(),
        to: TxKind::Call(Address::random()),
        mint: 0,
        value: U256::from(ONE_ETH),
        gas_limit: 100_000,
        is_system_transaction: false,
        input: Bytes::new(),
    };
    let drain = sign_base_tx(&PrivateKeySigner::random(), BaseTypedTransaction::Deposit(drain))?;
    let block = driver.build_new_block_with_txs(vec![drain.encoded_2718().into()]).await?;
    assert!(included(&block, &hashes).is_empty(), "the deposit drained its sender");
    let id = BlockNumHash::new(block.header.number, block.header.hash);
    assert!(reaches(&mempool, id).await);
    let record = mempool.get(&hashes[0]).expect("the pool keeps it");
    assert_eq!(record.status, Status::Parked, "its sender cannot pay");

    driver.fund(signer.address(), ONE_ETH).await?;
    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), hashes);
    Ok(())
}

/// Once on, the node's own pool is closed, so the pending reads come from the mempool. The
/// pending nonce counts the pooled transactions that follow the account's nonce without a gap,
/// not one after the gap nor a nonceless one; a pooled transaction reads by hash, pending, and
/// its status is known. The other tags, and mined transactions, read the chain.
#[tokio::test]
async fn once_on_the_pending_reads_come_from_the_mempool() -> eyre::Result<()> {
    let node = node_config_with_chain_spec(chain_spec_with_upgrade(BaseUpgrade::Everest));
    let (instance, _, _) =
        instance_with(MempoolFlag::On, node, ReplicaApiExtensionConfig::default()).await?;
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

/// Two nonce channels of one sender share its balance and fill blocks side by side: a gap on one
/// leaves the other in, and once filled, both join the same block. The nonce channel value reads
/// from state through the three-argument `eth_getTransactionCount`, and channel transactions do not
/// count toward the pending account nonce.
#[tokio::test]
async fn once_on_nonce_channels_of_one_sender_fill_blocks_independently() -> eyre::Result<()> {
    const A: u64 = 1;
    const B: u64 = 2;
    let node = node_config_with_chain_spec(chain_spec_with_upgrade(BaseUpgrade::Everest));
    let (instance, _, _) =
        instance_with(MempoolFlag::On, node, ReplicaApiExtensionConfig::default()).await?;
    let driver = instance.driver().await?;
    let provider = driver.provider();
    let chain_id = provider.get_chain_id().await?;
    let signer = &driver.fund_accounts(1, ONE_ETH).await?[0];
    let address = signer.address();
    let nonce = provider.get_transaction_count(address).latest().await?;
    let next_nonce = |key: u64| async move {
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
    assert_eq!(next_nonce(A).await?, U256::from(2));
    assert_eq!(next_nonce(B).await?, U256::ZERO);
    assert_eq!(provider.get_transaction_count(address).latest().await?, nonce);

    let fill = base_tx(signer, chain_id, U256::from(B), 0, 0)?;
    let next = base_tx(signer, chain_id, U256::from(A), 2, 0)?;
    let both = submit(&driver, vec![(&fill, Vec::new()), (&next, Vec::new())]).await?;
    let block = driver.build_new_block().await?;
    let order = included(&block, &[both[0], gapped, both[1]]);
    assert_eq!(order.len(), 3, "both channels join one block: {order:?}");
    let position = |hash| order.iter().position(|other| *other == hash);
    assert!(position(both[0]) < position(gapped), "a channel joins in nonce order");
    assert_eq!(next_nonce(A).await?, U256::from(3));
    assert_eq!(next_nonce(B).await?, U256::from(2));
    assert_eq!(provider.get_transaction_count(address).latest().await?, nonce);
    Ok(())
}

/// The nonce channel counterpart of a lane whose first condition a block falsifies then
/// restores: a better-paying write falsifies the channel head's condition, so it is reparked
/// and its channel successor waits behind it; a later write of the same block wakes it, and the
/// channel resumes right after that write, in sequence order, each executed once. The channel
/// advances by two while the sender's account nonce does not move.
#[tokio::test]
async fn once_on_a_channel_whose_head_a_block_falsifies_then_restores_resumes_in_order()
-> eyre::Result<()> {
    const CHANNEL: u64 = 1;
    let node = node_config_with_chain_spec(chain_spec_with_upgrade(BaseUpgrade::Everest));
    let (instance, _, _) =
        instance_with(MempoolFlag::On, node, ReplicaApiExtensionConfig::default()).await?;
    let driver = instance.driver().await?;
    let provider = driver.provider();
    let chain_id = provider.get_chain_id().await?;
    let accounts = driver.fund_accounts(3, ONE_ETH).await?;
    let (sender, target) = (&accounts[1], &accounts[2]);
    let address = sender.address();
    let funds = provider.get_balance(target.address()).await?;
    let at_most = ValidityPredicate::Balance {
        address: target.address(),
        op: ValidityOperator::LessThanOrEqual,
        value: funds,
    };
    let expiry = validity_expiry(provider.get_block_number().await?);
    let nonce = provider.get_transaction_count(address).latest().await?;
    let channel_nonce = || async move {
        let count: U256 = provider
            .raw_request("eth_getTransactionCount".into(), (address, "latest", U256::from(CHANNEL)))
            .await?;
        eyre::Ok(count)
    };
    let head = base_tx_tipping(sender, chain_id, U256::from(CHANNEL), 0, 0, 5)?;
    let next = base_tx_tipping(sender, chain_id, U256::from(CHANNEL), 1, 0, 5)?;
    let falsify = transfer(&driver, &accounts[0], 10, target.address(), 1).await;
    // The target spends value and gas, falling back below what it held when the channel was sent.
    let restore = transfer(&driver, target, 3, Address::random(), 1).await;
    let hashes = submit(
        &driver,
        vec![
            (&head, vec![at_most, expiry]),
            (&next, Vec::new()),
            (&falsify, Vec::new()),
            (&restore, Vec::new()),
        ],
    )
    .await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[2], hashes[3], hashes[0], hashes[1]]);
    assert_eq!(channel_nonce().await?, U256::from(2));
    assert_eq!(provider.get_transaction_count(address).latest().await?, nonce);
    Ok(())
}

async fn delegate(
    driver: &ChainDriver<Ipc>,
    authority: &PrivateKeySigner,
    sponsor: &PrivateKeySigner,
    nonce: u64,
    tip_gwei: u128,
) -> eyre::Result<Recovered<BaseTxEnvelope>> {
    let chain_id = driver.provider().get_chain_id().await?;
    let authorization =
        Authorization { chain_id: U256::from(chain_id), address: Address::random(), nonce };
    let signature = authority.sign_hash_sync(&authorization.signature_hash())?;
    let delegation = TxEip7702 {
        chain_id,
        nonce: driver.provider().get_transaction_count(sponsor.address()).await?,
        gas_limit: 210_000,
        max_fee_per_gas: 20 * GWEI,
        max_priority_fee_per_gas: tip_gwei * GWEI,
        to: Address::random(),
        authorization_list: vec![authorization.into_signed(signature)],
        ..TxEip7702::default()
    };
    sign_base_tx(sponsor, BaseTypedTransaction::Eip7702(delegation))
}

/// A better-paying EIP-7702 transaction whose authorization, signed by another account at that
/// account's nonce, consumes the nonce of that account's pooled transaction: the transaction at
/// the consumed nonce is left out, and the next one of its lane follows in the same block, as it
/// does on the node's own pool.
#[tokio::test]
async fn once_on_an_authorization_taking_a_nonce_lets_its_lane_follow() -> eyre::Result<()> {
    let (instance, _, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let provider = driver.provider();
    let accounts = driver.fund_accounts(2, ONE_ETH).await?;
    let (authority, sponsor) = (&accounts[0], &accounts[1]);
    let nonce = provider.get_transaction_count(authority.address()).await?;
    let lane = |offset: u64| {
        driver
            .create_transaction()
            .with_signer(authority)
            .with_nonce(nonce + offset)
            .with_to(Address::random())
            .with_max_priority_fee_per_gas(GWEI)
            .build()
    };
    let (consumed, next) = (lane(0).await, lane(1).await);
    let delegation = delegate(&driver, authority, sponsor, nonce, 10).await?;
    let hashes = submit(
        &driver,
        vec![(&delegation, Vec::new()), (&consumed, Vec::new()), (&next, Vec::new())],
    )
    .await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[0], hashes[2]]);
    assert_eq!(provider.get_transaction_count(authority.address()).await?, nonce + 2);
    Ok(())
}

/// A credit invalidates the head. The sponsor tip places the authorization before or after
/// the head is checked, without restoring its predicate.
async fn consume_while_blocked(sponsor_tip_gwei: u128) -> eyre::Result<()> {
    let (instance, _, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let provider = driver.provider();
    let accounts = driver.fund_accounts(3, ONE_ETH).await?;
    let (authority, sponsor, target) = (&accounts[0], &accounts[1], Address::random());
    let empty = ValidityPredicate::Balance {
        address: target,
        op: ValidityOperator::Equal,
        value: U256::ZERO,
    };
    let expiry = validity_expiry(provider.get_block_number().await?);
    let nonce = provider.get_transaction_count(authority.address()).await?;
    let lane = |offset: u64| {
        driver
            .create_transaction()
            .with_signer(authority)
            .with_nonce(nonce + offset)
            .with_to(Address::random())
            .with_max_priority_fee_per_gas(5 * GWEI)
            .build()
    };
    let (consumed, next) = (lane(0).await, lane(1).await);
    let delegation = delegate(&driver, authority, sponsor, nonce, sponsor_tip_gwei).await?;
    let credit = transfer(&driver, &accounts[2], 15, target, 1).await;
    let hashes = submit(
        &driver,
        vec![
            (&credit, Vec::new()),
            (&delegation, Vec::new()),
            (&consumed, vec![empty, expiry]),
            (&next, Vec::new()),
        ],
    )
    .await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[0], hashes[1], hashes[3]]);
    assert_eq!(provider.get_transaction_count(authority.address()).await?, nonce + 2);
    Ok(())
}

#[tokio::test]
async fn once_on_nonce_consumed_before_repark() -> eyre::Result<()> {
    consume_while_blocked(10).await
}

#[tokio::test]
async fn once_on_nonce_consumed_after_repark() -> eyre::Result<()> {
    consume_while_blocked(2).await
}

/// On Everest, a Base transaction on nonce key zero takes the account nonce, so it shares the
/// lane of the sender's Ethereum transactions: Parked at insert on a balance, it holds the
/// Ethereum transaction at the next nonce, while the sender's nonce channel joins the block
/// without it. An authorization then consumes the account nonce while the condition stays false.
#[tokio::test]
async fn once_on_a_base_transaction_on_key_zero_heads_the_account_lane() -> eyre::Result<()> {
    const CHANNEL: u64 = 1;
    let node = node_config_with_chain_spec(chain_spec_with_upgrade(BaseUpgrade::Everest));
    let (instance, mempool, _) =
        instance_with(MempoolFlag::On, node, ReplicaApiExtensionConfig::default()).await?;
    let driver = instance.driver().await?;
    let provider = driver.provider();
    let chain_id = provider.get_chain_id().await?;
    let accounts = driver.fund_accounts(2, ONE_ETH).await?;
    let (signer, target) = (&accounts[0], Address::random());
    let address = signer.address();
    let funded = ValidityPredicate::Balance {
        address: target,
        op: ValidityOperator::GreaterThanOrEqual,
        value: U256::from(1),
    };
    let expiry = validity_expiry(provider.get_block_number().await?);
    let nonce = provider.get_transaction_count(address).latest().await?;
    let channel_nonce = || async move {
        let count: U256 = provider
            .raw_request("eth_getTransactionCount".into(), (address, "latest", U256::from(CHANNEL)))
            .await?;
        eyre::Ok(count)
    };
    let head = base_tx(signer, chain_id, U256::ZERO, nonce, 0)?;
    let successor =
        driver.create_transaction().with_signer(signer).with_nonce(nonce + 1).build().await;
    let channel = base_tx(signer, chain_id, U256::from(CHANNEL), 0, 0)?;
    let hashes = submit(
        &driver,
        vec![(&head, vec![funded, expiry]), (&successor, Vec::new()), (&channel, Vec::new())],
    )
    .await?;

    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &hashes), [hashes[2]], "the channel joins without the lane");
    let id = BlockNumHash::new(block.header.number, block.header.hash);
    assert!(reaches(&mempool, id).await);
    for hash in &hashes[..2] {
        assert_eq!(mempool.get(hash).expect("the pool keeps it").status, Status::Parked);
    }
    assert_eq!(provider.get_transaction_count(address).latest().await?, nonce);
    assert_eq!(channel_nonce().await?, U256::from(1));

    let delegation = delegate(&driver, signer, &accounts[1], nonce, 10).await?;
    let delegation = submit(&driver, vec![(&delegation, Vec::new())]).await?[0];
    let block = driver.build_new_block().await?;
    assert_eq!(included(&block, &[delegation, hashes[0], hashes[1]]), [delegation, hashes[1]]);
    assert_eq!(provider.get_transaction_count(address).latest().await?, nonce + 2);
    assert_eq!(channel_nonce().await?, U256::from(1));
    Ok(())
}

/// Once on, the admin pool operations act on the mempool, the pool that builds the blocks: a
/// dropped transaction leaves it, a sender's transactions leave with it, a cleared pool holds
/// nothing, and no later block includes what they removed. The pending reads, the read table
/// and the pool agree after each.
#[tokio::test]
async fn once_on_admin_operations_drop_from_the_mempool() -> eyre::Result<()> {
    let (instance, mempool, _) = instance(MempoolFlag::On).await?;
    let driver = instance.driver().await?;
    let provider = driver.provider();
    let accounts = driver.fund_accounts(2, ONE_ETH).await?;
    let (a, b) = (&accounts[0], &accounts[1]);
    let a_nonce = provider.get_transaction_count(a.address()).latest().await?;
    let b_nonce = provider.get_transaction_count(b.address()).latest().await?;
    let mut txs = Vec::new();
    for (signer, nonce) in [(a, a_nonce), (a, a_nonce + 1), (b, b_nonce), (b, b_nonce + 2)] {
        txs.push(driver.create_transaction().with_signer(signer).with_nonce(nonce).build().await);
    }
    let hashes = submit(&driver, txs.iter().map(|tx| (tx, Vec::new())).collect()).await?;
    let [a0, a1, b0, b_gap] = hashes[..] else { unreachable!("four transactions") };
    assert_eq!(mempool.len(), 4);

    let dropped: bool = provider.raw_request("admin_dropTransaction".into(), (a0,)).await?;
    assert!(dropped, "a0 was pooled");
    assert!(mempool.get(&a0).is_none(), "the mempool dropped a0");
    assert_eq!(mempool.get(&a1).expect("a1 stays").status, Status::Parked, "a1 lost its head");
    let dropped: bool = provider.raw_request("admin_dropTransaction".into(), (a0,)).await?;
    assert!(!dropped, "a0 is gone");
    assert!(mempool.audit().expect("the pool runs").is_ok());

    let dropped: Vec<TxHash> =
        provider.raw_request("admin_dropSenderTransactions".into(), (a.address(),)).await?;
    assert_eq!(dropped, [a1]);
    assert!(mempool.by_sender(a.address()).is_empty());
    assert_eq!(provider.get_transaction_count(a.address()).pending().await?, a_nonce);
    assert!(provider.get_transaction_by_hash(a1).await?.is_none(), "a1 reads as unknown");
    let dropped: Vec<TxHash> =
        provider.raw_request("admin_dropSenderTransactions".into(), (a.address(),)).await?;
    assert!(dropped.is_empty(), "nothing left of a");
    assert!(mempool.audit().expect("the pool runs").is_ok());

    let cleared: u64 = provider.raw_request("admin_clearTxpool".into(), ()).await?;
    assert_eq!(cleared, 2);
    assert!(mempool.is_empty(), "the cleared mempool holds nothing");
    for hash in [b0, b_gap] {
        let status: Value = provider.raw_request("base_transactionStatus".into(), (hash,)).await?;
        assert_eq!(status["status"], "Unknown");
    }
    let cleared: u64 = provider.raw_request("admin_clearTxpool".into(), ()).await?;
    assert_eq!(cleared, 0);
    assert!(mempool.audit().expect("the pool runs").is_ok());

    let block = driver.build_new_block().await?;
    assert!(included(&block, &hashes).is_empty(), "no block includes what the admin removed");
    let id = BlockNumHash::new(block.header.number, block.header.hash);
    assert!(reaches(&mempool, id).await);
    assert!(mempool.is_empty());
    Ok(())
}

/// Off, the admin pool operations act on the node's own pool, as they always did.
#[tokio::test]
async fn off_admin_operations_drop_from_the_node_pool() -> eyre::Result<()> {
    let config = BuilderConfig::for_tests();
    let reads = TxPoolRpcConfig { mempool: Arc::clone(&config.mempool), ..Default::default() };
    let instance =
        LocalInstanceBuilder::new(config).install_ext::<TxPoolRpcExtension>(reads).build().await?;
    assert!(matches!(instance.builder_config().mempool.get(), Some(MempoolMode::Off)));
    let driver = instance.driver().await?;
    let provider = driver.provider();
    let accounts = driver.fund_accounts(2, ONE_ETH).await?;
    let (a, b) = (&accounts[0], &accounts[1]);
    let mut hashes = Vec::new();
    for signer in [a, a, b] {
        hashes.push(*driver.create_transaction().with_signer(signer).send().await?.tx_hash());
    }
    let [a0, a1, b0] = hashes[..] else { unreachable!("three transactions") };

    let dropped: bool = provider.raw_request("admin_dropTransaction".into(), (a1,)).await?;
    assert!(dropped);
    assert!(provider.get_transaction_by_hash(a1).await?.is_none(), "the node pool dropped a1");
    let dropped: Vec<TxHash> =
        provider.raw_request("admin_dropSenderTransactions".into(), (a.address(),)).await?;
    assert_eq!(dropped, [a0]);
    let cleared: u64 = provider.raw_request("admin_clearTxpool".into(), ()).await?;
    assert_eq!(cleared, 1);
    assert!(provider.get_transaction_by_hash(b0).await?.is_none(), "the node pool is empty");

    let block = driver.build_new_block().await?;
    assert!(block.transactions.hashes().all(|hash| !hashes.contains(&hash)));
    Ok(())
}
