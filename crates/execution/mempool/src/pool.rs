//! The pool state and the one function that changes it.

use std::{collections::VecDeque, sync::Arc};

use alloy_eips::BlockNumHash;
use alloy_primitives::{
    Address, TxHash, U256,
    map::{HashMap, HashSet},
};

use crate::{
    AccountIdx, AccountState, Alert, Arena, Budget, Charge, Cond, CondRef, Config, Direction,
    Effects, EntryId, Env, Fees, Input, Key, LaneIdx, LaneKey, MAX_RANK_TERM, Order, Place, Reads,
    Removal, Removed, Slot, Status, Subject, Terms, Test, Wait, Waits, Watches,
};

/// How a condition affects its transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CondKind {
    /// The fee cap against the base fee: waits with [`Wait::BelowBaseFee`], never counts as a flip.
    BaseFee,
    /// A condition the pool adds (fits a block, deadlines): waits with [`Wait::Condition`].
    Builtin,
    /// A condition the sender wrote: waits with [`Wait::Condition`], and counts flips.
    User,
}

/// One condition of a pooled transaction and whether it holds now.
#[derive(Debug, Clone, Copy)]
pub struct LiveCond {
    /// The condition.
    pub cond: Cond,
    /// Its normal form.
    pub test: Test,
    /// Its role.
    pub kind: CondKind,
    /// Whether it holds at the current values.
    pub holds: bool,
}

/// One charge of a pooled transaction, with its cost at current prices.
#[derive(Debug, Clone, Copy)]
pub struct LiveCharge {
    /// The charge.
    pub charge: Charge,
    /// The charged account.
    pub account: AccountIdx,
    /// Cost at the current prices.
    pub cost: U256,
    /// Whether the account's balance does not cover this charge and those before it.
    pub short: bool,
}

/// A pooled transaction.
#[derive(Debug)]
pub struct Entry<T> {
    pub(crate) tx: Arc<T>,
    pub(crate) hash: TxHash,
    pub(crate) size: u32,
    pub(crate) budget: Budget,
    pub(crate) fees: Fees,
    pub(crate) lane: LaneIdx,
    pub(crate) nonce: u64,
    pub(crate) seq: u64,
    pub(crate) charges: Vec<LiveCharge>,
    pub(crate) conds: Vec<LiveCond>,
    pub(crate) below_base_fee: bool,
    pub(crate) unmet: u16,
    pub(crate) short: u8,
    pub(crate) unexplained: bool,
    pub(crate) flips: u16,
    pub(crate) terms: Terms,
    pub(crate) status: Option<Status>,
    pub(crate) place: Option<Place>,
}

impl<T> Entry<T> {
    /// Its own reasons to wait.
    pub const fn waits(&self) -> Waits {
        Waits::NONE
            .with(Wait::BelowBaseFee, self.below_base_fee)
            .with(Wait::Funds, self.short > 0)
            .with(Wait::Condition, self.unmet > 0)
            .with(Wait::Unexplained, self.unexplained)
    }

    /// Its tip and cap terms per gas, before taking lane minimums.
    pub fn own_terms(fees: &Fees, seq: u64) -> Terms {
        let coinbase = fees.coinbase_tip_per_gas();
        Terms {
            tip: fees.max_priority_fee_per_gas.min(MAX_RANK_TERM) + coinbase,
            cap: fees.max_fee_per_gas.min(MAX_RANK_TERM) + coinbase,
            arrival: seq,
        }
    }
}

/// A lane: transactions in nonce order, the first `ready` of them Ready.
#[derive(Debug)]
pub struct Lane {
    pub(crate) key: LaneKey,
    /// Next nonce in state; `None` for a one-time id.
    pub(crate) next: Option<u64>,
    pub(crate) txs: VecDeque<EntryId>,
    pub(crate) ready: u16,
    pub(crate) dirty: bool,
}

/// A tracked account: its state and the charges on it, in any role.
#[derive(Debug)]
pub struct Account {
    pub(crate) address: Address,
    pub(crate) state: AccountState,
    pub(crate) charged: Vec<(EntryId, u8)>,
    pub(crate) dirty: bool,
}

/// Transactions and bytes held by one budget.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Transactions.
    pub count: usize,
    /// Encoded bytes.
    pub bytes: usize,
}

