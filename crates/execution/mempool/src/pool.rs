//! The pool state, its read accessors, and the primitives that add and remove a transaction.

use std::{collections::VecDeque, sync::Arc};

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, TxHash, U256, map::HashMap};

use crate::{
    AccountIdx, AccountState, Alert, Arena, Budget, CondRef, Config, Effects, EntryId, Env, Facts,
    Fees, Key, LaneIdx, LaneKey, Newcomer, Order, Place, Predicate, Prices, Reads, Removal,
    Removed, Standing, Status, Terms, Unmet, Wait, Waits, Wakeable, Watches,
};

/// How a condition affects its transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CondKind {
    /// The fee cap against the base fee: waits with [`Wait::BelowBaseFee`].
    BaseFee,
    /// A condition the pool adds (its time window): waits with [`Wait::Condition`].
    Builtin,
    /// A condition the sender wrote: waits with [`Wait::Condition`].
    User,
}

/// One condition of a pooled transaction and whether it holds now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveCond {
    /// The condition.
    pub pred: Predicate,
    /// Its role.
    pub kind: CondKind,
    /// Whether it holds at the current values.
    pub holds: bool,
}

impl LiveCond {
    /// Whether it is a user condition on a state key, which a block's own writes can meet.
    pub fn on_state(&self) -> bool {
        self.kind == CondKind::User && self.pred.key.is_state()
    }

    /// The user conditions on state keys among `conds`, the ones a block's own writes can
    /// change, each with whether it holds.
    pub fn on_state_of(conds: &[Self]) -> impl Iterator<Item = (Predicate, bool)> + '_ {
        conds.iter().filter(|live| live.on_state()).map(|live| (live.pred, live.holds))
    }
}

/// One charge of a pooled transaction, with its cost at current prices.
#[derive(Debug, Clone, Copy)]
pub struct LiveCharge {
    /// The charged account.
    pub account: AccountIdx,
    /// Value transferred out of the account.
    pub value: U256,
    /// Whether the account pays the fees.
    pub pays_fees: bool,
    /// Whether the account is the sender, which pays the coinbase tip.
    pub is_sender: bool,
    /// Cost at the current prices.
    pub cost: U256,
    /// Whether the account's balance does not cover this charge and those before it.
    pub short: bool,
}

impl LiveCharge {
    /// Its cost at `prices`.
    pub fn cost_at(&self, fees: &Fees, prices: &Prices) -> U256 {
        fees.cost(self.value, self.pays_fees, self.is_sender, prices)
    }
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
    /// Arrival order, kept from its first entry until it leaves the pool.
    pub(crate) seq: u64,
    pub(crate) charges: Vec<LiveCharge>,
    /// Shared with the builds that were handed it: a change of truth while one holds them
    /// copies them first.
    pub(crate) conds: Arc<[LiveCond]>,
    pub(crate) below_base_fee: bool,
    pub(crate) unmet: u16,
    pub(crate) short: u8,
    /// Whether a build on the head woke it and left it out. It is not wakeable again until it
    /// has been Ready, so a write that toggles its key does not make every build evaluate it.
    pub(crate) left_out: bool,
    pub(crate) terms: Terms,
    /// Where it is filed, which holds its status. A new entry is filed Parked until settled.
    pub(crate) place: Place,
}

impl<T> Entry<T> {
    /// Its own reasons to wait.
    pub const fn waits(&self) -> Waits {
        let mut waits = Waits::NONE;
        if self.below_base_fee {
            waits.insert(Wait::BelowBaseFee);
        }
        if self.short > 0 {
            waits.insert(Wait::Funds);
        }
        if self.unmet > 0 {
            waits.insert(Wait::Condition);
        }
        waits
    }

    /// Its status.
    pub const fn status(&self) -> Status {
        self.place.status
    }

    /// Its unmet conditions, if it waits on nothing but conditions a block's own writes can
    /// meet: user conditions on state keys, and no build left it out since it was last Ready.
    /// It is filed for waking under the first alone.
    pub fn waits_only_on(&self) -> Option<Unmet> {
        if self.left_out
            || self.waits() != Waits::from(Wait::Condition)
            || !self.conds.iter().all(|live| live.holds || live.on_state())
        {
            return None;
        }
        Some(Unmet::of(&self.conds))
    }
}

/// A lane: transactions in nonce order, the first `ready` of them Ready.
#[derive(Debug)]
pub struct Lane {
    pub(crate) key: LaneKey,
    pub(crate) txs: VecDeque<EntryId>,
    pub(crate) ready: u16,
    /// Its first Parked transaction, if a block's own writes can make it Ready (in order, and
    /// waiting only on user conditions on state keys), with the terms and the unmet conditions
    /// its wake record carries. A change of either sends a new record: the record carries the
    /// truth of each condition at the head.
    pub(crate) wakeable: Option<(TxHash, Terms, Unmet)>,
    pub(crate) dirty: bool,
    /// The next position of a channel lane: the word at its slot, saturated to `u64`, as the
    /// pool follows it from the chain. Zero and never read for the other lanes: an account
    /// nonce lane reads its account, and a one-time lane has no position.
    pub(crate) next: u64,
}

impl Lane {
    /// Whether a transaction with `nonce` at position `index` follows `next`, the lane's next
    /// nonce in state, without a gap.
    pub fn in_order(next: Option<u64>, index: usize, nonce: u64) -> bool {
        next.is_none_or(|next| nonce == next + index as u64)
    }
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
    /// Bytes, as [`Facts::size`](crate::Facts::size) counts them.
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

/// A pooled transaction with its place in the order, as the builder reads it.
#[derive(Debug)]
pub struct Ranked<'a, T> {
    /// Its hash.
    pub hash: TxHash,
    /// The transaction.
    pub tx: &'a Arc<T>,
    /// Where it stands in the order.
    pub standing: Standing,
    /// Its lane.
    pub lane: LaneKey,
    /// Its conditions, each with whether it holds at the head, shared with the pool; `None` for
    /// a regular transaction, which has no user conditions. Its user conditions on state keys
    /// all hold for a Ready transaction, until a write of the block being built changes one.
    pub conds: Option<Arc<[LiveCond]>>,
}

