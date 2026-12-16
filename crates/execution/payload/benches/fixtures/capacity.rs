//! Production pool snapshot, selection and seal on an in-memory parent. `NATIVE_ARRIVALS` or `NATIVE_PACED` advances
//! canonical state and separately times new admissions and pool maintenance. Otherwise the
//! parent state stays fixed to isolate selection, dormancy carry and wake costs. One funded sender
//! per lane. Higher tips put all blockers ahead of one matched validity transfer and 119 ordinary
//! transfers. Only the seed block lifts the cutoff, to isolate the fully warm steady state without
//! extrapolating how long it takes to get there. The final block adds a high-tip transfer whose
//! debit satisfies a shared balance predicate on `NATIVE_WAKE` dormant lanes, if requested.
//! All other lanes watch distinct accounts. Times are cumulative from before carry/snapshot
//! except `wake_us`, which measures just the pool's in-commit wake and iterator injection.

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use alloy_consensus::Header;
use alloy_evm::Evm;
use alloy_primitives::{Address, B256, U256};
use base_common_consensus::{BaseBlock, BasePrimitives, Predeploys};
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::BaseEvmConfig;
use base_execution_payload_builder::{
    ParkableBestPayloadTransactions, ParkablePayloadTransactions, RestingPredicates,
    SharedRestingPredicates, builder::ExecutionInfo,
};
use base_execution_txpool::{
    BaseL1BlockInfo, BaseOrdering, BasePooledTransaction, BaseTransactionPool,
    BaseTransactionValidator, ParkableTransactionPool, ValidityDormancyMode, ValidityOperator,
    ValidityPoolLimits, ValidityPredicate,
};
use reth_evm::execute::BlockBuilder;
use reth_execution_types::ChangedAccount;
use reth_payload_util::PayloadTransactions;
use reth_primitives_traits::{SealedBlock, SealedHeader};
use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
use reth_revm::db::State;
use reth_tasks::Runtime;
use reth_transaction_pool::{
    BlockInfo, CanonicalStateUpdate, Pool, PoolConfig, PoolTransaction, PoolUpdateKind,
    TransactionOrigin, TransactionPool, TransactionPoolExt, blobstore::InMemoryBlobStore,
    validate::EthTransactionValidatorBuilder,
};
use revm::{
    database::{InMemoryDB, TransitionState},
    state::{AccountInfo, EvmState},
};

use crate::fixture::{
    Ctx, FILLER_PER_BLOCK, address, payload_context, populated_rejection_cache, priced_transaction,
    transaction,
};

type Client = MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>;
type BenchPool = BaseTransactionPool<Client, InMemoryBlobStore, BaseEvmConfig>;

#[derive(Default)]
struct Sample {
    yielded: usize,
    matched: Option<Duration>,
    ordinary: Option<Duration>,
    wake: Option<Duration>,
}

/// Time actual commits, excluding the wake trigger itself from the ordinary probe.
struct Timed<'a> {
    inner: ParkableBestPayloadTransactions<BasePooledTransaction>,
    start: Instant,
    probe: Address,
    trigger: Address,
    current_probe: bool,
    current_ordinary: bool,
    sample: &'a mut Sample,
}

impl PayloadTransactions for Timed<'_> {
    type Transaction = <ParkableBestPayloadTransactions<BasePooledTransaction> as PayloadTransactions>::Transaction;

    fn next(&mut self, ctx: ()) -> Option<Self::Transaction> {
        let tx = self.inner.next(ctx)?;
        self.current_probe = tx.sender() == self.probe;
        self.current_ordinary =
            tx.transaction.validity_conditions().is_empty() && tx.sender() != self.trigger;
        self.sample.yielded += 1;
        Some(tx)
    }

    fn mark_invalid(&mut self, sender: Address, nonce: u64) {
        self.inner.mark_invalid(sender, nonce);
    }
}