/// A read view of one pooled transaction.
#[derive(Debug)]
pub struct TxInfo<'a, T> {
    /// The transaction.
    pub tx: &'a Arc<T>,
    /// Its status.
    pub status: Status,
    /// Its own reasons to wait.
    pub waits: Waits,
}

/// The pool: every transaction either Ready for the next block or Parked with its reasons.
///
/// [`Pool::apply`] is the only way to change it. It does no I/O, reads no clock and takes no
/// lock; the pool is a function of the inputs it applied.
#[derive(Debug)]
pub struct Pool<T> {
    pub(crate) config: Config,
    pub(crate) head: BlockNumHash,
    pub(crate) env: Env,
    pub(crate) entries: Arena<Entry<T>>,
    pub(crate) by_hash: HashMap<TxHash, EntryId>,
    pub(crate) lanes: Arena<Lane>,
    pub(crate) lane_ids: HashMap<LaneKey, LaneIdx>,
    pub(crate) accounts: Arena<Account>,
    pub(crate) account_ids: HashMap<Address, AccountIdx>,
    pub(crate) watches: Watches,
    pub(crate) order: Order,
    pub(crate) usage: [Usage; 2],
    pub(crate) unexplained: HashSet<EntryId>,
    pub(crate) next_seq: u64,
    pub(crate) dirty_lanes: Vec<LaneIdx>,
    pub(crate) dirty_accounts: Vec<AccountIdx>,
}

impl<T> Pool<T> {
    /// An empty pool at `head`, for a next block with environment `env`.
    pub fn new(config: Config, head: BlockNumHash, env: Env) -> Self {
        Self {
            config,
            head,
            env,
            entries: Arena::default(),
            by_hash: HashMap::default(),
            lanes: Arena::default(),
            lane_ids: HashMap::default(),
            accounts: Arena::default(),
            account_ids: HashMap::default(),
            watches: Watches::default(),
            order: Order::new(env.base_fee),
            usage: [Usage::default(); 2],
            unexplained: HashSet::default(),
            next_seq: 0,
            dirty_lanes: Vec::new(),
            dirty_accounts: Vec::new(),
        }
    }

    /// Applies one input and returns what it changed.
    pub fn apply(&mut self, input: Input<T>) -> Effects<T> {
        let mut fx = Effects::default();
        match input {
            Input::Admit(checked) => fx.admission = Some(self.admit(*checked, &mut fx)),
            Input::Extend { block, env } => self.step(&block, Direction::Extend, env, &mut fx),
            Input::Rewind { block, env } => self.step(&block, Direction::Rewind, env, &mut fx),
            Input::Env(env) => self.set_env(env, &mut fx),
            Input::Report { parent, hash } => self.report(parent, hash, &mut fx),
        }
        self.settle(&mut fx);
        fx
    }

    /// The last applied block.
    pub const fn head(&self) -> BlockNumHash {
        self.head
    }

    /// Environment of the next block.
    pub const fn env(&self) -> &Env {
        &self.env
    }

    /// Configuration.
    pub const fn config(&self) -> &Config {
        &self.config
    }

    /// Number of pooled transactions.
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the pool is empty.
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// What `budget` holds.
    pub const fn usage(&self, budget: Budget) -> Usage {
        self.usage[budget.index()]
    }

    /// Whether `hash` is pooled.
    pub fn contains(&self, hash: &TxHash) -> bool {
        self.by_hash.contains_key(hash)
    }

