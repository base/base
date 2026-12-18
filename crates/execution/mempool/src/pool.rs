//! The pool state, its read accessors, and the primitives that add and remove a transaction.

use core::cmp::Reverse;
use std::{collections::VecDeque, sync::Arc};

use alloy_eips::BlockNumHash;
use alloy_primitives::{
    Address, TxHash, U256,
    map::{HashMap, HashSet},
};

use crate::{
    AccountIdx, AccountState, Alert, Arena, Budget, Class, ConditionIndex, ConditionRef,
    Conditional, Config, Effects, EntryId, Env, Facts, Fees, Key, LaneIdx, LaneKey, Newcomer,
    Order, Place, Prices, Reads, Removal, Removed, Standing, Status, Terms, Unmet, Wait, Waits,
    Wakeable,
};

/// One charge of a pooled transaction, with its cost at current prices.
#[derive(Debug, Clone, Copy)]
pub struct LiveCharge {
    /// The charged account.
    pub account: AccountIdx,
    /// Value transferred out of the account.
    pub value: U256,
    /// Cost at the current prices.
    pub cost: U256,
    /// Whether the account's balance does not cover this charge on top of the reservations
    /// before it in funding order: the charges of transactions that can run in the next block
    /// once their lane is. A charge behind a nonce gap is never short.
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
    /// Arrival order, kept from its first entry until it leaves the pool.
    pub(crate) seq: u64,
    pub(crate) charges: Vec<LiveCharge>,
    /// Whether no nonce gap is ahead of it in its lane, so it can execute once those ahead of it
    /// do. Only such transactions can wait for funds.
    pub(crate) contiguous: bool,
    /// The lane prefix through this transaction has no gap, meets the block's fixed
    /// conditions and can pay each charge in isolation. State predicates may still wake.
    pub(crate) reserves: bool,
    /// Its conditions that do not hold, the only truth kept per condition: the conditions
    /// themselves are derived from `tx` ([`Conditional`]).
    pub(crate) unmet: Unmet,
    pub(crate) terms: Terms,
    /// Where it is filed, which holds its status. A new entry is filed Parked until settled.
    pub(crate) place: Place,
}

impl<T> Entry<T> {
    /// The most its charge at `index` can take at `prices`. The charges are those of its facts:
    /// the sender's first, which pays the coinbase tip, and the one that pays the fees last.
    pub fn cost(&self, index: usize, prices: &Prices) -> U256 {
        let pays_fees = index + 1 == self.charges.len();
        self.fees.cost(self.charges[index].value, pays_fees, index == 0, prices)
    }

    /// Its own reasons to wait.
    pub fn waits(&self) -> Waits {
        let mut waits = Waits::NONE;
        if self.unmet.below_base_fee() {
            waits.insert(Wait::BelowBaseFee);
        }
        if self.charges.iter().any(|charge| charge.short) {
            waits.insert(Wait::Funds);
        }
        if self.unmet.waits_on_condition() {
            waits.insert(Wait::Condition);
        }
        waits
    }

    /// Its status.
    pub const fn status(&self) -> Status {
        self.place.class.status()
    }
}

impl<T: Conditional> Entry<T> {
    /// Whether every condition that cannot change during block execution already holds.
    pub fn meets_block_conditions(&self) -> bool {
        self.unmet.is_empty()
            || (!self.unmet.below_base_fee()
                && self
                    .tx
                    .conditions(self.fees.max_fee_per_gas)
                    .enumerate()
                    .all(|(i, c)| !self.unmet.contains(i) || c.key.is_state()))
    }

    /// The first Parked transaction can wake only if it is funded and waiting on state.
    pub fn waits_only_on(&self) -> Option<Unmet> {
        (self.can_follow() && !self.unmet.is_empty()).then_some(self.unmet)
    }

    /// After its predecessors execute, only state predicates can still hold it back.
    pub fn can_follow(&self) -> bool {
        self.reserves && !self.charges.iter().any(|charge| charge.short)
    }
}