impl ParkablePayloadTransactions for Timed<'_> {
    type Pooled = BasePooledTransaction;

    fn mark_current_committed(&mut self) {
        self.inner.mark_current_committed();
        if self.current_probe {
            self.sample.matched = Some(self.start.elapsed());
        } else if self.current_ordinary && self.sample.ordinary.is_none() {
            self.sample.ordinary = Some(self.start.elapsed());
        }
    }

    fn park_current(&mut self) {
        self.inner.park_current();
    }

    fn promote(&mut self, hash: B256) -> bool {
        self.inner.promote(hash)
    }

    fn discard_parked(&mut self, hash: B256) -> bool {
        self.inner.discard_parked(hash)
    }

    fn wake_by_state(&mut self, state: &EvmState) -> bool {
        let start = Instant::now();
        let woke = self.inner.wake_by_state(state);
        if woke {
            self.sample.wake = Some(start.elapsed());
        }
        woke
    }
}

pub(super) fn run(sizes: &str) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    if let Ok(scenario) = std::env::var("NATIVE_PACED") {
        assert!(matches!(scenario.as_str(), "fixed" | "mixed"));
        runtime.block_on(paced(sizes.parse().expect("one resident limit"), scenario == "mixed"));
        return;
    }
    if let Ok(arrivals) = std::env::var("NATIVE_ARRIVALS") {
        println!(
            "size,arrivals,capped_slots,height,base_fee,residents,admit_us,snapshot_us,matched_us,ordinary_us,sealed_us,canonical_us,yielded,ordinary,probe_live,probe_evicted"
        );
        for size in sizes.split(',') {
            runtime.block_on(canonical(size.parse().unwrap(), arrivals.parse().unwrap()));
        }
        return;
    }
    let burst = std::env::var("NATIVE_WAKE").map_or(0, |n| n.parse().expect("wake count"));
    println!(
        "residents,shared,mode,phase,snapshot_us,matched_us,ordinary_us,selection_end_us,sealed_us,yielded,validity,ordinary,wake_us"
    );
    for size in sizes.split(',') {
        runtime.block_on(measure(size.parse().expect("validity transaction count"), burst));
    }
}

fn new_pool(ctx: &Ctx, size: usize, mode: ValidityDormancyMode) -> (BenchPool, Client) {
    let client = MockEthProvider::<BasePrimitives>::new()
        .with_chain_spec(Arc::clone(&ctx.chain_spec))
        .with_genesis_block();
    let store = InMemoryBlobStore::default();
    let validator = EthTransactionValidatorBuilder::new(client.clone(), ctx.evm_config.clone())
        .build_with_tasks(Runtime::test(), store.clone())
        .map(|inner| {
            BaseTransactionValidator::with_block_info(inner, BaseL1BlockInfo::default())
                .require_l1_data_gas_fee(false)
        });
    let ordering = BaseOrdering::<BasePooledTransaction>::default();
    let protocol = Pool::new(validator, ordering.clone(), store, PoolConfig::default());
    let pool = BaseTransactionPool::new(protocol, ordering)
        .with_validity_pool_limits(
            ValidityPoolLimits::inherit().with_max_txs(size).with_max_size(4usize << 30),
        )
        .with_validity_dormancy(mode);
    (pool, client)
}

// 60 s at 200 ms per block. Initial residents have staggered remaining lifetimes.
const HORIZON: usize = 300;

fn expires(height: usize) -> ValidityPredicate {
    ValidityPredicate::BlockNumber {
        op: ValidityOperator::LessThanOrEqual,
        value: U256::from(height),
    }
}

const fn fee(height: usize) -> u64 {
    if height.is_multiple_of(2) { 1_010_000 } else { 1_000_000 }
}