/// The pool: every transaction either Ready for the next block or Parked with its reasons.
///
/// Only [`Pool::admit`], [`Pool::refuse`], [`Pool::extend`], [`Pool::rewind`], [`Pool::set_env`], [`Pool::left_out`] and
/// [`Pool::restart`] change it. They
/// do no I/O, read no clock and take no lock; the pool is a function of the inputs it applied.
#[derive(Debug)]
pub struct Pool<T> {
    pub(crate) config: Config,
    pub(crate) head: BlockNumHash,
    pub(crate) env: Env,
    pub(crate) entries: Arena<EntryId, Entry<T>>,
    pub(crate) by_hash: HashMap<TxHash, EntryId>,
    pub(crate) lanes: Arena<LaneIdx, Lane>,
    pub(crate) lane_ids: HashMap<LaneKey, LaneIdx>,
    pub(crate) accounts: Arena<AccountIdx, Account>,
    pub(crate) account_ids: HashMap<Address, AccountIdx>,
    pub(crate) watches: Watches,
    pub(crate) order: Order,
    pub(crate) usage: [Usage; 2],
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
            next_seq: 0,
            dirty_lanes: Vec::new(),
            dirty_accounts: Vec::new(),
        }
    }

    /// The last applied block.
    pub const fn head(&self) -> BlockNumHash {
        self.head
    }

    /// Environment of the next block.
    pub const fn env(&self) -> &Env {
        &self.env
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

    /// One pooled transaction.
    pub fn get(&self, hash: &TxHash) -> Option<TxInfo<'_, T>> {
        let entry = &self.entries[*self.by_hash.get(hash)?];
        Some(TxInfo { tx: &entry.tx, status: entry.status(), waits: entry.waits() })
    }

    /// Ready transactions, best first. Every lane appears in nonce order.
    pub fn ready(&self) -> impl Iterator<Item = Ranked<'_, T>> + '_ {
        self.order.best().map(|id| self.ranked(id))
    }

    fn ranked(&self, id: EntryId) -> Ranked<'_, T> {
        let entry = &self.entries[id];
        Ranked {
            hash: entry.hash,
            tx: &entry.tx,
            standing: self.order.standing(&entry.place),
            lane: self.lanes[entry.lane].key,
            conds: (entry.budget == Budget::Validity).then(|| Arc::clone(&entry.conds)),
        }
    }

    /// The wake index, recomputed: one record per lane whose first Parked transaction waits
    /// only on conditions on state, filed under its first unmet one. [`Effects::wake`] reports
    /// each change of it; this read audits a copy kept from them.
    pub fn wakeable(&self) -> impl Iterator<Item = Wakeable<T>> + '_ {
        self.lanes.iter().filter_map(|(_, lane)| {
            let (hash, _, unmet) = lane.wakeable?;
            Some(Wakeable::new(&self.entries[self.by_hash[&hash]], lane.key, unmet))
        })
    }

    /// Number of Ready transactions.
    pub fn ready_len(&self) -> usize {
        self.order.count(Status::Ready)
    }

    /// Marks a lane for recomputation at the end of the input.
    pub(crate) fn touch_lane(&mut self, lane: LaneIdx) {
        if let Some(state) = self.lanes.get_mut(lane)
            && !state.dirty
        {
            state.dirty = true;
            self.dirty_lanes.push(lane);
        }
    }

    /// Marks an account for a funding walk at the end of the input.
    pub(crate) fn touch_account(&mut self, account: AccountIdx) {
        if let Some(state) = self.accounts.get_mut(account)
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
                Key::Storage(slot) => self
                    .lane_ids
                    .get(&LaneKey::Channel(slot))
                    .map(|lane| U256::from(self.lanes[*lane].next)),
                _ => None,
            });
        let read = reads.value(key);
        match (tracked, read) {
            (Some(tracked), Some(read)) if tracked != read => {
                fx.alert(Alert::Diverged(key));
                tracked
            }
            (Some(value), _) | (None, Some(value)) => value,
            (None, None) => unreachable!("checked reads cover every state key"),
        }
    }

    pub(crate) fn account(&self, address: Address) -> Option<&Account> {
        self.account_ids.get(&address).map(|id| &self.accounts[*id])
    }

    /// The next nonce in state of `lane`: its sender's account nonce, tracked while the lane
    /// has a transaction, which charges it; the word at a channel's slot; none for a one-time
    /// id.
    pub(crate) fn lane_next(&self, lane: &Lane) -> Option<u64> {
        match lane.key {
            LaneKey::Nonce(sender) => Some(self.accounts[self.account_ids[&sender]].state.nonce),
            LaneKey::Channel(_) => Some(lane.next),
            LaneKey::Once(_) => None,
        }
    }

    /// Adds a transaction the admission accepted, filed Parked, with `next` the position
    /// admission found for its lane. A new channel lane starts from it, so a lane a replacement
    /// recreates keeps the pool's value, not the check's. Statuses are derived by
    /// [`Self::settle`].
    pub(crate) fn link(
        &mut self,
        tx: Arc<T>,
        facts: Facts,
        reads: &Reads,
        newcomer: Newcomer,
        next: Option<u64>,
    ) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let lane_key = facts.lane_key();
        let lane = match self.lane_ids.get(&lane_key) {
            Some(lane) => *lane,
            None => {
                let lane = self.lanes.insert(Lane {
                    key: lane_key,
                    txs: VecDeque::new(),
                    ready: 0,
                    wakeable: None,
                    dirty: false,
                    next: match lane_key {
                        LaneKey::Channel(_) => next.expect("a channel lane has a cursor"),
                        LaneKey::Nonce(_) | LaneKey::Once(_) => 0,
                    },
                });
                self.lane_ids.insert(lane_key, lane);
                lane
            }
        };

        let fees = *facts.fees();
        let mut charges = Vec::with_capacity(facts.charges().len());
        for (index, charge) in facts.charges().iter().enumerate() {
            let account = match self.account_ids.get(&charge.account) {
                Some(account) => *account,
                None => {
                    let state =
                        *reads.account(charge.account).expect("checked reads cover charges");
                    let account = self.accounts.insert(Account {
                        address: charge.account,
                        state,
                        charged: Vec::new(),
                        dirty: false,
                    });
                    self.account_ids.insert(charge.account, account);
                    account
                }
            };
            charges.push(LiveCharge {
                account,
                value: charge.value,
                pays_fees: facts.pays_fees(index),
                is_sender: index == 0,
                cost: facts.cost(index, &self.env.prices),
                short: false,
            });
        }

        let (hash, size, budget, nonce) =
            (facts.hash(), facts.size(), facts.budget(), facts.slot().nonce());
        let terms = Terms::own(&fees, seq);
        let order = &self.order;
        let id = self.entries.insert_with(|id| Entry {
            tx,
            hash,
            size,
            budget,
            fees,
            lane,
            nonce,
            seq,
            charges,
            conds: newcomer.conds.into(),
            below_base_fee: newcomer.below_base_fee,
            unmet: newcomer.unmet,
            short: 0,
            left_out: false,
            terms,
            place: order.place(budget, Status::Parked, terms, nonce, id),
        });
        let entry = &self.entries[id];
        self.order.insert(entry.place);
        for (index, (live, value)) in entry.conds.iter().zip(newcomer.values).enumerate() {
            self.watches.insert(live.pred, value, CondRef { entry: id, index: index as u8 });
        }
        for index in 0..self.entries[id].charges.len() {
            let account = self.entries[id].charges[index].account;
            self.accounts[account].charged.push((id, index as u8));
            self.touch_account(account);
        }
        let txs = &mut self.lanes[lane].txs;
        let position = txs.partition_point(|other| self.entries[*other].nonce < nonce);
        txs.insert(position, id);
        self.touch_lane(lane);
        self.by_hash.insert(hash, id);
        let usage = &mut self.usage[budget.index()];
        usage.count += 1;
        usage.bytes += size as usize;
    }

    /// Removes a transaction for `reason`, from every index. The lanes and accounts it leaves
    /// are settled at the end of the input; a lane it empties leaves the wake index here.
    pub(crate) fn remove(&mut self, id: EntryId, reason: Removal, fx: &mut Effects<T>) {
        let entry = self.entries.remove(id).expect("remove a live entry");
        self.by_hash.remove(&entry.hash);
        let usage = &mut self.usage[entry.budget.index()];
        usage.count -= 1;
        usage.bytes -= entry.size as usize;
        self.order.remove(entry.place);
        for (index, live) in entry.conds.iter().enumerate() {
            self.watches.remove(live.pred, CondRef { entry: id, index: index as u8 });
        }
        for live in &entry.charges {
            let account = &mut self.accounts[live.account];
            account.charged.retain(|(charged, _)| *charged != id);
            if account.charged.is_empty() {
                self.account_ids.remove(&account.address);
                self.accounts.remove(live.account);
            } else {
                self.touch_account(live.account);
            }
        }
        let lane = &mut self.lanes[entry.lane];
        lane.txs.retain(|other| *other != id);
        if lane.txs.is_empty() {
            if let Some((hash, ..)) = lane.wakeable {
                fx.wake.push((hash, None));
            }
            self.lane_ids.remove(&lane.key);
            self.lanes.remove(entry.lane);
        } else {
            self.touch_lane(entry.lane);
        }
        fx.removed.push(Removed { hash: entry.hash, tx: entry.tx, reason });
    }
}