/// A lane: transactions in nonce order, the first `ready` of them Ready.
#[derive(Debug)]
pub struct Lane {
    pub(crate) key: LaneKey,
    pub(crate) txs: VecDeque<EntryId>,
    pub(crate) ready: usize,
    /// Its first Parked transaction, if a block's own writes can make it Ready (in order, and
    /// waiting only on predicate conditions on state keys), with the terms and the unmet conditions
    /// its wake record carries. A change of either sends a new record: the record carries the
    /// truth of each condition at the head.
    pub(crate) wakeable: Option<(TxHash, Terms, Unmet)>,
    pub(crate) dirty: bool,
    /// The next nonce of a nonce channel lane: the word at its storage slot, saturated to `u64`,
    /// as the pool follows it from the chain. Zero and never read for the other lanes: an
    /// account nonce lane reads its account, and a one-time id lane has no nonce.
    pub(crate) next_nonce: u64,
}

impl Lane {
    /// Whether a transaction with `nonce` at position `index` follows `next_nonce`, the lane's next
    /// nonce in state, without a gap.
    pub fn in_order(next_nonce: Option<u64>, index: usize, nonce: u64) -> bool {
        next_nonce.is_none_or(|next_nonce| next_nonce.checked_add(index as u64) == Some(nonce))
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
}

/// The pool: every transaction either Ready for the next block or Parked with its reasons.
///
/// Only [`Pool::admit`], [`Pool::reject`], [`Pool::discard`], [`Pool::discard_sender`],
/// [`Pool::discard_all`], [`Pool::extend`], [`Pool::rewind`], [`Pool::set_env`] and
/// [`Pool::resync`] change it. They do no I/O, read no clock and take no
/// lock; the pool is a function of the inputs it applied.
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
    pub(crate) condition_index: ConditionIndex,
    pub(crate) order: Order,
    pub(crate) usage: [Usage; 2],
    pub(crate) next_seq: u64,
    pub(crate) dirty_lanes: Vec<LaneIdx>,
    pub(crate) dirty_accounts: Vec<AccountIdx>,
    /// The lanes whose wakeable transaction is followed, with no nonce gap, by one that can
    /// follow it ([`Entry::can_follow`]): the only lanes [`Pool::successors`] reads.
    pub(crate) followed: HashSet<LaneIdx>,
}

impl<T: Conditional> Pool<T> {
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
            condition_index: ConditionIndex::default(),
            order: Order::new(env.base_fee_per_gas),
            usage: [Usage::default(); 2],
            next_seq: 0,
            dirty_lanes: Vec::new(),
            dirty_accounts: Vec::new(),
            followed: HashSet::default(),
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