async fn canonical(size: usize, arrivals: usize) {
    let mut ctx = payload_context(populated_rejection_cache(0));
    let blocks = std::env::var("NATIVE_BLOCKS").map_or(HORIZON, |n| n.parse().unwrap());
    assert!(blocks <= HORIZON && size > 1);
    let capped = std::env::var("NATIVE_CAPPED").map_or(0, |n| n.parse::<usize>().unwrap());
    let (pool, client) = new_pool(&ctx, size, ValidityDormancyMode::Pool);
    pool.set_block_info(BlockInfo { pending_basefee: fee(1), ..pool.block_info() });
    let mut db = InMemoryDB::default();
    let balance = U256::from(u128::MAX);
    let probe = transaction(size - 1, 2_000, vec![expires(HORIZON)]);
    let mut next = 0;
    for height in 1..=blocks {
        let start = Instant::now();
        let validity = if height == 1 { size } else { arrivals };
        let mut mined_transactions = Vec::with_capacity(FILLER_PER_BLOCK);
        for i in 0..validity + FILLER_PER_BLOCK - 1 {
            let tx = if i >= validity {
                let tx = transaction(next, 1_000, vec![]);
                mined_transactions.push(*tx.hash());
                tx
            } else if next == size - 1 {
                Arc::clone(&probe)
            } else {
                let expiry = if height == 1 { 1 + i % HORIZON } else { height + HORIZON - 1 };
                let predicates = vec![
                    expires(expiry),
                    ValidityPredicate::Balance {
                        address: address(next),
                        op: ValidityOperator::Equal,
                        value: U256::ONE,
                    },
                ];
                if height > 1 {
                    transaction(next, 200_000, predicates)
                } else if next < capped {
                    priced_transaction(next, 250_000, 1_100_000, predicates)
                } else {
                    transaction(next, 100_000, predicates)
                }
            };
            next += 1;
            client.add_account(tx.sender(), ExtendedAccount::new(0, balance));
            db.insert_account_info(tx.sender(), AccountInfo { balance, ..Default::default() });
            pool.add_transaction(TransactionOrigin::Private, tx.transaction.clone()).await.unwrap();
        }
        let admitted = start.elapsed();
        let residents = pool.validity_pool_occupancy().0;
        // Higher bids can evict the probe during admission, before selection or expiry.
        let evicted = height > 1 && pool.get(probe.hash()).is_none();
        let BlockSample { sample, snapshot, sealed, canonical, ordinary, .. } = commit(
            &mut ctx,
            &pool,
            &mut db,
            height,
            mined_transactions,
            (!evicted).then_some((probe.sender(), *probe.hash())),
        );
        let live = pool.get(probe.hash()).is_some();
        assert_eq!(live, !evicted && sample.matched.is_none() && height < HORIZON);
        println!(
            "{size},{arrivals},{capped},{height},{},{residents},{},{},{},{},{},{},{},{},{live},{evicted}",
            fee(height),
            admitted.as_micros(),
            snapshot.as_micros(),
            sample.matched.map_or_else(|| "miss".to_owned(), |d| d.as_micros().to_string()),
            sample.ordinary.unwrap().as_micros(),
            sealed.as_micros(),
            canonical.as_micros(),
            sample.yielded,
            ordinary
        );
        if !live {
            break;
        }
    }
}

