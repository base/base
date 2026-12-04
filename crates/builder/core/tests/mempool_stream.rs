//! A seeded random stream of builder inserts on a node in shadow mode. Both pools get every
//! insert and the node's pool builds the blocks: the two pools must give the same verdicts, and
//! every pool transaction a block includes must be one the mempool's build of it offered. The
//! one verdict they differ on by design is a transaction its sender cannot pay for: the node's
//! pool refuses it, the mempool holds it Parked.
//!
//! The stream mixes in-order transfers, nonce gaps filled a block later, duplicates,
//! replacements at 5, 10 and 20%, fee caps under the base fee replaced later, balances too low,
//! EIP-7702 authorizations (self and another authority with a pending transaction), Base
//! transactions on the account nonce and nonce-free, and validity predicates that hold or fail on
//! accounts the stream never touches. `MEMPOOL_STREAM_SEEDS=7,8` replays chosen seeds.

use core::time::Duration;
use std::{collections::BTreeMap, sync::Arc};

use alloy_consensus::{TxEip1559, TxEip7702};
use alloy_eips::{eip2718::Encodable2718, eip7702::Authorization};
use alloy_primitives::{Address, Bytes, TxKind, U256};
use alloy_provider::Provider;
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::{
    BuilderApiExtension, BuilderApiExtensionConfig, BuilderConfig, MempoolFlag,
    test_utils::{
        ChainDriver, ChainDriverExt, Ipc, LocalInstanceBuilder, ONE_ETH, chain_spec_with_upgrade,
        generate_signer_from_seed, node_config_with_chain_spec, sign_base_tx,
    },
};
use base_common_consensus::{
    BaseTxEnvelope, BaseTypedTransaction, Call, TxBase, TxBaseConstants, TxBaseSigned,
};
use base_common_evm::BaseUpgrade;
use base_execution_txpool::{
    TransactionValidity, ValidatedTransaction, ValidityOperator, ValidityPredicate,
};
use base_mempool::Status;
use base_mempool_actor::MempoolMode;
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};
use reth_node_metrics::recorder::install_prometheus_recorder;
use serde_json::Value;

const GWEI: u128 = 1_000_000_000;
/// The base fee floor of every block, so a fee cap can sit under the base fee.
const FLOOR: u64 = GWEI as u64;
const ROUNDS: usize = 15;
const LANES: usize = 8;
/// Pending transactions a lane may hold, under the node pool's cap per account.
const LANE_DEPTH: u64 = 10;
/// The nonce of an account once funded: the funding deposit is sent from it.
const FUNDED: u64 = 1;
/// The one EIP-7702 delegate: an address without code.
const DELEGATE: Address = Address::repeat_byte(0xde);

type Wire = ValidatedTransaction<TransactionValidity>;

/// Every series of the node's metrics, by name and labels.
fn metrics() -> BTreeMap<String, f64> {
    let text = install_prometheus_recorder().handle().render();
    text.lines()
        .filter(|line| line.starts_with("reth_mempool_"))
        .filter_map(|line| {
            let (series, value) = line.rsplit_once(' ')?;
            Some((series.to_owned(), value.parse().ok()?))
        })
        .collect()
}

/// How much each series of `prefix` grew since `before`.
fn grown(before: &BTreeMap<String, f64>, prefix: &str) -> BTreeMap<String, f64> {
    metrics()
        .into_iter()
        .filter(|(series, _)| series.starts_with(prefix))
        .map(|(series, value)| {
            let grown = value - before.get(&series).copied().unwrap_or_default();
            (series, grown)
        })
        .filter(|(_, grown)| *grown != 0.0)
        .collect()
}

/// One account sending transactions in nonce order.
struct Lane {
    signer: PrivateKeySigner,
    next: u64,
    /// A transaction held back to open a gap, sent next round.
    held: Option<Wire>,
    /// A fee cap under the base fee, and the round from which it is replaced.
    stuck: Option<(u64, usize)>,
}

/// The stream of one seed, and what it produced.
struct Stream {
    rng: StdRng,
    chain_id: u64,
    lanes: Vec<Lane>,
    /// Funded accounts used once each.
    spare: Vec<PrivateKeySigner>,
    /// Accounts holding less than any of their transactions costs.
    poor: Vec<PrivateKeySigner>,
    sent: Vec<Wire>,
    /// Each submission: its round and kind, the node pool's refusal, and its status in the
    /// mempool once both answered.
    log: Vec<(usize, &'static str, Option<String>, Option<Status>)>,
}

impl Stream {
    fn fees(&mut self) -> (u128, u128) {
        let tip = self.rng.random_range(1..=4) * GWEI;
        (2 * FLOOR as u128 + tip, tip)
    }

