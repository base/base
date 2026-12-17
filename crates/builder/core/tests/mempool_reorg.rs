//! Reorgs on a node building from the mempool, driven through its engine API: a block built on
//! an ancestor of the head, then made canonical. Within the blocks the pool remembers, it rewinds
//! and gets back what the dropped blocks included. Beyond them, it resyncs at the new head,
//! empty, and keeps building.

use core::time::Duration;
use std::{
    collections::BTreeMap,
    sync::{Arc, atomic::AtomicBool},
};

use alloy_consensus::Transaction as _;
use alloy_eips::{Encodable2718, eip7685::Requests};
use alloy_primitives::{Address, B64, B256, Bytes, TxHash, TxKind, U256, address};
use alloy_provider::Provider;
use alloy_rpc_types_engine::{PayloadAttributes, PayloadStatusEnum};
use alloy_rpc_types_eth::Block;
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::{
    BuilderConfig, MempoolFlag, ReplicaApiExtension, ReplicaApiExtensionArgs,
    ReplicaApiExtensionConfig,
    test_utils::{
        ChainDriver, ChainDriverExt, DEFAULT_DENOMINATOR, DEFAULT_ELASTICITY, DEFAULT_GAS_LIMIT,
        Ipc, LocalInstance, LocalInstanceBuilder, ONE_ETH, sign_base_tx,
    },
};
use base_common_consensus::{BaseTxEnvelope, BaseTypedTransaction, TxDeposit};
use base_common_rpc_types::Transaction;
use base_common_rpc_types_engine::BasePayloadAttributes;
use base_execution_payload_builder::BasePayloadBuilderAttributes;
use base_mempool_actor::{Mempool, MempoolMode};
use base_mempool_rpc::{InsertResponse, ReplicaTx, TransactionValidity, WireVerdict};
use reth_node_metrics::recorder::install_prometheus_recorder;

/// Blocks the pool remembers to rewind a reorg; a deeper one makes it resync.
const RING: usize = 64;

/// The node's counter `name`, or zero if nothing was recorded in it.
fn counter(name: &str) -> f64 {
    let text = install_prometheus_recorder().handle().render();
    text.lines()
        .filter(|line| line.starts_with(name))
        .filter_map(|line| line.rsplit_once(' ')?.1.parse::<f64>().ok())
        .sum()
}

/// The health counters that must not move, and the reorg counters, by name.
fn counters() -> BTreeMap<&'static str, f64> {
    ["alerts", "resyncs", "rewinds", "build_parent_unknown"]
        .into_iter()
        .map(|name| (name, counter(&format!("reth_mempool_{name}"))))
        .collect()
}

/// Drives blocks on any parent, outside the canonical-head-only [`ChainDriver`].
struct Engine<'a> {
    instance: &'a LocalInstance,
    driver: ChainDriver<Ipc>,
}

impl Engine<'_> {
    /// Builds a child of `parent` from the pool, or from nothing but the L1 info deposit when
    /// `empty`, and makes it the canonical head: a reorg when `parent` is not the head.
    async fn build_on(
        &self,
        parent: &Block<Transaction>,
        empty: bool,
    ) -> eyre::Result<Block<Transaction>> {
        let now = chrono::Utc::now().timestamp() as u64;
        let attributes = BasePayloadAttributes {
            payload_attributes: PayloadAttributes {
                timestamp: parent.header.timestamp.max(now + 1) + 1,
                parent_beacon_block_root: Some(B256::ZERO),
                withdrawals: Some(vec![]),
                ..Default::default()
            },
            transactions: Some(vec![self.l1_info(parent)?]),
            no_tx_pool: Some(empty),
            gas_limit: Some(DEFAULT_GAS_LIMIT),
            eip_1559_params: Some(B64::from(
                (u64::from(DEFAULT_DENOMINATOR) << 32) | u64::from(DEFAULT_ELASTICITY),
            )),
            min_base_fee: Some(0),
        };
        let attributes = BasePayloadBuilderAttributes::<BaseTxEnvelope>::try_new(
            parent.header.hash,
            attributes,
            3,
        )?;
        let engine = self.instance.engine_api();
        // A zero safe and finalized hash leaves finality where it is, so a reorg is allowed.
        let started =
            engine.update_forkchoice(B256::ZERO, parent.header.hash, Some(attributes)).await?;
        let id = started.payload_id.ok_or_else(|| eyre::eyre!("no payload job: {started:?}"))?;
        tokio::time::sleep(ChainDriver::<Ipc>::BLOCK_TIME).await;
        let payload = engine.get_payload(id).await?.execution_payload;
        let status = engine.new_payload(payload.clone(), vec![], B256::ZERO, Requests::default());
        assert_eq!(status.await?.status, PayloadStatusEnum::Valid);
        let hash = payload.payload_inner.payload_inner.payload_inner.block_hash;
        engine.update_forkchoice(B256::ZERO, hash, None).await?;
        let block = self.driver.provider().get_block_by_hash(hash).full().await?;
        let block = block.ok_or_else(|| eyre::eyre!("block {hash} is not served"))?;
        let block = block.map_header(|header| header.into_inner());
        assert_eq!(self.driver.latest().await?.header.hash, hash, "the block is the head");
        Ok(block)
    }

    /// The L1 info deposit of `parent`'s child: the same as `parent`'s.
    fn l1_info(&self, parent: &Block<Transaction>) -> eyre::Result<Bytes> {
        let info = parent.transactions.txns().next().expect("every block opens with L1 info");
        let deposit = TxDeposit {
            source_hash: B256::default(),
            from: address!("DeaDDEaDDeAdDeAdDEAdDEaddeAddEAdDEAd0001"),
            to: TxKind::Call(address!("4200000000000000000000000000000000000015")),
            mint: 0,
            value: U256::ZERO,
            gas_limit: 210_000,
            is_system_transaction: false,
            input: info.input().clone(),
        };
        let deposit = BaseTypedTransaction::Deposit(deposit);
        Ok(sign_base_tx(&PrivateKeySigner::random(), deposit)?.encoded_2718().into())
    }

    /// Submits a transfer from `signer` to the mempool and returns its hash.
    async fn submit(&self, signer: &PrivateKeySigner) -> eyre::Result<TxHash> {
        let tx = self.driver.create_transaction().with_signer(signer).with_to(Address::random());
        let tx = tx.with_value(1).build().await;
        let wire = ReplicaTx {
            sender: tx.signer(),
            raw: tx.encoded_2718().into(),
            validity: TransactionValidity::default(),
        };
        let response: InsertResponse = self
            .driver
            .provider()
            .raw_request("base_insertValidatedTransactionsV2".into(), (vec![wire], false))
            .await?;
        assert_eq!(
            response,
            InsertResponse::Leader(vec![WireVerdict::Held]),
            "the mempool holds it"
        );
        Ok(tx.tx_hash())
    }
}