async fn paced(size: usize, mixed: bool) {
    const BATCH: usize = 25;
    const ARRIVALS: usize = 100 * BATCH;
    const WORKERS: usize = 4;
    const PREFETCH: usize = 12;
    let setup = Instant::now();
    let mut ctx = payload_context(populated_rejection_cache(0));
    let blocks = std::env::var("NATIVE_BLOCKS").map_or(600, |n| n.parse::<usize>().unwrap());
    let (pool, client) = new_pool(&ctx, size, ValidityDormancyMode::Pool);
    pool.set_block_info(BlockInfo { pending_basefee: fee(1), ..pool.block_info() });
    let mut db = InMemoryDB::default();
    let balance = U256::from(u128::MAX);
    let mut streams: Vec<Vec<_>> = (0..WORKERS).map(|_| Vec::new()).collect();
    let mut ordinary = Vec::new();
    let mut queue = VecDeque::new();
    for slot in 0..blocks + PREFETCH {
        if slot < blocks {
            queue.push_back(thread::spawn(move || {
                (0..ARRIVALS + FILLER_PER_BLOCK)
                    .map(|i| {
                        let next = slot * (ARRIVALS + FILLER_PER_BLOCK) + i;
                        let tx = if i < ARRIVALS {
                            // Interleave tip-limited and cap-limited bids with overlapping ranks.
                            let (tip, cap) = if mixed {
                                let spread = next as u128 * 7919 % 150_000;
                                if next.is_multiple_of(2) {
                                    (50_000 + spread, 2_000_000)
                                } else {
                                    (250_000, 1_050_000 + spread)
                                }
                            } else {
                                (250_000, 1_100_000)
                            };
                            priced_transaction(
                                next,
                                tip,
                                cap,
                                vec![
                                    expires(slot + HORIZON),
                                    ValidityPredicate::Balance {
                                        address: address(5_000_000 + next),
                                        op: ValidityOperator::Equal,
                                        value: U256::ONE,
                                    },
                                ],
                            )
                        } else if i == ARRIVALS {
                            transaction(next, 2_000, vec![expires(slot + HORIZON)])
                        } else {
                            transaction(next, 1_000, vec![])
                        };
                        Arc::try_unwrap(tx).unwrap().transaction
                    })
                    .collect::<Vec<_>>()
            }));
        }
        if slot < PREFETCH {
            continue;
        }
        let mut all = queue.pop_front().unwrap().join().unwrap();
        for tx in &all {
            client.add_account(tx.sender(), ExtendedAccount::new(0, balance));
            db.insert_account_info(tx.sender(), AccountInfo { balance, ..Default::default() });
        }
        let mut plain = all.split_off(ARRIVALS);
        let probe = plain.remove(0);
        ordinary.push((probe, plain));
        let mut it = all.into_iter();
        for j in 0..ARRIVALS / BATCH {
            let id = (slot - PREFETCH) * ARRIVALS / BATCH + j;
            streams[id % WORKERS].push((id, it.by_ref().take(BATCH).collect::<Vec<_>>()));
        }
    }
    eprintln!("setup_s={:.3} streams={WORKERS} mixed={mixed}", setup.elapsed().as_secs_f64());
    let accepted = Arc::new(AtomicUsize::new(0));
    let rejected = Arc::new(AtomicUsize::new(0));
    let epoch = Instant::now() + Duration::from_millis(100);
    let handles: Vec<_> = streams
        .into_iter()
        .map(|stream| {
            let pool = pool.clone();
            let accepted = Arc::clone(&accepted);
            let rejected = Arc::clone(&rejected);
            let rt = tokio::runtime::Handle::current();
            thread::spawn(move || {
                rt.block_on(async move {
                    let mut timings = Vec::new();
                    for (id, batch) in stream {
                        let due = epoch + Duration::from_millis(2 * id as u64);
                        thread::sleep(due.saturating_duration_since(Instant::now()));
                        let begin = Instant::now();
                        let outcomes =
                            pool.add_transactions(TransactionOrigin::Private, batch).await;
                        assert_eq!(outcomes.len(), BATCH);
                        let bad = outcomes.iter().filter(|r| r.is_err()).count();
                        if bad > 0 && rejected.fetch_add(bad, Ordering::Relaxed) == 0 {
                            eprintln!("first reject {:?}", outcomes.iter().find(|r| r.is_err()));
                        }
                        accepted.fetch_add(BATCH - bad, Ordering::Relaxed);
                        timings.push((
                            id,
                            begin.duration_since(due).as_micros(),
                            due.elapsed().as_micros(),
                            bad,
                        ));
                    }
                    timings
                })
            })
        })
        .collect();
    println!(
        "height,lag_us,ordinary_admit_us,residents,bytes,snapshot_us,first_ordinary_us,ordinary,validity,yielded,seal_us,through_seal_us,canonical_us,post,post_bytes,accepted,rejected,wall_us,due_to_done_us,probe_admitted"
    );
    let mut pending_probe = None;
    for (slot, (new_probe, plain)) in ordinary.into_iter().enumerate() {
        let height = slot + 1;
        let due = epoch + Duration::from_millis(200 * height as u64);
        thread::sleep(due.saturating_duration_since(Instant::now()));
        let tick = Instant::now();
        let mined_transactions = plain.iter().map(|tx| *tx.hash()).collect();
        for tx in pool.add_transactions(TransactionOrigin::Private, plain).await {
            tx.unwrap();
        }
        let admitted = tick.elapsed();
        let mut probe_admitted = 0;
        if slot % 50 == 0 && pending_probe.is_none() {
            let data = (new_probe.sender(), *new_probe.hash());
            if pool.add_transaction(TransactionOrigin::Private, new_probe).await.is_ok() {
                pending_probe = Some(data);
                probe_admitted = 1;
            }
        }
        let (residents, bytes) = pool.validity_pool_occupancy();
        let BlockSample { sample, snapshot, seal_us, sealed, canonical, ordinary } =
            commit(&mut ctx, &pool, &mut db, height, mined_transactions, pending_probe);
        if pending_probe.is_some_and(|(_, hash)| pool.get(&hash).is_none()) {
            pending_probe = None;
        }
        let (post, post_bytes) = pool.validity_pool_occupancy();
        println!(
            "{height},{},{},{residents},{bytes},{},{},{},{},{},{seal_us},{},{},{post},{post_bytes},{},{},{},{},{probe_admitted}",
            tick.duration_since(due).as_micros(),
            admitted.as_micros(),
            snapshot.as_micros(),
            sample.ordinary.unwrap().as_micros(),
            ordinary,
            u64::from(sample.matched.is_some()),
            sample.yielded,
            sealed.as_micros(),
            canonical.as_micros(),
            accepted.load(Ordering::Relaxed),
            rejected.load(Ordering::Relaxed),
            epoch.elapsed().as_micros(),
            due.elapsed().as_micros()
        );
    }
    let mut timings = handles.into_iter().flat_map(|h| h.join().unwrap()).collect::<Vec<_>>();
    eprintln!(
        "finished_us={} accepted={} rejected={} occupancy={:?}",
        epoch.elapsed().as_micros(),
        accepted.load(Ordering::Relaxed),
        rejected.load(Ordering::Relaxed),
        pool.validity_pool_occupancy()
    );
    timings.sort_unstable();
    for (id, lag, end, bad) in timings {
        println!("batch,{id},{lag},{end},{bad}");
    }
}