    fn eip1559(
        &self,
        signer: &PrivateKeySigner,
        nonce: u64,
        fees: (u128, u128),
        value: u128,
    ) -> Wire {
        let tx = TxEip1559 {
            chain_id: self.chain_id,
            nonce,
            gas_limit: 50_000,
            max_fee_per_gas: fees.0,
            max_priority_fee_per_gas: fees.1,
            to: TxKind::Call(Address::with_last_byte((nonce as u8).wrapping_add(1))),
            value: U256::from(value),
            ..Default::default()
        };
        wire(signer, BaseTypedTransaction::Eip1559(tx), Vec::new())
    }

    fn base(&mut self, signer: &PrivateKeySigner, nonce_key: U256, nonce: u64) -> Wire {
        let (max_fee_per_gas, max_priority_fee_per_gas) = self.fees();
        let valid_before = if nonce_key.is_zero() { 0 } else { now_ms() + 10_000 };
        let to = Address::with_last_byte(self.rng.random());
        let tx = TxBase {
            chain_id: self.chain_id,
            nonce_key,
            nonce_sequence: nonce,
            valid_before,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            gas_limit: 200_000,
            calls: vec![vec![Call {
                to,
                value: U256::from(self.rng.random::<u16>()),
                data: Bytes::new(),
            }]],
            ..TxBase::default()
        };
        let sender_auth = signer.sign_hash_sync(&tx.sender_signature_hash()).unwrap();
        let signed = TxBaseSigned::new(tx, sender_auth.as_bytes().to_vec().into(), Bytes::new());
        Wire {
            sender: signer.address(),
            raw: BaseTxEnvelope::from(signed).encoded_2718().into(),
            metering: None,
            extensions: TransactionValidity::default(),
        }
    }

    fn eip7702(
        &mut self,
        signer: &PrivateKeySigner,
        authority: &PrivateKeySigner,
        nonce: u64,
    ) -> Wire {
        let authorization =
            Authorization { chain_id: U256::from(self.chain_id), address: DELEGATE, nonce };
        let signature = authority.sign_hash_sync(&authorization.signature_hash()).unwrap();
        let (max_fee_per_gas, max_priority_fee_per_gas) = self.fees();
        let tx = TxEip7702 {
            chain_id: self.chain_id,
            nonce: FUNDED,
            gas_limit: 100_000,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            to: DELEGATE,
            authorization_list: vec![authorization.into_signed(signature)],
            ..Default::default()
        };
        wire(signer, BaseTypedTransaction::Eip7702(tx), Vec::new())
    }