    /// The transactions a block can include once it consumes the wakeable nonce of their
    /// lane: those behind it in nonce order with no nonce gap, as long as each can follow
    /// ([`Entry::can_follow`]). Each comes with its standing once Ready at the next block's base
    /// fee and its own unmet conditions, all on state keys. Reads only the lanes that have such
    /// transactions.
    pub fn successors(&self) -> impl Iterator<Item = (Ranked<'_, T>, Unmet)> + '_ {
        let base_fee_per_gas = self.env.base_fee_per_gas;
        self.followed.iter().flat_map(move |lane| {
            let state = &self.lanes[*lane];
            state
                .txs
                .iter()
                .skip(state.ready + 1)
                .map(move |id| &self.entries[*id])
                .take_while(|entry| entry.can_follow())
                .map(move |entry| {
                    let standing = Standing {
                        ready: true,
                        rank: entry.terms.rank(base_fee_per_gas),
                        arrival: Reverse(entry.terms.arrival),
                        nonce: Reverse(entry.nonce),
                    };
                    let ranked =
                        Ranked { hash: entry.hash, tx: &entry.tx, standing, lane: state.key };
                    (ranked, entry.unmet)
                })
        })
    }

    /// Number of Ready transactions.
    pub fn ready_len(&self) -> usize {
        self.order.count(Class::Ready)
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

    /// Marks for recomputation the lanes of the charges on `account` that its balance, moved from
    /// `old_balance`, now covers alone where it did not, or no longer covers: their reservations
    /// change (`Entry::reserves`).
    pub(crate) fn touch_affordability(&mut self, account: AccountIdx, old_balance: U256) {
        let Some(state) = self.accounts.get(account) else { return };
        let balance = state.state.balance;
        for position in 0..state.charged.len() {
            let (id, index) = self.accounts[account].charged[position];
            let entry = &self.entries[id];
            let cost = entry.charges[index as usize].cost;
            if (cost <= old_balance) != (cost <= balance) {
                let lane = entry.lane;
                self.touch_lane(lane);
            }
        }
    }

    /// The pool's value of `key`, falling back to what a check read.
    pub(crate) fn value(&self, key: Key, reads: &Reads, fx: &mut Effects<T>) -> U256 {
        let tracked =
            self.condition_index.value(key).or_else(|| self.env.value(key)).or_else(|| match key {
                Key::Balance(address) => self.account(address).map(|account| account.state.balance),
                Key::Nonce(address) => {
                    self.account(address).map(|account| U256::from(account.state.nonce))
                }
                Key::Storage(slot) => self
                    .lane_ids
                    .get(&LaneKey::Channel(slot))
                    .map(|lane| U256::from(self.lanes[*lane].next_nonce)),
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

    /// The next nonce in state of `lane`: its sender's account nonce, tracked while the lane has a
    /// transaction, which charges it; the word at a nonce channel's storage slot; none for a
    /// one-time id.
    pub(crate) fn lane_next_nonce(&self, lane: &Lane) -> Option<u64> {
        match lane.key {
            LaneKey::Nonce(sender) => Some(self.accounts[self.account_ids[&sender]].state.nonce),
            LaneKey::Channel(_) => Some(lane.next_nonce),
            LaneKey::OneTimeId(_) => None,
        }
    }

    /// Adds a transaction the admission accepted, filed Parked, with `next_nonce` the position
    /// admission found for its lane. A new channel lane starts from it, so a lane a replacement
    /// recreates keeps the pool's value, not the check's. Statuses are derived by
    /// [`Self::settle`].
    pub(crate) fn link(
        &mut self,
        tx: Arc<T>,
        facts: Facts,
        reads: &Reads,
        newcomer: Newcomer,
        next_nonce: Option<u64>,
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
                    next_nonce: match lane_key {
                        LaneKey::Channel(_) => {
                            next_nonce.expect("a nonce channel lane has a next nonce")
                        }
                        LaneKey::Nonce(_) | LaneKey::OneTimeId(_) => 0,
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
                cost: facts.cost(index, &self.env.prices),
                short: false,
            });
        }

        let (hash, size, budget, nonce) =
            (facts.hash(), facts.size(), facts.budget(), facts.replay_slot().nonce());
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
            unmet: newcomer.unmet,
            contiguous: false,
            reserves: false,
            terms,
            place: order.place(budget, Class::Blocked, terms, nonce, id),
        });
        self.order.insert(self.entries[id].place);
        for (index, (condition, value)) in newcomer.conditions.into_iter().enumerate() {
            let reference = ConditionRef { entry: id, index: index as u8 };
            self.condition_index.insert(condition, value, reference);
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
        for (index, condition) in entry.tx.conditions(entry.fees.max_fee_per_gas).enumerate() {
            self.condition_index.remove(condition, ConditionRef { entry: id, index: index as u8 });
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
                self.followed.remove(&entry.lane);
                fx.wake.push((hash, None));
            }
            self.lane_ids.remove(&lane.key);
            self.lanes.remove(entry.lane);
        } else {
            self.touch_lane(entry.lane);
        }
        fx.removed.push(Removed { hash: entry.hash, tx: entry.tx, size: entry.size, reason });
    }
}