struct BlockSample {
    sample: Sample,
    snapshot: Duration,
    seal_us: u128,
    sealed: Duration,
    canonical: Duration,
    ordinary: u64,
}

fn commit(
    ctx: &mut Ctx,
    pool: &BenchPool,
    db: &mut InMemoryDB,
    height: usize,
    mut mined_transactions: Vec<B256>,
    pending_probe: Option<(Address, B256)>,
) -> BlockSample {
    let timestamp = 1 + (height as u64 - 1) / 5;
    let parent_hash = ctx.parent().hash();
    ctx.config.attributes.payload_attributes.parent = parent_hash;
    ctx.config.attributes.payload_attributes.timestamp = timestamp;
    let mut state = State::builder().with_database_ref(&*db).with_bundle_update().build();
    state.load_cache_account(Predeploys::L1_BLOCK_INFO).unwrap();
    let mut builder = ctx.block_builder(&mut state).unwrap();
    // Replay a controlled fee trace in both the EVM and the pool, independent of filler gas.
    builder.evm_mut().block.basefee = fee(height);
    let attrs = ctx.best_transaction_attributes(builder.evm_mut().block());
    let mut sample = Sample::default();
    let mut info = ExecutionInfo::default();
    let start = Instant::now();
    let mut build = pool
        .begin_dormancy_build(parent_hash, height as u64, Some(&TransitionState::default()))
        .unwrap();
    let best = pool.best_transactions_with_attributes_and_parking(attrs, None, Some(&build));
    let snapshot = start.elapsed();
    let timed = Timed {
        inner: ParkableBestPayloadTransactions::new(best),
        start,
        probe: pending_probe.map_or(Address::ZERO, |x| x.0),
        trigger: Address::ZERO,
        current_probe: false,
        current_ordinary: false,
        sample: &mut sample,
    };
    assert!(
        ctx.execute_best_transactions(&mut info, &mut builder, timed, None, Some(&mut build))
            .unwrap()
            .is_none()
    );
    drop(builder);
    let header = Header {
        parent_hash,
        number: height as u64,
        timestamp,
        base_fee_per_gas: Some(fee(height)),
        gas_limit: ctx.parent().gas_limit,
        gas_used: info.cumulative_gas_used,
        ..Default::default()
    };
    let block =
        SealedBlock::seal_slow(BaseBlock { header: header.clone(), body: Default::default() });
    let seal = Instant::now();
    build.seal(block.hash());
    let seal_us = seal.elapsed().as_micros();
    let sealed = start.elapsed();
    assert_eq!(info.inclusion.standard.txs as usize, mined_transactions.len());
    assert_eq!(info.inclusion.validity.txs, u64::from(sample.matched.is_some()));
    if sample.matched.is_some() {
        mined_transactions.push(pending_probe.unwrap().1);
    }
    let transitions = state.transition_state.take().unwrap();
    drop(state);
    let mut changed_accounts = Vec::new();
    for (address, change) in transitions.transitions {
        let account = change.info.unwrap();
        changed_accounts.push(ChangedAccount {
            address,
            balance: account.balance,
            nonce: account.nonce,
        });
        db.insert_account_info(address, account);
    }
    let update = Instant::now();
    pool.on_canonical_state_change(CanonicalStateUpdate {
        new_tip: &block,
        pending_block_base_fee: fee(height + 1),
        pending_block_blob_fee: None,
        changed_accounts,
        mined_transactions,
        update_kind: PoolUpdateKind::Commit,
    });
    let canonical = update.elapsed();
    ctx.config.parent_header = Arc::new(SealedHeader::seal_slow(header));
    BlockSample {
        sample,
        snapshot,
        seal_us,
        sealed,
        canonical,
        ordinary: info.inclusion.standard.txs,
    }
}