    /// The submissions of one round, in two batches: a replacement, or the transaction an
    /// authorization races, goes in the second one, after what it targets.
    fn round(&mut self, round: usize, nonces: &[u64]) -> [Vec<(&'static str, Wire)>; 2] {
        let (mut first, mut second) = (Vec::new(), Vec::new());
        for (lane, chain) in nonces.iter().enumerate() {
            if let Some(held) = self.lanes[lane].held.take() {
                first.push(("gap filled", held));
            }
            if let Some((nonce, from)) = self.lanes[lane].stuck
                && from <= round
            {
                let fees = self.fees();
                let signer = self.lanes[lane].signer.clone();
                second.push(("fee cap raised", self.eip1559(&signer, nonce, fees, 1)));
                self.lanes[lane].stuck = None;
            }
            self.lanes[lane].next = self.lanes[lane].next.max(*chain);
        }
        for _ in 0..self.rng.random_range(12..=24) {
            let lane = self.rng.random_range(0..LANES);
            let signer = self.lanes[lane].signer.clone();
            let nonce = self.lanes[lane].next;
            let room = nonce < nonces[lane] + LANE_DEPTH;
            match self.rng.random_range(0..100) {
                0..30 if room => {
                    let fees = self.fees();
                    first.push(("in order", self.eip1559(&signer, nonce, fees, 1)));
                    self.lanes[lane].next += 1;
                }
                30..38 if room && self.lanes[lane].held.is_none() => {
                    let fees = self.fees();
                    self.lanes[lane].held = Some(self.eip1559(&signer, nonce, fees, 1));
                    let fees = self.fees();
                    first.push(("after a gap", self.eip1559(&signer, nonce + 1, fees, 1)));
                    self.lanes[lane].next += 2;
                }
                38..44 if !self.sent.is_empty() => {
                    let tx = self.sent.choose(&mut self.rng).unwrap().clone();
                    second.push(("duplicate", tx));
                }
                44..56 if room => {
                    let (fee, tip) = (2 * FLOOR as u128 + 2 * GWEI, 2 * GWEI);
                    first.push(("replaced", self.eip1559(&signer, nonce, (fee, tip), 1)));
                    let bump = *[5, 10, 20].choose(&mut self.rng).unwrap();
                    let bumped = (fee * (100 + bump) / 100, tip * (100 + bump) / 100);
                    let kind = ["replacement +5%", "replacement +10%", "replacement +20%"];
                    second
                        .push((kind[bump as usize / 10], self.eip1559(&signer, nonce, bumped, 2)));
                    self.lanes[lane].next += 1;
                }
                56..61 if room && self.lanes[lane].stuck.is_none() => {
                    let fees = (FLOOR as u128 / 2, FLOOR as u128 / 2);
                    first.push(("under the base fee", self.eip1559(&signer, nonce, fees, 1)));
                    let later = round + self.rng.random_range(1..=3);
                    self.lanes[lane].stuck = Some((nonce, later));
                    self.lanes[lane].next += 1;
                }
                61..66 if !self.poor.is_empty() => {
                    let poor = self.poor.pop().unwrap();
                    let fees = self.fees();
                    first.push(("balance too low", self.eip1559(&poor, FUNDED, fees, 1)));
                }
                66..70 if !self.spare.is_empty() => {
                    let account = self.spare.pop().unwrap();
                    first.push(("7702 self", self.eip7702(&account, &account, FUNDED + 1)));
                }
                70..74 if self.spare.len() >= 2 => {
                    let (authority, sender) =
                        (self.spare.pop().unwrap(), self.spare.pop().unwrap());
                    let fees = self.fees();
                    first.push(("authority's own", self.eip1559(&authority, FUNDED, fees, 1)));
                    second.push(("7702 other", self.eip7702(&sender, &authority, FUNDED)));
                }
                74..82 if room => {
                    first.push(("0x79 nonce", self.base(&signer, U256::ZERO, nonce)));
                    self.lanes[lane].next += 1;
                }
                82..90 => {
                    let tx = self.base(&signer, TxBaseConstants::NONCE_KEY_MAX, 0);
                    first.push(("0x79 nonce-free", tx));
                }
                90..100 if !self.spare.is_empty() => {
                    let account = self.spare.pop().unwrap();
                    let holds = self.rng.random_bool(0.5);
                    let address = Address::repeat_byte(0xa0 + self.rng.random_range(0..8));
                    let value = U256::from(u8::from(!holds));
                    let predicate = if self.rng.random_bool(0.5) {
                        ValidityPredicate::Balance { address, op: ValidityOperator::Equal, value }
                    } else {
                        ValidityPredicate::Nonce { address, op: ValidityOperator::Equal, value }
                    };
                    let fees = self.fees();
                    let mut tx = self.eip1559(&account, FUNDED, fees, 1);
                    tx.extensions.validity = vec![predicate];
                    first.push((if holds { "validity holds" } else { "validity fails" }, tx));
                }
                _ => {}
            }
        }
        for (kind, tx) in first.iter().chain(&second) {
            if kind.starts_with("in order")
                || kind.starts_with("replace")
                || kind.starts_with("gap")
            {
                self.sent.push(tx.clone());
            }
        }
        [first, second]
    }
}

fn wire(
    signer: &PrivateKeySigner,
    tx: BaseTypedTransaction,
    validity: Vec<ValidityPredicate>,
) -> Wire {
    let tx = sign_base_tx(signer, tx).expect("signs");
    Wire {
        sender: signer.address(),
        raw: tx.encoded_2718().into(),
        metering: None,
        extensions: TransactionValidity { validity, validity_signature: None },
    }
}

fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis() as u64
}

/// Builds the next block with the base fee floor, one block time ahead.
async fn build(
    driver: &ChainDriver<Ipc>,
) -> eyre::Result<alloy_rpc_types_eth::Block<base_common_rpc_types::Transaction>> {
    let latest = driver.latest().await?.header.timestamp;
    let at = latest.max(chrono::Utc::now().timestamp() as u64 + 1) + 1;
    driver
        .build_new_block_with_txs_timestamp(
            Vec::new(),
            None,
            Some(Duration::from_secs(at)),
            None,
            Some(FLOOR),
        )
        .await
}

/// Polls `done` every 10 ms for up to 5 s.
async fn until(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..500 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

async fn run(seed: u64) -> eyre::Result<()> {
    let config = BuilderConfig::for_tests().with_mempool_flag(MempoolFlag::Shadow);
    let rpc = BuilderApiExtensionConfig::default()
        .with_noop_metering()
        .with_mempool(Arc::clone(&config.mempool));
    let node = node_config_with_chain_spec(chain_spec_with_upgrade(BaseUpgrade::Everest));
    let instance = LocalInstanceBuilder::new(config)
        .with_node_config(node)
        .install_ext::<BuilderApiExtension>(rpc)
        .build()
        .await?;
    let Some(MempoolMode::Shadow(mempool)) = instance.builder_config().mempool.get().cloned()
    else {
        panic!("the payload service starts the shadow mempool");
    };
    let driver = instance.driver().await?;
    let chain_id = driver.provider().get_chain_id().await?;
    let account = |kind: &str, n: usize| generate_signer_from_seed(&format!("{seed}/{kind}/{n}"));
    let lanes: Vec<_> = (0..LANES).map(|n| account("lane", n)).collect();
    let spare: Vec<_> = (0..ROUNDS * 8).map(|n| account("spare", n)).collect();
    let poor: Vec<_> = (0..ROUNDS * 2).map(|n| account("poor", n)).collect();
    let rich = lanes.iter().chain(&spare).map(PrivateKeySigner::address).collect();
    driver.fund_many(rich, ONE_ETH).await?;
    driver.fund_many(poor.iter().map(PrivateKeySigner::address).collect(), GWEI * 10_000).await?;
    build(&driver).await?;

    let mut stream = Stream {
        rng: StdRng::seed_from_u64(seed),
        chain_id,
        lanes: lanes
            .into_iter()
            .map(|signer| Lane { signer, next: 0, held: None, stuck: None })
            .collect(),
        spare,
        poor,
        sent: Vec::new(),
        log: Vec::new(),
    };
    let before = metrics();
    let mut answered = 0.0;
    for round in 0..ROUNDS {
        let mut nonces = Vec::new();
        for lane in &stream.lanes {
            nonces.push(driver.provider().get_transaction_count(lane.signer.address()).await?);
        }
        for batch in stream.round(round, &nonces) {
            if batch.is_empty() {
                continue;
            }
            let (kinds, txs): (Vec<_>, Vec<_>) = batch.into_iter().unzip();
            let hashes: Vec<_> =
                txs.iter().map(|tx| alloy_primitives::keccak256(&tx.raw)).collect();
            let answers: Vec<Value> = driver
                .provider()
                .raw_request("base_insertValidatedTransactions".into(), (txs,))
                .await?;
            answered += answers.iter().filter(|answer| answer["code"] != -32602).count() as f64;
            let verdicts = || grown(&before, "reth_mempool_shadow_verdicts").values().sum::<f64>();
            assert!(until(|| verdicts() >= answered).await, "seed {seed}: verdicts are counted");
            for ((kind, hash), answer) in kinds.iter().zip(&hashes).zip(&answers) {
                let refused = answer["message"].as_str().map(str::to_owned);
                let held = mempool.get(hash).map(|record| record.status);
                stream.log.push((round, kind, refused, held));
            }
        }
        build(&driver).await?;
    }
    until(|| false).await;

    let verdicts = grown(&before, "reth_mempool_shadow_verdicts");
    let included = grown(&before, "reth_mempool_shadow_included");
    let alerts = grown(&before, "reth_mempool_alerts");
    let mut kinds = BTreeMap::<String, usize>::new();
    for (_, kind, refused, held) in &stream.log {
        let old = if refused.is_some() { "refused" } else { "accepted" };
        *kinds.entry(format!("{kind}: node pool {old}, mempool {held:?}")).or_default() += 1;
    }
    let summary = format!(
        "seed {seed}\nverdicts {verdicts:#?}\nincluded {included:#?}\nalerts {alerts:#?}\nkinds {kinds:#?}"
    );
    println!("{summary}");
    let log = stream.log.iter().map(|(round, kind, refused, held)| {
        format!("round {round} {kind}: node pool {refused:?}, mempool {held:?}")
    });
    let report = format!("{summary}\n{}", log.collect::<Vec<_>>().join("\n"));
    // The one class the pools disagree on by design: the node's pool refuses a transaction its
    // sender cannot pay for, the mempool holds it Parked until the balance covers it.
    let poor = stream.log.iter().filter(|entry| entry.1 == "balance too low").count() as f64;
    for (series, count) in &verdicts {
        let accepted = series.contains(r#"old="accepted""#);
        if accepted != series.contains(r#"new="held""#) {
            assert!(!accepted && *count == poor, "{series} {count}\n{report}");
        }
    }
    for status in ["ready", "parked", "absent"] {
        assert!(!included.keys().any(|series| series.contains(status)), "{report}");
    }
    assert!(included.keys().any(|series| series.contains("offered")), "{report}");
    assert!(alerts.is_empty(), "{report}");
    assert!(mempool.audit().expect("the pool runs").is_ok());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn in_shadow_a_random_stream_gets_the_same_verdicts_from_both_pools() -> eyre::Result<()> {
    let seeds = std::env::var("MEMPOOL_STREAM_SEEDS").unwrap_or_else(|_| "1,2,3".into());
    for seed in seeds.split(',') {
        run(seed.trim().parse()?).await?;
    }
    Ok(())
}