    /// One pooled transaction.
    pub fn get(&self, hash: &TxHash) -> Option<TxInfo<'_, T>> {
        let entry = &self.entries[self.by_hash.get(hash)?.0];
        Some(TxInfo {
            tx: &entry.tx,
            status: entry.status.unwrap_or(Status::Parked),
            waits: entry.waits(),
        })
    }

    /// Ready transactions, best first. Every lane appears in nonce order.
    pub fn ready(&self) -> impl Iterator<Item = (TxHash, &Arc<T>)> + '_ {
        self.order.best().map(|id| {
            let entry = &self.entries[id.0];
            (entry.hash, &entry.tx)
        })
    }

    /// Number of Ready transactions.
    pub fn ready_len(&self) -> usize {
        self.order.best().count()
    }

    /// Marks a lane for recomputation at the end of the input.
    pub(crate) fn touch_lane(&mut self, lane: LaneIdx) {
        if let Some(state) = self.lanes.get_mut(lane.0)
            && !state.dirty
        {
            state.dirty = true;
            self.dirty_lanes.push(lane);
        }
    }

    /// Marks an account for a funding walk at the end of the input.
    pub(crate) fn touch_account(&mut self, account: AccountIdx) {
        if let Some(state) = self.accounts.get_mut(account.0)
            && !state.dirty
        {
            state.dirty = true;
            self.dirty_accounts.push(account);
        }
    }

    /// The pool's value of `key`, falling back to what a check read.
    pub(crate) fn value(&self, key: Key, reads: &Reads, fx: &mut Effects<T>) -> U256 {
        let tracked =
            self.watches.value(key).or_else(|| self.env.value(key)).or_else(|| match key {
                Key::Balance(address) => self.account(address).map(|account| account.state.balance),
                Key::Nonce(address) => {
                    self.account(address).map(|account| U256::from(account.state.nonce))
                }
                _ => None,
            });
        let read = reads.value(key);
        match (tracked, read) {
            (Some(tracked), Some(read)) if tracked != read => {
                fx.alerts.push(Alert::Diverged(key));
                tracked
            }
            (Some(value), _) | (None, Some(value)) => value,
            (None, None) => unreachable!("checked reads cover every state key"),
        }
    }

    pub(crate) fn account(&self, address: Address) -> Option<&Account> {
        self.account_ids.get(&address).map(|id| &self.accounts[id.0])
    }

    /// The conditions the pool adds to every transaction.
    pub(crate) fn builtin_conds(&self, slot: Slot, budget: Budget, fees: &Fees) -> Vec<Cond> {
        let mut conds = vec![
            Cond {
                subject: Subject::BaseFee,
                op: crate::Op::Le,
                value: U256::from(fees.max_fee_per_gas),
            },
            Cond {
                subject: Subject::TxGasLimit,
                op: crate::Op::Ge,
                value: U256::from(fees.gas_limit),
            },
        ];
        if let Slot::Once { deadline_ms, .. } = slot {
            conds.push(Cond {
                subject: Subject::Timestamp,
                op: crate::Op::Le,
                value: U256::from(deadline_ms),
            });
        }
        if budget == Budget::Validity {
            let deadline =
                self.env.timestamp_ms.saturating_add(self.config.max_validity_lifetime_ms);
            conds.push(Cond {
                subject: Subject::Timestamp,
                op: crate::Op::Le,
                value: U256::from(deadline),
            });
        }
        conds
    }

    /// Adds a transaction the admission accepted. Statuses are derived by [`Self::settle`].
    pub(crate) fn link(
        &mut self,
        tx: Arc<T>,
        facts: crate::Facts,
        reads: &Reads,
        flips: u16,
        fx: &mut Effects<T>,
    ) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let (hash, size, slot, budget, fees) =
            (facts.hash(), facts.size(), facts.slot(), facts.budget(), *facts.fees());
        let builtins = self.builtin_conds(slot, budget, &fees);
        let (charges, user_conds) = facts.into_parts();

        let lane_key = slot.lane_key();
        let lane = match self.lane_ids.get(&lane_key) {
            Some(lane) => *lane,
            None => {
                let next = match slot {
                    Slot::Nonce { .. } => {
                        Some(reads.lane_nonce.expect("checked nonce slot reads its lane"))
                    }
                    Slot::Once { .. } => None,
                };
                let lane = LaneIdx(self.lanes.insert(Lane {
                    key: lane_key,
                    next,
                    txs: VecDeque::new(),
                    ready: 0,
                    dirty: false,
                }));
                self.lane_ids.insert(lane_key, lane);
                lane
            }
        };

        let mut live_charges = Vec::with_capacity(charges.len());
        for charge in charges {
            let account = match self.account_ids.get(&charge.account) {
                Some(account) => *account,
                None => {
                    let state =
                        *reads.account(charge.account).expect("checked reads cover charges");
                    let account = AccountIdx(self.accounts.insert(Account {
                        address: charge.account,
                        state,
                        charged: Vec::new(),
                        dirty: false,
                    }));
                    self.account_ids.insert(charge.account, account);
                    account
                }
            };
            let cost = charge.cost(&fees, &self.env.prices);
            live_charges.push(LiveCharge { charge, account, cost, short: false });
        }

        let mut live_conds = Vec::with_capacity(builtins.len() + user_conds.len());
        let kinds = builtins
            .into_iter()
            .map(|cond| {
                let kind = if cond.subject == Subject::BaseFee {
                    CondKind::BaseFee
                } else {
                    CondKind::Builtin
                };
                (cond, kind)
            })
            .chain(user_conds.into_iter().map(|cond| (cond, CondKind::User)));
        let (mut below_base_fee, mut unmet) = (false, 0);
        let mut values = Vec::with_capacity(live_conds.capacity());
        for (cond, kind) in kinds {
            let value = self.value(cond.subject.key(), reads, fx);
            let test = cond.test();
            let holds = test.holds(cond.subject.field().read(value));
            match kind {
                CondKind::BaseFee => below_base_fee |= !holds,
                CondKind::Builtin | CondKind::User => unmet += u16::from(!holds),
            }
            values.push(value);
            live_conds.push(LiveCond { cond, test, kind, holds });
        }

        let terms = Entry::<T>::own_terms(&fees, seq);
        let id = EntryId(self.entries.insert(Entry {
            tx,
            hash,
            size,
            budget,
            fees,
            lane,
            nonce: slot.nonce(),
            seq,
            charges: live_charges,
            conds: live_conds,
            below_base_fee,
            unmet,
            short: 0,
            unexplained: false,
            flips,
            terms,
            status: None,
            place: None,
        }));

        for (index, (live, value)) in self.entries[id.0].conds.iter().zip(values).enumerate() {
            let cond = CondRef { entry: id, index: index as u8 };
            self.watches.insert(
                live.cond.subject.key(),
                value,
                live.cond.subject.field(),
                live.test,
                cond,
            );
        }
        for index in 0..self.entries[id.0].charges.len() {
            let account = self.entries[id.0].charges[index].account;
            self.accounts[account.0].charged.push((id, index as u8));
            self.touch_account(account);
        }
        let nonce = slot.nonce();
        let txs = &mut self.lanes[lane.0].txs;
        let position = txs.partition_point(|other| self.entries[other.0].nonce < nonce);
        txs.insert(position, id);
        self.touch_lane(lane);
        self.by_hash.insert(hash, id);
        let usage = &mut self.usage[budget.index()];
        usage.count += 1;
        usage.bytes += size as usize;
    }

    /// Removes a transaction for `reason`.
    pub(crate) fn unlink(&mut self, id: EntryId, reason: Removal, fx: &mut Effects<T>) {
        let entry = self.entries.remove(id.0).expect("unlink a live entry");
        self.by_hash.remove(&entry.hash);
        self.unexplained.remove(&id);
        let usage = &mut self.usage[entry.budget.index()];
        usage.count -= 1;
        usage.bytes -= entry.size as usize;
        if let Some(place) = entry.place {
            self.order.remove(place);
        }
        for (index, live) in entry.conds.iter().enumerate() {
            let cond = CondRef { entry: id, index: index as u8 };
            self.watches.remove(
                live.cond.subject.key(),
                live.cond.subject.field(),
                live.test,
                cond,
            );
        }
        for live in &entry.charges {
            let account = &mut self.accounts[live.account.0];
            account.charged.retain(|(charged, _)| *charged != id);
            if account.charged.is_empty() {
                self.account_ids.remove(&account.address);
                self.accounts.remove(live.account.0);
            } else {
                self.touch_account(live.account);
            }
        }
        let lane = &mut self.lanes[entry.lane.0];
        lane.txs.retain(|other| *other != id);
        if lane.txs.is_empty() {
            self.lane_ids.remove(&lane.key);
            self.lanes.remove(entry.lane.0);
        } else {
            self.touch_lane(entry.lane);
        }
        fx.removed.push(Removed { hash: entry.hash, tx: entry.tx, reason });
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, B256, U256};

    use super::*;
    use crate::{
        Admission, BudgetLimits, Final, NotNow, Op, StorageSlot,
        test_utils::{Edits, TestTx, World, tx_hash},
    };

    const ALICE: Address = Address::repeat_byte(0xa1);
    const BOB: Address = Address::repeat_byte(0xb0);
    const CAROL: Address = Address::repeat_byte(0xc0);
    const RICH: U256 = U256::from_limbs([u64::MAX, 0, 0, 0]);

    fn funded(world: &mut World, accounts: &[Address]) -> Input<()> {
        world.extend(Edits {
            accounts: accounts
                .iter()
                .map(|address| (*address, AccountState { balance: RICH, ..Default::default() }))
                .collect(),
            ..Default::default()
        })
    }

    fn setup(config: Config, accounts: &[Address]) -> (World, Pool<()>) {
        let mut world = World::new();
        let mut pool = Pool::new(config, world.head, world.env);
        let input = funded(&mut world, accounts);
        run(&mut pool, input);
        (world, pool)
    }

    fn run(pool: &mut Pool<()>, input: Input<()>) -> Effects<()> {
        let fx = pool.apply(input);
        pool.audit().unwrap();
        fx
    }

    fn admit(world: &World, pool: &mut Pool<()>, tx: &TestTx) -> Admission {
        run(pool, world.admit(tx)).admission.unwrap()
    }

    fn status(pool: &Pool<()>, id: u64) -> Option<(Status, Waits)> {
        pool.get(&tx_hash(id)).map(|info| (info.status, info.waits))
    }

    fn ready(pool: &Pool<()>) -> Vec<TxHash> {
        pool.ready().map(|(hash, _)| hash).collect()
    }

    fn removed(fx: &Effects<()>) -> Vec<(TxHash, Removal)> {
        fx.removed.iter().map(|removed| (removed.hash, removed.reason)).collect()
    }

    #[test]
    fn gap_parks_until_filled_and_inclusion_removes() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        assert_eq!(admit(&world, &mut pool, &TestTx::new(1, ALICE, 1)), Admission::Held);
        assert_eq!(status(&pool, 1), Some((Status::Parked, Waits::NONE)));
        assert_eq!(admit(&world, &mut pool, &TestTx::new(0, ALICE, 0)), Admission::Held);
        assert_eq!(ready(&pool), vec![tx_hash(0), tx_hash(1)]);
        assert_eq!(admit(&world, &mut pool, &TestTx::new(0, ALICE, 0)), Admission::Held);

        let state = AccountState { balance: RICH, nonce: 1, ..Default::default() };
        let input = world.extend(Edits {
            accounts: vec![(ALICE, state)],
            txs: vec![tx_hash(0)],
            ..Default::default()
        });
        let fx = run(&mut pool, input);
        assert_eq!(removed(&fx), vec![(tx_hash(0), Removal::Included)]);
        assert_eq!(ready(&pool), vec![tx_hash(1)]);

        let state = AccountState { balance: RICH, nonce: 2, ..Default::default() };
        let fx = run(
            &mut pool,
            world.extend(Edits { accounts: vec![(ALICE, state)], ..Default::default() }),
        );
        assert_eq!(removed(&fx), vec![(tx_hash(1), Removal::SlotConsumed)]);
        assert!(pool.is_empty());
    }

    #[test]
    fn rewind_restores_the_nonce_and_parks_the_lane() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        admit(&world, &mut pool, &TestTx::new(0, ALICE, 0));
        admit(&world, &mut pool, &TestTx::new(1, ALICE, 1));
        let state = AccountState { balance: RICH, nonce: 1, ..Default::default() };
        run(
            &mut pool,
            world.extend(Edits {
                accounts: vec![(ALICE, state)],
                txs: vec![tx_hash(0)],
                ..Default::default()
            }),
        );
        let fx = run(&mut pool, world.rewind().unwrap());
        assert!(fx.alerts.is_empty());
        assert_eq!(fx.moved, vec![(tx_hash(1), Status::Parked)]);
        assert_eq!(pool.head(), world.head);
        assert_eq!(admit(&world, &mut pool, &TestTx::new(0, ALICE, 0)), Admission::Held);
        assert_eq!(ready(&pool), vec![tx_hash(0), tx_hash(1)]);
    }

    #[test]
    fn funding_sums_every_charge_on_an_account() {
        let (mut world, mut pool) = setup(Config::default(), &[]);
        let cost = U256::from(21_000u64 * 100);
        let state =
            AccountState { balance: cost * U256::from(3) / U256::from(2), ..Default::default() };
        run(
            &mut pool,
            world.extend(Edits { accounts: vec![(ALICE, state)], ..Default::default() }),
        );
        admit(&world, &mut pool, &TestTx::new(0, ALICE, 0));
        admit(&world, &mut pool, &TestTx::new(1, ALICE, 1));
        assert_eq!(ready(&pool), vec![tx_hash(0)]);
        assert!(status(&pool, 1).unwrap().1.contains(Wait::Funds));

        let mut sponsored = TestTx::new(2, BOB, 0);
        sponsored.payer = Some(ALICE);
        run(
            &mut pool,
            world.extend(Edits {
                accounts: vec![(BOB, AccountState { balance: RICH, ..Default::default() })],
                ..Default::default()
            }),
        );
        admit(&world, &mut pool, &sponsored);
        assert!(status(&pool, 2).unwrap().1.contains(Wait::Funds));

        let state = AccountState { balance: cost * U256::from(3), ..Default::default() };
        run(
            &mut pool,
            world.extend(Edits { accounts: vec![(ALICE, state)], ..Default::default() }),
        );
        assert_eq!(pool.ready_len(), 3);
    }

    #[test]
    fn base_fee_parks_and_releases() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        let mut tx = TestTx::new(0, ALICE, 0);
        tx.max_fee = 20;
        admit(&world, &mut pool, &tx);
        assert_eq!(pool.ready_len(), 1);
        let env = Env { base_fee: 30, ..world.env };
        run(&mut pool, world.extend(Edits { env: Some(env), ..Default::default() }));
        assert_eq!(
            status(&pool, 0),
            Some((Status::Parked, Waits::NONE.with(Wait::BelowBaseFee, true)))
        );
        run(&mut pool, Input::Env(Env { base_fee: 15, ..world.env }));
        assert_eq!(pool.ready_len(), 1);
    }

    #[test]
    fn order_is_by_paid_fee_with_lanes_in_nonce_order() {
        let (world, mut pool) = setup(Config::default(), &[ALICE, BOB, CAROL]);
        let mut a0 = TestTx::new(0, ALICE, 0);
        a0.tip = 5;
        let mut a1 = TestTx::new(1, ALICE, 1);
        a1.tip = 50;
        let mut b0 = TestTx::new(2, BOB, 0);
        b0.tip = 20;
        let mut c0 = TestTx::new(3, CAROL, 0);
        c0.tip = 25;
        c0.max_fee = 25;
        for tx in [&a0, &a1, &b0, &c0] {
            admit(&world, &mut pool, tx);
        }
        // Carol pays min(25, 25 - 10) = 15; Alice's lane ranks at its head's 5.
        assert_eq!(ready(&pool), vec![tx_hash(2), tx_hash(3), tx_hash(0), tx_hash(1)]);
    }

    #[test]
    fn replacement_needs_a_bump() {
        let (world, mut pool) = setup(Config::default(), &[ALICE]);
        admit(&world, &mut pool, &TestTx::new(0, ALICE, 0));
        let mut low = TestTx::new(1, ALICE, 0);
        low.max_fee = 105;
        low.tip = 11;
        assert_eq!(admit(&world, &mut pool, &low), Admission::NotNow(NotNow::Underpriced));
        let mut high = TestTx::new(2, ALICE, 0);
        high.max_fee = 110;
        high.tip = 11;
        let fx = run(&mut pool, world.admit(&high));
        assert_eq!(removed(&fx), vec![(tx_hash(0), Removal::Replaced)]);
        assert_eq!(ready(&pool), vec![tx_hash(2)]);
    }

    #[test]
    fn validity_replacement_needs_a_higher_fee_cap_only() {
        let (world, mut pool) = setup(Config::default(), &[ALICE]);
        let cond = Cond { subject: Subject::Balance(ALICE), op: Op::Gt, value: U256::ZERO };
        let mut old = TestTx::new(0, ALICE, 0);
        old.conds = vec![cond];
        admit(&world, &mut pool, &old);
        let mut same = old.clone();
        same.id = 1;
        same.tip = 0;
        assert_eq!(admit(&world, &mut pool, &same), Admission::NotNow(NotNow::Underpriced));
        let mut higher = same.clone();
        higher.id = 2;
        higher.max_fee = 101;
        assert_eq!(admit(&world, &mut pool, &higher), Admission::Held);
    }

    #[test]
    fn eviction_takes_strictly_lower_in_the_same_budget() {
        let config = Config {
            regular: BudgetLimits { max_count: 2, max_bytes: usize::MAX },
            validity: BudgetLimits { max_count: 1, max_bytes: usize::MAX },
            ..Config::default()
        };
        let (world, mut pool) = setup(config, &[ALICE, BOB, CAROL]);
        let mut a = TestTx::new(0, ALICE, 0);
        a.tip = 5;
        let mut b = TestTx::new(1, BOB, 0);
        b.tip = 20;
        admit(&world, &mut pool, &a);
        admit(&world, &mut pool, &b);
        let mut equal = TestTx::new(2, CAROL, 0);
        equal.tip = 5;
        assert_eq!(admit(&world, &mut pool, &equal), Admission::NotNow(NotNow::PoolFull));
        let mut validity = TestTx::new(3, CAROL, 0);
        validity.tip = 90;
        validity.conds =
            vec![Cond { subject: Subject::Balance(CAROL), op: Op::Gt, value: U256::ZERO }];
        assert_eq!(admit(&world, &mut pool, &validity), Admission::Held);
        assert_eq!(pool.len(), 3);
        let mut better = TestTx::new(4, CAROL, 1);
        better.key = U256::from(1);
        better.nonce = 0;
        better.tip = 6;
        let fx = run(&mut pool, world.admit(&better));
        assert_eq!(fx.admission, Some(Admission::Held));
        assert_eq!(removed(&fx), vec![(tx_hash(0), Removal::Evicted)]);
    }

    #[test]
    fn account_cap_lets_a_ready_newcomer_evict_its_own_parked_tail() {
        let config = Config { max_account_txs: 2, ..Config::default() };
        let (world, mut pool) = setup(config, &[ALICE]);
        admit(&world, &mut pool, &TestTx::new(1, ALICE, 1));
        admit(&world, &mut pool, &TestTx::new(2, ALICE, 2));
        assert_eq!(
            admit(&world, &mut pool, &TestTx::new(3, ALICE, 3)),
            Admission::NotNow(NotNow::AccountFull)
        );
        let fx = run(&mut pool, world.admit(&TestTx::new(0, ALICE, 0)));
        assert_eq!(fx.admission, Some(Admission::Held));
        assert_eq!(removed(&fx), vec![(tx_hash(2), Removal::Evicted)]);
        assert_eq!(ready(&pool), vec![tx_hash(0), tx_hash(1)]);
    }

    #[test]
    fn storage_condition_waits_and_flapping_removes() {
        let config = Config { max_flips: 3, ..Config::default() };
        let (mut world, mut pool) = setup(config, &[ALICE]);
        let slot = StorageSlot { address: BOB, slot: U256::from(7) };
        let field = crate::Field::new(8, 8).unwrap();
        let mut tx = TestTx::new(0, ALICE, 0);
        tx.conds = vec![
            Cond { subject: Subject::Storage(slot, field), op: Op::Ge, value: U256::from(2) },
            Cond { subject: Subject::Storage(slot, field), op: Op::Le, value: U256::from(4) },
        ];
        admit(&world, &mut pool, &tx);
        assert!(status(&pool, 0).unwrap().1.contains(Wait::Condition));
        let set = |world: &mut World, value: u64| {
            world.extend(Edits { storage: vec![(slot, U256::from(value))], ..Default::default() })
        };
        // Bits outside the field change nothing.
        let fx = run(&mut pool, set(&mut world, 0xff));
        assert!(fx.moved.is_empty());
        run(&mut pool, set(&mut world, 0x300));
        assert_eq!(pool.ready_len(), 1);
        // From below the range to above it: both conditions flip, the key's verdict stays false
        // then true again, and each key change counts once.
        run(&mut pool, set(&mut world, 0x100));
        run(&mut pool, set(&mut world, 0x500));
        assert_eq!(pool.ready_len(), 0);
        let fx = run(&mut pool, set(&mut world, 0x300));
        assert_eq!(removed(&fx), vec![(tx_hash(0), Removal::Flapping)]);
    }

    #[test]
    fn field_limit_refuses_a_new_field() {
        let config = Config { max_fields_per_slot: 1, ..Config::default() };
        let (world, mut pool) = setup(config, &[ALICE, BOB]);
        let slot = StorageSlot { address: CAROL, slot: U256::ZERO };
        let cond = |offset| Cond {
            subject: Subject::Storage(slot, crate::Field::new(offset, 8).unwrap()),
            op: Op::Eq,
            value: U256::ZERO,
        };
        let mut a = TestTx::new(0, ALICE, 0);
        a.conds = vec![cond(0)];
        let mut b = TestTx::new(1, BOB, 0);
        b.conds = vec![cond(8)];
        assert_eq!(admit(&world, &mut pool, &a), Admission::Held);
        assert_eq!(admit(&world, &mut pool, &b), Admission::NotNow(NotNow::SlotFieldsFull));
        b.conds = vec![cond(0)];
        assert_eq!(admit(&world, &mut pool, &b), Admission::Held);
    }

    #[test]
    fn deadlines_expire_and_stale_checks_are_refused() {
        let config = Config { max_validity_lifetime_ms: 3_000, ..Config::default() };
        let (mut world, mut pool) = setup(config, &[ALICE, BOB]);
        let stale =
            world.check_at(&TestTx::new(9, ALICE, 0), BlockNumHash { number: 0, hash: B256::ZERO });
        assert_eq!(run(&mut pool, Input::Admit(Box::new(stale))).admission, Some(Admission::Stale));
        let mut validity = TestTx::new(0, ALICE, 0);
        validity.conds = vec![Cond { subject: Subject::Number, op: Op::Ge, value: U256::from(3) }];
        admit(&world, &mut pool, &validity);
        let mut once = TestTx::new(1, BOB, 0);
        once.once = Some((B256::repeat_byte(1), world.env.timestamp_ms));
        admit(&world, &mut pool, &once);
        assert_eq!(pool.ready_len(), 1);
        let fx = run(&mut pool, world.extend(Edits::default()));
        assert_eq!(removed(&fx), vec![(tx_hash(1), Removal::Expired)]);
        assert_eq!(pool.ready_len(), 1);
        let fx = run(&mut pool, world.extend(Edits::default()));
        assert_eq!(removed(&fx), vec![(tx_hash(0), Removal::Expired)]);
        once.id = 2;
        assert_eq!(admit(&world, &mut pool, &once), Admission::Final(Final::Expired));
    }

    #[test]
    fn report_parks_until_a_dependency_changes() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        admit(&world, &mut pool, &TestTx::new(0, ALICE, 0));
        let fx = run(&mut pool, Input::Report { parent: world.head.hash, hash: tx_hash(0) });
        assert_eq!(fx.alerts, vec![Alert::Unexplained(tx_hash(0))]);
        assert_eq!(pool.ready_len(), 0);
        run(&mut pool, world.extend(Edits::default()));
        assert_eq!(pool.ready_len(), 0);
        let state = AccountState { balance: RICH - U256::from(1), ..Default::default() };
        run(
            &mut pool,
            world.extend(Edits { accounts: vec![(ALICE, state)], ..Default::default() }),
        );
        assert_eq!(pool.ready_len(), 1);
    }

    #[test]
    fn code_change_removes_for_recheck() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        admit(&world, &mut pool, &TestTx::new(0, ALICE, 0));
        let state =
            AccountState { balance: RICH, code_hash: B256::repeat_byte(7), ..Default::default() };
        let fx = run(
            &mut pool,
            world.extend(Edits { accounts: vec![(ALICE, state)], ..Default::default() }),
        );
        assert_eq!(removed(&fx), vec![(tx_hash(0), Removal::Recheck)]);
    }

    #[test]
    fn rollup_fee_prices_change_funding() {
        let (mut world, mut pool) = setup(Config::default(), &[]);
        let state =
            AccountState { balance: U256::from(21_000u64 * 100 + 500), ..Default::default() };
        run(
            &mut pool,
            world.extend(Edits { accounts: vec![(ALICE, state)], ..Default::default() }),
        );
        let mut tx = TestTx::new(0, ALICE, 0);
        tx.l1_units = 100;
        admit(&world, &mut pool, &tx);
        assert_eq!(pool.ready_len(), 1);
        let prices = crate::Prices {
            l1: crate::Ratio { num: U256::from(10), den: core::num::NonZeroU64::MIN },
            ..crate::Prices::ZERO
        };
        run(&mut pool, Input::Env(Env { prices, ..world.env }));
        assert!(status(&pool, 0).unwrap().1.contains(Wait::Funds));
    }
}