/// Waits for the pool to apply the canonical `block`.
async fn follows(mempool: &Mempool, block: &Block<Transaction>) -> bool {
    for _ in 0..500 {
        if mempool.head().id().hash == block.header.hash {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

fn includes(block: &Block<Transaction>, hash: TxHash) -> bool {
    block.transactions.hashes().any(|included| included == hash)
}

#[tokio::test(flavor = "multi_thread")]
async fn once_on_the_pool_rewinds_a_shallow_reorg_and_resyncs_past_its_ring() -> eyre::Result<()> {
    let config = BuilderConfig::for_tests().with_mempool_flag(MempoolFlag::On);
    let rpc = ReplicaApiExtensionArgs::from(ReplicaApiExtensionConfig::default())
        .with_mempool(Arc::clone(&config.mempool))
        .with_leader(Arc::new(AtomicBool::new(true)));
    let instance =
        LocalInstanceBuilder::new(config).install_ext::<ReplicaApiExtension>(rpc).build().await?;
    let Some(MempoolMode::On(mempool)) = instance.builder_config().mempool.get().cloned() else {
        panic!("the payload service starts the mempool");
    };
    let engine = Engine { instance: &instance, driver: instance.driver().await? };
    let accounts = engine.driver.fund_accounts(2, ONE_ETH).await?;
    let start = counters();

    // Within the ring: the transaction only the dropped block included comes back and lands.
    let fork = engine.driver.latest_full().await?;
    let tx = engine.submit(&accounts[0]).await?;
    let dropped = engine.build_on(&fork, false).await?;
    assert!(includes(&dropped, tx));
    assert!(follows(&mempool, &dropped).await);
    assert!(mempool.get(&tx).is_none(), "the pool drops what the head included");
    let sibling = engine.build_on(&fork, true).await?;
    assert!(follows(&mempool, &sibling).await, "the pool follows the reorg");
    assert!(mempool.get(&tx).is_some(), "the pool gets back what the reorg dropped");
    let next = engine.build_on(&sibling, false).await?;
    assert!(includes(&next, tx), "and the next block includes it");

    // A build on an ancestor of the pool's head offers what the blocks above it included.
    let fork = engine.driver.latest_full().await?;
    let tx = engine.submit(&accounts[0]).await?;
    let dropped = engine.build_on(&fork, false).await?;
    assert!(includes(&dropped, tx));
    assert!(follows(&mempool, &dropped).await);
    let other = engine.submit(&accounts[1]).await?;
    let sibling = engine.build_on(&fork, false).await?;
    assert!(includes(&sibling, other), "the build on the ancestor offers what is Ready there");
    assert!(follows(&mempool, &sibling).await, "the pool follows the reorg");
    // The dropped transaction is rechecked once the pool rewinds, so the first build on
    // the ancestor may not have it yet; the next block does.
    if !includes(&sibling, tx) {
        let next = engine.build_on(&sibling, false).await?;
        assert!(includes(&next, tx), "the dropped transaction lands within a block");
    }
    let shallow = counters();
    assert!(shallow["rewinds"] > start["rewinds"], "{shallow:?}");
    assert_eq!(shallow["resyncs"], start["resyncs"], "{shallow:?}");

    // Past the ring: the pool resyncs, empty at the new head, and keeps building.
    let fork = engine.driver.latest_full().await?;
    let tx = engine.submit(&accounts[1]).await?;
    let mut head = engine.build_on(&fork, false).await?;
    assert!(includes(&head, tx));
    for _ in 0..RING + 2 {
        head = engine.build_on(&head, true).await?;
    }
    assert!(follows(&mempool, &head).await);
    let sibling = engine.build_on(&fork, true).await?;
    assert!(follows(&mempool, &sibling).await, "the pool follows the reorg");
    let deep = counters();
    assert_eq!(deep["resyncs"], shallow["resyncs"] + 1.0, "{deep:?}");
    assert!(mempool.get(&tx).is_none(), "a resync starts empty");
    let tx = engine.submit(&accounts[1]).await?;
    let next = engine.build_on(&sibling, false).await?;
    assert!(includes(&next, tx), "the pool builds again at the new head");

    let end = counters();
    for name in ["alerts", "build_parent_unknown"] {
        assert_eq!(end[name], start[name], "{name}: {end:?}");
    }
    assert!(mempool.audit().expect("the pool runs").is_ok());
    Ok(())
}