async fn populate(
    ctx: &Ctx,
    size: usize,
    burst: usize,
    mode: ValidityDormancyMode,
) -> (BenchPool, InMemoryDB, Address, BasePooledTransaction) {
    let (pool, client) = new_pool(ctx, size, mode);
    let mut db = InMemoryDB::default();
    let balance = U256::from(u128::MAX);
    let mut fund = |tx: &BasePooledTransaction| {
        client.add_account(tx.sender(), ExtendedAccount::new(0, balance));
        db.insert_account_info(tx.sender(), AccountInfo { balance, ..Default::default() });
    };
    let trigger = transaction(size + FILLER_PER_BLOCK, 20, vec![]).transaction.clone();
    fund(&trigger);
    let blockers = size - 1;
    let probe = transaction(
        blockers,
        2,
        vec![ValidityPredicate::BlockNumber {
            op: ValidityOperator::GreaterThanOrEqual,
            value: U256::ONE,
        }],
    )
    .transaction
    .clone();
    for i in 0..blockers + FILLER_PER_BLOCK {
        let tx = if i == blockers {
            probe.clone()
        } else if i > blockers {
            transaction(i, 1, vec![]).transaction.clone()
        } else {
            let predicate = if i < burst {
                ValidityPredicate::Balance {
                    address: trigger.sender(),
                    op: ValidityOperator::LessThan,
                    value: balance,
                }
            } else {
                ValidityPredicate::Balance {
                    address: address(i),
                    op: ValidityOperator::Equal,
                    value: U256::ONE,
                }
            };
            transaction(i, 10, vec![predicate]).transaction.clone()
        };
        fund(&tx);
        pool.add_transaction(TransactionOrigin::Private, tx).await.expect("pool admission");
    }
    let (count, bytes) = pool.validity_pool_occupancy();
    assert_eq!(count, size);
    assert_eq!(pool.pool_size().total, blockers + FILLER_PER_BLOCK);
    eprintln!("{count} validity transactions, {bytes} pool-accounted bytes");
    (pool, db, probe.sender(), trigger)
}