#[cfg(test)]
mod tests {
    use core::num::{NonZeroU64, NonZeroUsize};

    use alloy_primitives::{Address, B256, U256};

    use super::*;
    use crate::{
        Admission, BudgetLimits, COND_BYTES, CodeHash, Cond, Field, Final, NotNow, Op, Ratio,
        StorageSlot, Subject, Wakeable, Window,
        test_utils::{Edits, TestTx, World, tx_hash},
    };

    const ALICE: Address = Address::repeat_byte(0xa1);
    const BOB: Address = Address::repeat_byte(0xb0);
    const CAROL: Address = Address::repeat_byte(0xc0);
    const DAVE: Address = Address::repeat_byte(0xd0);
    const RICH: U256 = U256::from_limbs([u64::MAX, 0, 0, 0]);

    fn funded(world: &mut World, pool: &mut Pool<()>, accounts: &[Address]) {
        let accounts = accounts
            .iter()
            .map(|address| (*address, AccountState { balance: RICH, ..Default::default() }))
            .collect();
        extend(world, pool, Edits { accounts, ..Default::default() });
    }

    fn setup(config: Config, accounts: &[Address]) -> (World, Pool<()>) {
        let mut world = World::new();
        let mut pool = Pool::new(config, world.head, world.env);
        funded(&mut world, &mut pool, accounts);
        (world, pool)
    }

    fn admit_fx(world: &World, pool: &mut Pool<()>, tx: &TestTx) -> (Admission, Effects<()>) {
        let answer = pool.admit(world.check(tx));
        pool.audit().unwrap();
        answer
    }

    fn admit(world: &World, pool: &mut Pool<()>, tx: &TestTx) -> Admission {
        admit_fx(world, pool, tx).0
    }

    fn extend(world: &mut World, pool: &mut Pool<()>, edits: Edits) -> Effects<()> {
        let block = world.extend(edits);
        let fx = pool.extend(&block, world.env);
        pool.audit().unwrap();
        fx
    }

    fn rewind(world: &mut World, pool: &mut Pool<()>) -> Effects<()> {
        let block = world.rewind().unwrap();
        let fx = pool.rewind(&block, world.env);
        pool.audit().unwrap();
        fx
    }

    fn set_env(pool: &mut Pool<()>, env: Env) -> Effects<()> {
        let fx = pool.set_env(env);
        pool.audit().unwrap();
        fx
    }

    fn rich(nonce: u64) -> AccountState {
        AccountState { balance: RICH, nonce, ..Default::default() }
    }

    fn status(pool: &Pool<()>, id: u64) -> Option<(Status, Waits)> {
        pool.get(&tx_hash(id)).map(|info| (info.status, info.waits))
    }

    fn ready(pool: &Pool<()>) -> Vec<TxHash> {
        pool.ready().map(|ranked| ranked.hash).collect()
    }

    fn removed(fx: &Effects<()>) -> Vec<(TxHash, Removal)> {
        fx.removed.iter().map(|removed| (removed.hash, removed.reason)).collect()
    }

    fn accounts(states: &[(Address, AccountState)]) -> Edits {
        Edits { accounts: states.to_vec(), ..Default::default() }
    }

    #[test]
    fn gap_parks_until_filled_and_inclusion_removes() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        assert_eq!(admit(&world, &mut pool, &TestTx::new(1, ALICE, 1)), Admission::Held);
        assert_eq!(status(&pool, 1), Some((Status::Parked, Waits::NONE)));
        assert_eq!(admit(&world, &mut pool, &TestTx::new(0, ALICE, 0)), Admission::Held);
        assert_eq!(ready(&pool), vec![tx_hash(0), tx_hash(1)]);
        assert_eq!(admit(&world, &mut pool, &TestTx::new(0, ALICE, 0)), Admission::Held);

        let edits = Edits { txs: vec![tx_hash(0)], ..accounts(&[(ALICE, rich(1))]) };
        let fx = extend(&mut world, &mut pool, edits);
        assert_eq!(removed(&fx), vec![(tx_hash(0), Removal::Included)]);
        assert_eq!(ready(&pool), vec![tx_hash(1)]);

        let fx = extend(&mut world, &mut pool, accounts(&[(ALICE, rich(2))]));
        assert_eq!(removed(&fx), vec![(tx_hash(1), Removal::SlotConsumed)]);
        assert!(pool.is_empty());
    }

    /// The same transaction sent again is held only with the predicates the pool holds it with:
    /// with others it is refused for now, and the pooled copy keeps its own.
    #[test]
    fn a_resend_with_other_predicates_is_refused_for_now() {
        let (world, mut pool) = setup(Config::default(), &[ALICE]);
        let mut tx = TestTx::new(0, ALICE, 0);
        tx.conds = vec![Cond { subject: Subject::Balance(ALICE), op: Op::Gt, value: U256::ZERO }];
        assert_eq!(admit(&world, &mut pool, &tx), Admission::Held);
        assert_eq!(admit(&world, &mut pool, &tx), Admission::Held);

        let pooled = tx.conds.clone();
        for conds in [
            Vec::new(),
            vec![Cond { subject: Subject::Balance(ALICE), op: Op::Gt, value: U256::from(1) }],
        ] {
            let resend = TestTx { conds, ..tx.clone() };
            assert_eq!(
                admit(&world, &mut pool, &resend),
                Admission::NotNow(NotNow::OtherPredicates)
            );
        }
        assert_eq!(pool.len(), 1);
        assert_eq!(admit(&world, &mut pool, &TestTx { conds: pooled, ..tx }), Admission::Held);
    }

    /// The validity signature binds the predicates as a set, so the same ones in another order
    /// are the same transaction.
    #[test]
    fn a_resend_with_the_same_predicates_in_another_order_is_held() {
        let (world, mut pool) = setup(Config::default(), &[ALICE]);
        let mut tx = TestTx::new(0, ALICE, 0);
        tx.conds = vec![
            Cond { subject: Subject::Balance(ALICE), op: Op::Gt, value: U256::ZERO },
            Cond { subject: Subject::Nonce(ALICE), op: Op::Lt, value: U256::from(5) },
        ];
        assert_eq!(admit(&world, &mut pool, &tx), Admission::Held);

        tx.conds.reverse();
        assert_eq!(admit(&world, &mut pool, &tx), Admission::Held);
        tx.conds.push(tx.conds[0]);
        assert_eq!(admit(&world, &mut pool, &tx), Admission::NotNow(NotNow::OtherPredicates));
    }

    #[test]
    fn rewind_restores_the_nonce_and_parks_the_lane() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        admit(&world, &mut pool, &TestTx::new(0, ALICE, 0));
        admit(&world, &mut pool, &TestTx::new(1, ALICE, 1));
        let edits = Edits { txs: vec![tx_hash(0)], ..accounts(&[(ALICE, rich(1))]) };
        extend(&mut world, &mut pool, edits);
        let fx = rewind(&mut world, &mut pool);
        assert!(fx.alerts.is_empty());
        assert_eq!(fx.moved, vec![(tx_hash(1), Status::Parked)]);
        assert_eq!(pool.head(), world.head);
        assert_eq!(admit(&world, &mut pool, &TestTx::new(0, ALICE, 0)), Admission::Held);
        assert_eq!(ready(&pool), vec![tx_hash(0), tx_hash(1)]);
    }

    #[test]
    fn funding_sums_every_charge_on_an_account() {
        let (mut world, mut pool) = setup(Config::default(), &[BOB]);
        let cost = U256::from(21_000u64 * 100);
        let state =
            AccountState { balance: cost * U256::from(3) / U256::from(2), ..Default::default() };
        extend(&mut world, &mut pool, accounts(&[(ALICE, state)]));
        admit(&world, &mut pool, &TestTx::new(0, ALICE, 0));
        admit(&world, &mut pool, &TestTx::new(1, ALICE, 1));
        assert_eq!(ready(&pool), vec![tx_hash(0)]);
        assert!(status(&pool, 1).unwrap().1.contains(Wait::Funds));

        let mut sponsored = TestTx::new(2, BOB, 0);
        sponsored.sponsor = Some(ALICE);
        admit(&world, &mut pool, &sponsored);
        assert!(status(&pool, 2).unwrap().1.contains(Wait::Funds));

        let state = AccountState { balance: cost * U256::from(3), ..Default::default() };
        extend(&mut world, &mut pool, accounts(&[(ALICE, state)]));
        assert_eq!(pool.ready_len(), 3);
    }

    /// Funds parked only for a shortfall the account's other pooled transactions cause: an
    /// account that cannot pay for a transaction alone refuses it for now.
    #[test]
    fn a_transaction_no_charged_account_can_pay_alone_is_refused_for_now() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        let refused = Admission::NotNow(NotNow::InsufficientFunds);
        assert_eq!(admit(&world, &mut pool, &TestTx::new(0, BOB, 0)), refused);
        let mut sponsored = TestTx::new(1, ALICE, 0);
        sponsored.sponsor = Some(BOB);
        assert_eq!(admit(&world, &mut pool, &sponsored), refused);
        assert!(pool.is_empty());

        let state = AccountState { balance: U256::from(21_000u64 * 100), ..Default::default() };
        extend(&mut world, &mut pool, accounts(&[(BOB, state)]));
        assert_eq!(admit(&world, &mut pool, &TestTx::new(0, BOB, 0)), Admission::Held);
        assert_eq!(admit(&world, &mut pool, &sponsored), Admission::Held);
        assert!(status(&pool, 1).unwrap().1.contains(Wait::Funds));
    }

    #[test]
    fn base_fee_parks_and_releases() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        let mut tx = TestTx::new(0, ALICE, 0);
        tx.max_fee = 20;
        admit(&world, &mut pool, &tx);
        assert_eq!(pool.ready_len(), 1);
        let env = Env { base_fee: 30, ..world.env };
        extend(&mut world, &mut pool, Edits { env: Some(env), ..Default::default() });
        assert_eq!(status(&pool, 0), Some((Status::Parked, Waits::from(Wait::BelowBaseFee))));
        set_env(&mut pool, Env { base_fee: 15, ..world.env });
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

    /// A fee cap under the base fee, however low, parks, and a zero fee cap cannot be replaced
    /// for free.
    #[test]
    fn a_low_fee_cap_parks_and_its_replacement_pays() {
        let (world, mut pool) = setup(Config::default(), &[ALICE]);
        let mut low = TestTx::new(0, ALICE, 0);
        (low.max_fee, low.tip) = (1, 0);
        assert_eq!(admit(&world, &mut pool, &low), Admission::Held);
        assert_eq!(status(&pool, 0), Some((Status::Parked, Waits::from(Wait::BelowBaseFee))));
        let mut zero = TestTx::new(1, ALICE, 0);
        (zero.max_fee, zero.tip) = (0, 0);
        let mut same = zero.clone();
        same.id = 2;
        let (world, mut pool) = setup(Config::default(), &[ALICE]);
        admit(&world, &mut pool, &zero);
        assert_eq!(admit(&world, &mut pool, &same), Admission::NotNow(NotNow::Underpriced));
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
        let (_, fx) = admit_fx(&world, &mut pool, &high);
        assert_eq!(removed(&fx), vec![(tx_hash(0), Removal::Replaced)]);
        assert_eq!(ready(&pool), vec![tx_hash(2)]);
    }

    #[test]
    fn validity_replacement_needs_the_same_bump() {
        let (world, mut pool) = setup(Config::default(), &[ALICE]);
        let old = validity(TestTx::new(0, ALICE, 0), true);
        admit(&world, &mut pool, &old);
        let mut low = old.clone();
        low.id = 1;
        low.max_fee = 101;
        low.tip = 11;
        assert_eq!(admit(&world, &mut pool, &low), Admission::NotNow(NotNow::Underpriced));
        let mut high = low.clone();
        high.id = 2;
        high.max_fee = 110;
        assert_eq!(admit(&world, &mut pool, &high), Admission::Held);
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
        assert_eq!(
            admit(&world, &mut pool, &equal),
            Admission::NotNow(NotNow::PoolFull { min_tip: Some(6) })
        );
        let mut validity = TestTx::new(3, CAROL, 0);
        validity.tip = 90;
        validity.conds =
            vec![Cond { subject: Subject::Balance(CAROL), op: Op::Gt, value: U256::ZERO }];
        assert_eq!(admit(&world, &mut pool, &validity), Admission::Held);
        assert_eq!(pool.len(), 3);
        let mut better = TestTx::new(4, CAROL, 1);
        better.tip = 6;
        let (admission, fx) = admit_fx(&world, &mut pool, &better);
        assert_eq!(admission, Admission::Held);
        assert_eq!(removed(&fx), vec![(tx_hash(0), Removal::Evicted)]);
    }

    /// A full pool makes room for a paying newcomer by evicting the transaction whose fee cap is
    /// below the base fee first: it ranks below every other Parked transaction, even a newer
    /// one, and below every Ready one.
    #[test]
    fn a_full_pool_evicts_below_base_fee_first() {
        let config = Config {
            regular: BudgetLimits { max_count: 3, max_bytes: usize::MAX },
            ..Config::default()
        };
        let (world, mut pool) = setup(config, &[ALICE, BOB, CAROL, DAVE]);
        let mut ready = TestTx::new(0, ALICE, 0);
        ready.tip = 1;
        admit(&world, &mut pool, &ready);
        let mut gapped = TestTx::new(1, BOB, 1);
        gapped.tip = 1;
        admit(&world, &mut pool, &gapped);
        let mut below = TestTx::new(2, CAROL, 0);
        below.max_fee = u128::from(world.env.base_fee) - 1;
        below.tip = 0;
        admit(&world, &mut pool, &below);
        assert_eq!(status(&pool, 2), Some((Status::Parked, Waits::from(Wait::BelowBaseFee))));
        assert_eq!(pool.len(), 3);

        let mut paying = TestTx::new(3, DAVE, 0);
        paying.tip = 2;
        let (admission, fx) = admit_fx(&world, &mut pool, &paying);
        assert_eq!(admission, Admission::Held);
        assert_eq!(removed(&fx), vec![(tx_hash(2), Removal::Evicted)]);
    }

    #[test]
    fn account_cap_lets_a_ready_newcomer_evict_its_own_parked_tail() {
        let config = Config { max_account_txs: NonZeroUsize::new(2).unwrap(), ..Config::default() };
        let (world, mut pool) = setup(config, &[ALICE]);
        admit(&world, &mut pool, &TestTx::new(1, ALICE, 1));
        admit(&world, &mut pool, &TestTx::new(2, ALICE, 2));
        assert_eq!(
            admit(&world, &mut pool, &TestTx::new(3, ALICE, 3)),
            Admission::NotNow(NotNow::AccountFull)
        );
        let (admission, fx) = admit_fx(&world, &mut pool, &TestTx::new(0, ALICE, 0));
        assert_eq!(admission, Admission::Held);
        assert_eq!(removed(&fx), vec![(tx_hash(2), Removal::Evicted)]);
        assert_eq!(ready(&pool), vec![tx_hash(0), tx_hash(1)]);
    }

    #[test]
    fn storage_condition_waits_on_its_field() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        let slot = StorageSlot { address: BOB, slot: U256::from(7) };
        let field = Field::new(8, 8).unwrap();
        let mut tx = TestTx::new(0, ALICE, 0);
        tx.conds = vec![
            Cond { subject: Subject::Storage(slot, field), op: Op::Ge, value: U256::from(2) },
            Cond { subject: Subject::Storage(slot, field), op: Op::Le, value: U256::from(4) },
        ];
        admit(&world, &mut pool, &tx);
        assert!(status(&pool, 0).unwrap().1.contains(Wait::Condition));
        let set = |world: &mut World, pool: &mut Pool<()>, value: u64| {
            let edits = Edits { storage: vec![(slot, U256::from(value))], ..Default::default() };
            extend(world, pool, edits)
        };
        // Bits outside the field change nothing.
        let fx = set(&mut world, &mut pool, 0xff);
        assert!(fx.moved.is_empty());
        set(&mut world, &mut pool, 0x300);
        assert_eq!(pool.ready_len(), 1);
        set(&mut world, &mut pool, 0x100);
        assert_eq!(pool.ready_len(), 0);
        // From below the range to above it: both conditions flip, and it still waits.
        let fx = set(&mut world, &mut pool, 0x500);
        assert!(fx.removed.is_empty() && fx.moved.is_empty());
        set(&mut world, &mut pool, 0x400);
        assert_eq!(pool.ready_len(), 1);
    }

    #[test]
    fn deadlines_expire_and_stale_checks_are_refused() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE, BOB]);
        let stale =
            world.check_at(&TestTx::new(9, ALICE, 0), BlockNumHash { number: 0, hash: B256::ZERO });
        assert_eq!(pool.admit(stale).0, Admission::Stale);
        let mut validity = TestTx::new(0, ALICE, 0);
        let number = |op| Cond { subject: Subject::Number, op, value: U256::from(3) };
        validity.conds = vec![number(Op::Ge), number(Op::Le)];
        admit(&world, &mut pool, &validity);
        let mut once = TestTx::new(1, BOB, 0);
        once.once = Some(B256::repeat_byte(1));
        once.window = Window { first_ms: 0, last_ms: world.env.timestamp_ms };
        admit(&world, &mut pool, &once);
        assert_eq!(pool.ready_len(), 1);
        let fx = extend(&mut world, &mut pool, Edits::default());
        assert_eq!(removed(&fx), vec![(tx_hash(1), Removal::Expired)]);
        assert_eq!(pool.ready_len(), 1);
        let fx = extend(&mut world, &mut pool, Edits::default());
        assert_eq!(removed(&fx), vec![(tx_hash(0), Removal::Expired)]);
        once.id = 2;
        assert_eq!(admit(&world, &mut pool, &once), Admission::Final(Final::Expired));
    }

    #[test]
    fn window_waits_for_its_start_in_the_regular_budget() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        let mut tx = TestTx::new(0, ALICE, 0);
        let start = world.env.timestamp_ms + 2_000;
        tx.window = Window { first_ms: start, last_ms: start + 2_000 };
        assert_eq!(admit(&world, &mut pool, &tx), Admission::Held);
        assert_eq!(pool.usage(Budget::Regular).count, 1);
        assert_eq!(status(&pool, 0), Some((Status::Parked, Waits::from(Wait::Condition))));
        extend(&mut world, &mut pool, Edits::default());
        assert_eq!(ready(&pool), vec![tx_hash(0)]);
        extend(&mut world, &mut pool, Edits::default());
        let fx = extend(&mut world, &mut pool, Edits::default());
        assert_eq!(removed(&fx), vec![(tx_hash(0), Removal::Expired)]);
    }

    /// A change of a sender's code drops its transactions to be checked again; a sponsor's code
    /// change leaves the transactions it pays for as they are.
    #[test]
    fn a_sender_code_change_drops_its_transactions_to_check_again() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE, BOB]);
        let mut sponsored = TestTx::new(0, BOB, 0);
        sponsored.sponsor = Some(ALICE);
        for tx in [sponsored, TestTx::new(1, ALICE, 0), TestTx::new(2, ALICE, 1)] {
            admit(&world, &mut pool, &tx);
        }
        let code = CodeHash::new(B256::repeat_byte(7));
        let fx = extend(
            &mut world,
            &mut pool,
            accounts(&[(ALICE, AccountState { code_hash: code, ..rich(0) })]),
        );
        let resync = [(tx_hash(1), Removal::Resync), (tx_hash(2), Removal::Resync)];
        assert_eq!(sorted_removed(&fx), resync);
        assert_eq!(ready(&pool), vec![tx_hash(0)]);

        let (admission, fx) = admit_fx(&world, &mut pool, &TestTx::new(1, ALICE, 0));
        assert_eq!(admission, Admission::Held);
        assert!(fx.added.is_some(), "it returns as a new arrival");
    }

    /// A restart drops every transaction for a resync and leaves an empty pool at the new head.
    #[test]
    fn restart_drops_everything_at_the_new_head() {
        let (world, mut pool) = setup(Config::default(), &[ALICE, BOB]);
        for tx in [TestTx::new(0, ALICE, 0), TestTx::new(1, ALICE, 1), TestTx::new(2, BOB, 3)] {
            admit(&world, &mut pool, &tx);
        }
        let head = BlockNumHash { number: 90, hash: B256::repeat_byte(9) };
        let env = Env { number: 91, base_fee: 20, ..world.env };
        let fx = pool.restart(head, env);
        pool.audit().unwrap();
        let mut removed = removed(&fx);
        removed.sort();
        let mut expected: Vec<_> = (0..3).map(|id| (tx_hash(id), Removal::Resync)).collect();
        expected.sort();
        assert_eq!(removed, expected);
        assert!(pool.is_empty());
        assert_eq!(pool.head(), head);
        assert_eq!(*pool.env(), env);
    }

    fn sorted_removed(fx: &Effects<()>) -> Vec<(TxHash, Removal)> {
        let mut removed = removed(fx);
        removed.sort();
        removed
    }

    fn validity(mut tx: TestTx, holds: bool) -> TestTx {
        let op = if holds { Op::Gt } else { Op::Eq };
        tx.conds = vec![Cond { subject: Subject::Balance(tx.sender), op, value: U256::ZERO }];
        tx
    }

    #[test]
    fn eviction_takes_a_lane_suffix_across_budgets() {
        let config = Config {
            regular: BudgetLimits { max_count: 2, max_bytes: usize::MAX },
            max_eviction_scan: 2,
            ..Config::default()
        };
        let (world, mut pool) = setup(config, &[ALICE, BOB, CAROL]);
        // Each regular head is followed by a validity transaction that waits, so no regular
        // entry is a lane tail.
        for (id, sender, tip) in [(0, ALICE, 1), (2, BOB, 2)] {
            let mut head = TestTx::new(id, sender, 0);
            head.tip = tip;
            admit(&world, &mut pool, &head);
            admit(&world, &mut pool, &validity(TestTx::new(id + 1, sender, 1), false));
        }
        let mut newcomer = TestTx::new(4, CAROL, 0);
        newcomer.tip = 50;
        let (admission, fx) = admit_fx(&world, &mut pool, &newcomer);
        assert_eq!(admission, Admission::Held);
        assert_eq!(
            sorted_removed(&fx),
            vec![(tx_hash(0), Removal::Evicted), (tx_hash(1), Removal::Evicted)]
        );
    }

    /// A refusal for a full budget names one above the rank of the transaction that stopped the
    /// scan. When evicting that one makes room, a tip one under it is refused the same way and
    /// the tip is admitted. A newcomer behind a lower-ranked transaction of its lane gets none.
    #[test]
    fn a_full_pool_names_the_tip_that_makes_room() {
        let config = Config {
            regular: BudgetLimits { max_count: 2, max_bytes: usize::MAX },
            ..Config::default()
        };
        let (world, mut pool) = setup(config, &[ALICE, BOB, CAROL]);
        for (id, sender, tip) in [(0, ALICE, 5), (1, BOB, 20)] {
            let mut tx = TestTx::new(id, sender, 0);
            tx.tip = tip;
            admit(&world, &mut pool, &tx);
        }
        let attempt = |pool: &mut Pool<()>, id, max_fee, tip| {
            let mut tx = TestTx::new(id, CAROL, 0);
            tx.max_fee = max_fee;
            tx.tip = tip;
            admit_fx(&world, pool, &tx)
        };
        let full = |min_tip| Admission::NotNow(NotNow::PoolFull { min_tip: Some(min_tip) });
        assert_eq!(attempt(&mut pool, 2, 100, 3).0, full(6));
        // A fee cap 5 above the base fee of 10 caps the effective tip at 5.
        assert_eq!(attempt(&mut pool, 3, 15, 15).0, full(6));
        let (admission, fx) = attempt(&mut pool, 4, 16, 6);
        assert_eq!(admission, Admission::Held);
        assert_eq!(removed(&fx), vec![(tx_hash(0), Removal::Evicted)]);

        // A newcomer that needs two victims' room meets a higher floor at the first one.
        let bytes = Config {
            regular: BudgetLimits { max_count: usize::MAX, max_bytes: 200 },
            ..Config::default()
        };
        let (world, mut pool) = setup(bytes, &[ALICE, BOB, CAROL]);
        for (id, sender, tip) in [(0, ALICE, 5), (1, BOB, 7)] {
            let mut tx = TestTx::new(id, sender, 0);
            tx.tip = tip;
            admit(&world, &mut pool, &tx);
        }
        let mut large = TestTx::new(2, CAROL, 0);
        large.size = 200;
        for (tip, answer) in [(3, full(6)), (6, full(8)), (8, Admission::Held)] {
            large.tip = tip;
            large.id += 1;
            assert_eq!(admit(&world, &mut pool, &large), answer, "tip {tip}");
        }

        let (world, mut pool) = setup(config, &[ALICE, CAROL]);
        let mut low = TestTx::new(0, CAROL, 0);
        low.tip = 1;
        admit(&world, &mut pool, &low);
        let mut other = TestTx::new(1, ALICE, 0);
        other.tip = 5;
        admit(&world, &mut pool, &other);
        let mut next = TestTx::new(2, CAROL, 1);
        next.tip = 50;
        assert_eq!(
            admit(&world, &mut pool, &next),
            Admission::NotNow(NotNow::PoolFull { min_tip: None })
        );
    }

    /// A budget full of a transaction whose fee cap is below the base fee sets a floor no tip
    /// names: a newcomer that ranks lower is refused without one.
    #[test]
    fn a_full_pool_below_the_base_fee_names_no_tip() {
        let config = Config {
            regular: BudgetLimits { max_count: 1, max_bytes: usize::MAX },
            ..Config::default()
        };
        let (world, mut pool) = setup(config, &[ALICE, CAROL]);
        let base_fee = u128::from(world.env.base_fee);
        let mut bottom = TestTx::new(0, ALICE, 0);
        (bottom.max_fee, bottom.tip) = (base_fee - 2, 1);
        assert_eq!(admit(&world, &mut pool, &bottom), Admission::Held);
        let mut newcomer = TestTx::new(1, CAROL, 0);
        (newcomer.max_fee, newcomer.tip) = (base_fee - 3, 1);
        assert_eq!(
            admit(&world, &mut pool, &newcomer),
            Admission::NotNow(NotNow::PoolFull { min_tip: None })
        );
    }

    /// A newcomer Parked by its fee cap alone gets no floor: with its cap raised to the base
    /// fee it is Ready and passes a Parked transaction of any tip.
    #[test]
    fn a_newcomer_below_the_base_fee_names_no_tip() {
        let config = Config {
            regular: BudgetLimits { max_count: 1, max_bytes: usize::MAX },
            ..Config::default()
        };
        let (world, mut pool) = setup(config, &[ALICE, CAROL]);
        let base_fee = u128::from(world.env.base_fee);
        // Parked behind the gap at Alice's nonce 0.
        let mut gapped = TestTx::new(0, ALICE, 1);
        gapped.tip = 5;
        assert_eq!(admit(&world, &mut pool, &gapped), Admission::Held);
        let mut newcomer = TestTx::new(1, CAROL, 0);
        (newcomer.max_fee, newcomer.tip) = (base_fee - 1, 1);
        assert_eq!(
            admit(&world, &mut pool, &newcomer),
            Admission::NotNow(NotNow::PoolFull { min_tip: None })
        );
        let mut raised = TestTx::new(2, CAROL, 0);
        (raised.max_fee, raised.tip) = (base_fee + 1, 1);
        assert_eq!(admit(&world, &mut pool, &raised), Admission::Held);
    }

    #[test]
    fn lane_suffixes_count_toward_the_eviction_scan() {
        let attempt = |max_eviction_scan| {
            let config = Config {
                regular: BudgetLimits { max_count: 1, max_bytes: usize::MAX },
                max_eviction_scan,
                ..Config::default()
            };
            let (world, mut pool) = setup(config, &[ALICE, CAROL]);
            admit(&world, &mut pool, &TestTx::new(0, ALICE, 0));
            for nonce in 1..3 {
                admit(&world, &mut pool, &validity(TestTx::new(nonce, ALICE, nonce), false));
            }
            let mut newcomer = TestTx::new(9, CAROL, 0);
            newcomer.tip = 50;
            admit_fx(&world, &mut pool, &newcomer).0
        };
        // Freeing Alice's head takes her three transactions: three steps.
        assert_eq!(attempt(2), Admission::NotNow(NotNow::PoolFull { min_tip: None }));
        assert_eq!(attempt(3), Admission::Held);
    }

    #[test]
    fn account_cap_eviction_takes_the_victim_lane_suffix() {
        let config = Config { max_account_txs: NonZeroUsize::new(2).unwrap(), ..Config::default() };
        let (world, mut pool) = setup(config, &[ALICE, BOB, CAROL]);
        // Alice sponsors Bob's nonce 0, which waits below the base fee; Bob's nonce 1 waits
        // behind it. Alice's own Ready transaction brings her to the cap.
        let mut sponsored = TestTx::new(0, BOB, 0);
        sponsored.sponsor = Some(ALICE);
        sponsored.max_fee = 1;
        sponsored.tip = 0;
        admit(&world, &mut pool, &sponsored);
        admit(&world, &mut pool, &TestTx::new(1, BOB, 1));
        admit(&world, &mut pool, &TestTx::new(3, ALICE, 0));
        let mut newcomer = TestTx::new(2, CAROL, 0);
        newcomer.sponsor = Some(ALICE);
        let (admission, fx) = admit_fx(&world, &mut pool, &newcomer);
        assert_eq!(admission, Admission::Held);
        assert_eq!(
            sorted_removed(&fx),
            vec![(tx_hash(0), Removal::Evicted), (tx_hash(1), Removal::Evicted)]
        );
    }

    /// Contradictory bounds on one value are not refused: the transaction parks and leaves at
    /// its block bound, like any other that never becomes Ready.
    #[test]
    fn contradictory_bounds_park_until_the_block_bound() {
        let (world, mut pool) = setup(Config::default(), &[ALICE]);
        let x = Subject::Storage(StorageSlot { address: BOB, slot: U256::ZERO }, Field::FULL);
        let cond = |subject, op, value: u64| Cond { subject, op, value: U256::from(value) };
        let mut tx = TestTx::new(0, ALICE, 0);
        tx.conds = vec![cond(x, Op::Ge, 5), cond(x, Op::Le, 3), cond(Subject::Number, Op::Le, 20)];
        assert_eq!(admit(&world, &mut pool, &tx), Admission::Held);
        assert_eq!(status(&pool, 0).unwrap().0, Status::Parked);
        let fx = set_env(&mut pool, Env { number: 21, ..world.env });
        assert_eq!(removed(&fx), vec![(tx_hash(0), Removal::Expired)]);
    }

    /// The cap counts every transaction charging an account, as sender or as sponsor: one cap
    /// bounds the work of the account's events whatever its role.
    #[test]
    fn the_account_cap_counts_every_role() {
        let config = Config { max_account_txs: NonZeroUsize::new(3).unwrap(), ..Config::default() };
        let (world, mut pool) = setup(config, &[ALICE, BOB, CAROL, DAVE]);
        for (id, sender) in [BOB, CAROL].into_iter().enumerate() {
            let mut tx = TestTx::new(id as u64, sender, 0);
            tx.sponsor = Some(ALICE);
            assert_eq!(admit(&world, &mut pool, &tx), Admission::Held, "sponsored {id}");
        }
        assert_eq!(admit(&world, &mut pool, &TestTx::new(2, ALICE, 0)), Admission::Held);
        // Every transaction charging Alice is Ready: nothing to evict.
        let gapped = TestTx::new(3, ALICE, 2);
        assert_eq!(admit(&world, &mut pool, &gapped), Admission::NotNow(NotNow::AccountFull));
        let mut sponsored = TestTx::new(4, DAVE, 0);
        sponsored.sponsor = Some(ALICE);
        assert_eq!(admit(&world, &mut pool, &sponsored), Admission::NotNow(NotNow::AccountFull));
    }

    #[test]
    fn account_cap_eviction_spares_the_newcomer_lane() {
        let config = Config { max_account_txs: NonZeroUsize::new(3).unwrap(), ..Config::default() };
        let (world, mut pool) = setup(config, &[ALICE]);
        admit(&world, &mut pool, &TestTx::new(0, ALICE, 0));
        // Alice's nonce 2 waits on the gap that the newcomer fills.
        admit(&world, &mut pool, &TestTx::new(2, ALICE, 2));
        // A one-time transaction of hers, in a lane of its own, that waits on its condition but
        // ranks above her nonce 2.
        let mut once = validity(TestTx::new(3, ALICE, 0), false);
        once.once = Some(B256::repeat_byte(3));
        once.window = Window { first_ms: 0, last_ms: world.env.timestamp_ms + 10_000 };
        once.tip = 50;
        admit(&world, &mut pool, &once);
        let (admission, fx) = admit_fx(&world, &mut pool, &TestTx::new(1, ALICE, 1));
        assert_eq!(admission, Admission::Held);
        assert_eq!(removed(&fx), vec![(tx_hash(3), Removal::Evicted)]);
        assert_eq!(ready(&pool), vec![tx_hash(0), tx_hash(1), tx_hash(2)]);
    }

    #[test]
    fn account_divergence_names_the_value_that_differs() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        admit(&world, &mut pool, &TestTx::new(0, ALICE, 0));
        let mut block = (*world.extend(accounts(&[(ALICE, rich(0))]))).clone();
        block.changes.accounts[0].1.before.nonce = 5;
        let fx = pool.extend(&block, world.env);
        assert_eq!(fx.alerts, vec![Alert::Diverged(Key::Nonce(ALICE))]);
    }

    #[test]
    fn rollup_fee_prices_change_funding() {
        let (mut world, mut pool) = setup(Config::default(), &[]);
        let state =
            AccountState { balance: U256::from(21_000u64 * 100 + 500), ..Default::default() };
        extend(&mut world, &mut pool, accounts(&[(ALICE, state)]));
        let mut tx = TestTx::new(0, ALICE, 0);
        tx.l1_units = 100;
        admit(&world, &mut pool, &tx);
        assert_eq!(pool.ready_len(), 1);
        let prices =
            Prices { l1: Ratio { num: U256::from(10), den: NonZeroU64::MIN }, ..Prices::ZERO };
        set_env(&mut pool, Env { prices, ..world.env });
        assert!(status(&pool, 0).unwrap().1.contains(Wait::Funds));
    }

    /// Funding sums the L1 data fee of every transaction charging an account, not only the
    /// gas: two nonces each affordable alone, whose gas the balance covers together but not
    /// their L1 data fees, leave the second one waiting for funds.
    #[test]
    fn funding_sums_the_rollup_fees_of_every_charge() {
        let mut world = World::new();
        world.env.prices =
            Prices { l1: Ratio { num: U256::from(10), den: NonZeroU64::MIN }, ..Prices::ZERO };
        let mut pool = Pool::new(Config::default(), world.head, world.env);
        let gas_cost = U256::from(21_000u64 * 100);
        let l1_fee = U256::from(100u64 * 10);
        let balance = gas_cost * U256::from(2) + l1_fee + l1_fee / U256::from(2);
        let state = AccountState { balance, ..Default::default() };
        extend(&mut world, &mut pool, accounts(&[(ALICE, state)]));
        for nonce in 0..2 {
            let mut tx = TestTx::new(nonce, ALICE, nonce);
            tx.l1_units = 100;
            assert_eq!(admit(&world, &mut pool, &tx), Admission::Held);
        }
        assert_eq!(ready(&pool), vec![tx_hash(0)]);
        assert!(status(&pool, 1).unwrap().1.contains(Wait::Funds));
    }

    /// A replacement is funded once the transaction it replaces no longer charges the sponsor,
    /// and against every other transaction the sponsor pays for.
    #[test]
    fn a_sponsored_replacement_is_funded_after_its_own_release() {
        for (replacement_fee, funded) in [(40, true), (50, false)] {
            let (mut world, mut pool) = setup(Config::default(), &[]);
            let state = AccountState { balance: U256::from(21_000u64 * 100), ..Default::default() };
            extend(&mut world, &mut pool, accounts(&[(BOB, state)]));
            let sponsored = |id, sender, max_fee, tip| {
                let mut tx = TestTx::new(id, sender, 0);
                (tx.sponsor, tx.max_fee, tx.tip) = (Some(BOB), max_fee, tip);
                tx
            };
            assert_eq!(admit(&world, &mut pool, &sponsored(0, ALICE, 60, 10)), Admission::Held);
            assert_eq!(admit(&world, &mut pool, &sponsored(1, CAROL, 30, 10)), Admission::Held);

            let replacement = sponsored(2, CAROL, replacement_fee, 20);
            let (admission, fx) = admit_fx(&world, &mut pool, &replacement);
            assert_eq!(admission, Admission::Held);
            assert_eq!(removed(&fx), vec![(tx_hash(1), Removal::Replaced)]);
            let waits = status(&pool, 2).unwrap().1;
            assert_eq!(!waits.contains(Wait::Funds), funded, "fee {replacement_fee}");
        }
    }

    /// Only the first Parked transaction of a lane, waiting only on user conditions on state
    /// keys, can be woken by a block's writes. It is filed under its first unmet condition, and
    /// moves to the next once a block meets that one.
    #[test]
    fn wakeable_lists_lane_heads_waiting_only_on_state_conditions() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE, BOB, CAROL, DAVE]);
        let slot = StorageSlot { address: BOB, slot: U256::from(7) };
        let on_slot =
            Cond { subject: Subject::Storage(slot, Field::FULL), op: Op::Eq, value: U256::from(1) };
        let other = StorageSlot { address: BOB, slot: U256::from(8) };
        let on_other = Cond {
            subject: Subject::Storage(other, Field::FULL),
            op: Op::Eq,
            value: U256::from(1),
        };
        let mut waiting = TestTx::new(0, ALICE, 0);
        waiting.conds = vec![on_slot];
        let mut behind = TestTx::new(1, ALICE, 1);
        behind.conds = vec![on_slot];
        let mut later = TestTx::new(2, BOB, 0);
        later.conds = vec![Cond { subject: Subject::Number, op: Op::Ge, value: U256::from(1_000) }];
        let mut gapped = TestTx::new(3, CAROL, 1);
        gapped.conds = vec![on_slot];
        let mut two = TestTx::new(4, DAVE, 0);
        two.conds = vec![on_slot, on_other];
        let mut wake: HashMap<TxHash, Arc<Wakeable<()>>> = HashMap::default();
        let mut fold = |fx: Effects<()>| {
            for (hash, record) in fx.wake {
                match record {
                    Some(record) => wake.insert(hash, record),
                    None => wake.remove(&hash),
                };
            }
            let mut listed = wake.keys().copied().collect::<Vec<_>>();
            listed.sort();
            listed
        };
        let mut listed = Vec::new();
        for tx in [&waiting, &behind, &later, &gapped, &two] {
            let (admission, fx) = admit_fx(&world, &mut pool, tx);
            assert_eq!(admission, Admission::Held);
            listed = fold(fx);
        }
        assert_eq!(listed, vec![tx_hash(0), tx_hash(4)]);
        let waits_on = pool.wakeable().map(|wakeable| wakeable.waits_on.key).collect::<Vec<_>>();
        assert_eq!(waits_on, vec![Key::Storage(slot); 2]);

        let edits = Edits { storage: vec![(slot, U256::from(1))], ..Default::default() };
        let listed = fold(extend(&mut world, &mut pool, edits));
        assert_eq!(ready(&pool), vec![tx_hash(0), tx_hash(1)]);
        assert_eq!(listed, vec![tx_hash(4)]);
        let waits_on = pool.wakeable().map(|wakeable| wakeable.waits_on.key).collect::<Vec<_>>();
        assert_eq!(waits_on, vec![Key::Storage(other)]);
    }

    /// A transaction's size counts its conditions: a validity budget with room for three
    /// transactions with one condition each holds one transaction of the same encoding with 64.
    #[test]
    fn a_transaction_size_counts_its_conditions() {
        let condition = |slot: u64| Cond {
            subject: Subject::Storage(
                StorageSlot { address: BOB, slot: U256::from(slot) },
                Field::FULL,
            ),
            op: Op::Eq,
            value: U256::ONE,
        };
        let validity = BudgetLimits { max_count: 100, max_bytes: 3 * (100 + COND_BYTES as usize) };
        let config = Config { validity, ..Config::default() };
        let (world, mut pool) = setup(config, &[ALICE, BOB]);
        for nonce in 0..3 {
            let mut tx = TestTx::new(nonce, ALICE, nonce);
            tx.conds = vec![condition(0)];
            assert_eq!(admit(&world, &mut pool, &tx), Admission::Held);
        }
        assert_eq!(pool.usage(Budget::Validity).bytes, validity.max_bytes);

        let (world, mut pool) = setup(config, &[ALICE, BOB]);
        let mut many = TestTx::new(0, ALICE, 0);
        many.conds = (0..64).map(condition).collect();
        assert_eq!(
            admit(&world, &mut pool, &many),
            Admission::NotNow(NotNow::PoolFull { min_tip: None })
        );
    }

    /// A woken transaction a build left out is not wakeable again until it has been Ready at a
    /// head, however its key moves; once Ready and Parked again, it is wakeable again. A report
    /// on another parent changes nothing.
    #[test]
    fn a_transaction_left_out_waits_to_be_ready_before_it_wakes_again() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        let slot = StorageSlot { address: BOB, slot: U256::from(7) };
        let set = |world: &mut World, pool: &mut Pool<()>, value: u64| {
            let edits = Edits { storage: vec![(slot, U256::from(value))], ..Default::default() };
            extend(world, pool, edits)
        };
        let mut tx = TestTx::new(0, ALICE, 0);
        tx.conds = vec![Cond {
            subject: Subject::Storage(slot, Field::FULL),
            op: Op::Eq,
            value: U256::ONE,
        }];
        admit(&world, &mut pool, &tx);
        assert_eq!(pool.wakeable().count(), 1);

        pool.left_out(B256::repeat_byte(5), tx_hash(0));
        assert_eq!(pool.wakeable().count(), 1, "a report on another parent is ignored");
        let fx = pool.left_out(world.head.hash, tx_hash(0));
        pool.audit().unwrap();
        assert_eq!(fx.wake.len(), 1);
        assert!(fx.wake[0].1.is_none(), "it leaves the wake index");
        for value in [2, 0, 3, 0] {
            assert!(set(&mut world, &mut pool, value).wake.is_empty());
            assert_eq!(pool.wakeable().count(), 0);
        }

        set(&mut world, &mut pool, 1);
        assert_eq!(status(&pool, 0).unwrap().0, Status::Ready);
        let fx = set(&mut world, &mut pool, 0);
        assert_eq!(status(&pool, 0).unwrap().0, Status::Parked);
        assert!(fx.wake.iter().any(|(hash, record)| *hash == tx_hash(0) && record.is_some()));
        assert_eq!(pool.wakeable().count(), 1);
    }

    /// A wake record carries the truth of each condition at the head, so a block that makes one
    /// condition true and another false sends a new record, even though the first unmet
    /// condition stays the same.
    #[test]
    fn a_wake_record_follows_the_truth_of_each_condition() {
        let (mut world, mut pool) = setup(Config::default(), &[ALICE]);
        let slots = [7u64, 8, 9].map(|slot| StorageSlot { address: BOB, slot: U256::from(slot) });
        let equals = |slot: StorageSlot, value: u64| Cond {
            subject: Subject::Storage(slot, Field::FULL),
            op: Op::Eq,
            value: U256::from(value),
        };
        let mut tx = TestTx::new(0, ALICE, 0);
        tx.conds = vec![equals(slots[0], 1), equals(slots[1], 0), equals(slots[2], 1)];
        let (_, fx) = admit_fx(&world, &mut pool, &tx);
        let record = fx.wake[0].1.as_ref().expect("it is wakeable");
        let flags = record.preds().map(|(_, holds)| holds).collect::<Vec<_>>();
        assert_eq!(flags, [false, true, false]);

        let edits = Edits {
            storage: vec![(slots[1], U256::from(5)), (slots[2], U256::from(1))],
            ..Default::default()
        };
        let fx = extend(&mut world, &mut pool, edits);
        let record = fx.wake.last().and_then(|(_, record)| record.as_ref()).expect("a new record");
        assert_eq!(record.waits_on.key, Key::Storage(slots[0]));
        let flags = record.preds().map(|(_, holds)| holds).collect::<Vec<_>>();
        assert_eq!(flags, [false, false, true]);
    }
}