async fn measure(size: usize, burst: usize) {
    assert!(size > burst, "reserve at least one executable validity transaction");
    let blocks =
        std::env::var("NATIVE_BLOCKS").ok().map(|n| n.parse::<usize>().expect("block count"));
    for mode in [ValidityDormancyMode::Resting, ValidityDormancyMode::Pool] {
        if blocks.is_some() && mode == ValidityDormancyMode::Resting {
            continue;
        }
        let mut ctx = payload_context(populated_rejection_cache(0));
        let (pool, db, probe, trigger) = populate(&ctx, size, burst, mode).await;
        let cutoff = ctx.builder_config.predicate_eval_hard_cutoff;
        let mut resting = (mode == ValidityDormancyMode::Resting)
            .then(|| RestingPredicates::new(ctx.builder_config.predicate_bucket_ordered_threshold));
        let mut parent = B256::ZERO;
        let phases = ["cold", "next", "seed", "warm", "warm", "warm", "wake"];
        let schedule = phases
            .into_iter()
            .take(if blocks.is_some() { 0 } else { phases.len() })
            .chain(std::iter::repeat_n("budget", blocks.unwrap_or_default()));
        for (index, phase) in schedule.enumerate() {
            if phase == "wake" {
                if mode == ValidityDormancyMode::Resting || burst == 0 {
                    break;
                }
                pool.add_transaction(TransactionOrigin::Private, trigger.clone()).await.unwrap();
            }
            ctx.builder_config.predicate_eval_hard_cutoff =
                if phase == "seed" { Duration::MAX } else { cutoff };
            let height = index as u64 + 1;
            let writes = TransitionState::default();
            let mut state = State::builder().with_database_ref(&db).with_bundle_update().build();
            state.load_cache_account(Predeploys::L1_BLOCK_INFO).unwrap();
            let mut builder = ctx.block_builder(&mut state).unwrap();
            let mut info = ExecutionInfo::default();
            let mut sample = Sample::default();
            let start = Instant::now();
            let mut build = pool.begin_dormancy_build(parent, height, Some(&writes));
            assert_eq!(build.is_some(), mode == ValidityDormancyMode::Pool);
            let shared = resting.take().map(|mut set| {
                set.begin_block(parent, height, Some(&writes));
                SharedRestingPredicates::new(set)
            });
            let best = pool.best_transactions_with_attributes_and_parking(
                ctx.best_transaction_attributes(builder.evm_mut().block()),
                shared.as_ref().map(SharedRestingPredicates::iterator_hold),
                build.as_ref(),
            );
            let snapshot = start.elapsed();
            let timed = Timed {
                inner: ParkableBestPayloadTransactions::new(best),
                start,
                probe,
                trigger: trigger.sender(),
                current_probe: false,
                current_ordinary: false,
                sample: &mut sample,
            };
            assert!(
                ctx.execute_best_transactions(
                    &mut info,
                    &mut builder,
                    timed,
                    shared.as_ref(),
                    build.as_mut()
                )
                .unwrap()
                .is_none()
            );
            let selection = start.elapsed();
            parent = B256::from(U256::from(height));
            if let Some(build) = build {
                build.seal(parent);
            }
            resting = shared.map(|set| {
                let mut set = set.take_predicates();
                set.end_block(parent);
                set
            });
            let sealed = start.elapsed();
            let us = |time: Option<Duration>| {
                time.map_or_else(|| "miss".to_owned(), |t| t.as_micros().to_string())
            };
            println!(
                "{size},{burst},{mode},{phase},{},{},{},{},{},{},{},{},{}",
                snapshot.as_micros(),
                us(sample.matched),
                us(sample.ordinary),
                selection.as_micros(),
                sealed.as_micros(),
                sample.yielded,
                info.inclusion.validity.txs,
                info.inclusion.standard.txs,
                sample.wake.unwrap_or_default().as_micros()
            );
            if phase != "wake" {
                assert_eq!(info.inclusion.validity.txs, u64::from(sample.matched.is_some()));
                assert_eq!(info.inclusion.standard.txs, FILLER_PER_BLOCK as u64 - 1);
                assert!(sample.ordinary.is_some());
            }
            if phase == "warm" {
                assert_eq!(sample.yielded, FILLER_PER_BLOCK);
                assert_eq!(info.inclusion.validity.txs, 1);
            }
            assert_eq!(sample.wake.is_some(), phase == "wake");
            if phase == "wake" {
                // Without a canonical update, the next snapshot must include every woken
                // root plus the original filler and trigger, even without another write.
                let next = pool.begin_dormancy_build(parent, height + 1, Some(&writes)).unwrap();
                let best = pool.best_transactions_with_attributes_and_parking(
                    ctx.best_transaction_attributes(builder.evm_mut().block()),
                    None,
                    Some(&next),
                );
                let offered = best.count();
                assert_eq!(offered, burst + FILLER_PER_BLOCK + 1);
                eprintln!("next snapshot without writes: {offered} candidates");
                next.seal(B256::from(U256::from(height + 1)));
            }
            if blocks.is_some() && sample.matched.is_some() {
                break;
            }
        }
    }
}
