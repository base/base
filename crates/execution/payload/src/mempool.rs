//! Building a block from the new mempool: the Ready transactions at the parent, best first,
//! merged with the Parked transactions the block's own writes make Ready.

use std::{
    collections::{BinaryHeap, HashSet, VecDeque},
    iter::Peekable,
    sync::Arc,
    time::{Duration, Instant},
    vec,
};

use alloy_consensus::{Transaction, transaction::Recovered};
use alloy_evm::{
    Evm as AlloyEvm, InvalidTxError,
    block::{CommitChanges, TxResult},
};
use alloy_primitives::{Address, B256, TxHash, U256, map::HashMap};
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::{BasePooledTransaction, CoinbaseTip, DepositReceiptExt, Predeploys};
use base_common_evm::{BaseSpecId, BaseTime, L1BlockInfo, MeteredGas};
use base_common_flz::tx_estimated_size_fjord_bytes;
use base_execution_base_tx::{IntrinsicGas, TxBaseGasSchedule};
use base_mempool::{Condition, Conditional, Key, LaneKey, Standing, StorageSlot, Thresholds};
use base_mempool_actor::{BuildAttributes, BuildView, Candidate, KeyWakeables, Mempool, Report};
use reth_evm::{
    ConfigureEvm, Database,
    execute::{BlockBuilder, BlockExecutionError, BlockExecutor, BlockValidationError},
};
use reth_payload_builder_primitives::PayloadBuilderError;
use reth_payload_primitives::BuildNextEnv;
use reth_primitives_traits::{HeaderTy, TxTy, WithEncoded};
use revm::{
    context::{Block, result::InvalidTransaction},
    database::TransitionState,
    state::{AccountInfo, EvmState},
};
use tracing::{info, instrument, trace, warn};

use crate::{
    Attributes, BuilderMetrics, CoinbaseTipAffordability, PayloadPrimitives, RejectionCacheMetrics,
    ValidityMetrics,
    builder::{BasePayloadBuilderCtx, ExecutionInfo},
};

/// A lane held behind a candidate whose predicate failed in this block.
#[derive(Debug, Default)]
pub struct WaitingLane {
    /// Only this candidate can leave the lane next.
    next: TxHash,
    /// The slot and condition to remove if a nonce write consumes the waiting candidate.
    reparked: Option<(usize, Condition)>,
    /// Candidates encountered while waiting, in nonce order.
    behind: VecDeque<Candidate>,
}

/// One block's pick from the mempool: the Ready transactions at the parent in the pool's order,
/// and candidates woken by the block's writes, each at its standing. A woken transaction
/// ranks below the transactions before it in its lane, so it comes after them.
///
/// A lane skipped in the block stays out: its later transactions would fail on the nonce.
///
/// The selection takes a copy of a key's wakeables on its first write to the key and visits each
/// wakeable record at most once: it wakes it or, if set after the view, drops it. So each write
/// costs the active fields filed under its key, and the block's waking work is bounded by that
/// plus one visit per record from the pool. Local retries share the evaluation budget.
///
/// A candidate whose conditions do not hold when it comes up, Ready or woken, is reparked
/// ([`Self::repark`]): it waits, in this selection only, on its first failing condition, and a
/// later write that makes that condition true brings it back at its standing. The candidates of
/// its lane that come up meanwhile are held in order and released one at a time, each once the
/// preceding nonce is consumed. The pool keeps nothing of a reparked candidate.
///
/// An account's nonce lane moves on the block's committed writes to the account's nonce, never
/// on a report of inclusion: each write consumes every candidate of the lane below the new
/// nonce, whether the lane's own transaction or another one's authorization made it, and
/// releases the one at the new nonce, held or Parked behind a wakeable transaction at the
/// parent ([`BuildView::successors`](base_mempool_actor::BuildView::successors)). A consumed
/// candidate never executes: one held or reparked is dropped, and one that comes up later is
/// passed over. A nonce channel or a one-time id moves only on inclusion ([`Self::advance`]).
///
/// Each write that scans what waits on its key, Parked or reparked, counts against the predicate
/// evaluation budget whether or not it wakes anything, the key's first copy included, with the
/// evaluations the builder charges ([`Self::charge_eval`]). A write to a key nothing waits on is
/// not timed. After cutoff, writes still mark changed keys and advance account nonces.
///
/// A candidate's conditions are read from state only on the keys the block wrote, hits in the
/// block's cache; every other condition keeps its truth at the parent. So a build reads no state
/// for conditions beyond its own writes.
#[derive(Debug)]
pub struct MempoolSelection<'a> {
    mempool: &'a Mempool,
    parent: B256,
    seq: u64,
    /// The block's base fee, from the view's environment: woken transactions rank by it.
    base_fee_per_gas: u64,
    ready: Peekable<vec::IntoIter<Candidate>>,
    /// The Parked transactions that can follow a woken transaction of their lane, by lane and
    /// nonce: each is queued once its lane's next nonce reaches it.
    successors: HashMap<(LaneKey, u64), Candidate>,
    /// The candidates out of the Ready order that are queued or reparked, each in one slot until
    /// it is taken. `free` lists the empty slots, so there are never more slots than such
    /// candidates at once.
    held: Vec<Option<Candidate>>,
    free: Vec<usize>,
    /// The slots of the queued candidates, by standing.
    queued: BinaryHeap<(Standing, usize)>,
    /// Every key the block changed so far, with what is left of its wakeables.
    by_key: HashMap<Key, KeyWakeables>,
    /// The reparked candidates, by the one condition each waits on, with their slot.
    reparked: HashMap<Key, Thresholds<(usize, Condition)>>,
    waiting: HashMap<LaneKey, WaitingLane>,
    skipped: HashSet<LaneKey>,
    /// The account nonces the block's committed writes set: a candidate of an account's lane
    /// below its account's is consumed.
    nonces: HashMap<Address, u64>,
    /// The predicate evaluation budget, and what is spent of it: unset until something is
    /// charged, so the first evaluation runs whatever the budget if nothing was woken before.
    eval_budget: Duration,
    eval_spent: Option<Duration>,
}

impl<'a> MempoolSelection<'a> {
    /// The pick from `view`, waking from `mempool`, with `eval_budget` for predicate work.
    pub fn new(mempool: &'a Mempool, view: BuildView, eval_budget: Duration) -> Self {
        Self {
            mempool,
            parent: view.parent.hash,
            seq: view.seq,
            base_fee_per_gas: view.env.base_fee_per_gas,
            ready: view.txs.into_iter().peekable(),
            successors: view.successors,
            held: Vec::new(),
            free: Vec::new(),
            queued: BinaryHeap::new(),
            by_key: HashMap::default(),
            reparked: HashMap::default(),
            waiting: HashMap::default(),
            skipped: HashSet::new(),
            nonces: HashMap::default(),
            eval_budget,
            eval_spent: None,
        }
    }

    /// The best transaction left that is not in a lane skipped in the block, nor consumed by a
    /// write to its account's nonce, nor behind a reparked transaction of its lane.
    pub fn pop(&mut self) -> Option<Candidate> {
        loop {
            let queued_first = match (self.ready.peek(), self.queued.peek()) {
                (_, None) => false,
                (None, Some(_)) => true,
                (Some(ready), Some((standing, _))) => *standing > ready.standing,
            };
            let candidate = if queued_first {
                let (_, slot) = self.queued.pop()?;
                self.free.push(slot);
                self.held[slot].take().expect("a queued candidate comes up once")
            } else {
                self.ready.next()?
            };
            if self.skipped.contains(&candidate.lane) {
                continue;
            }
            if !self.nonces.is_empty()
                && let LaneKey::Nonce(address) = candidate.lane
                && self
                    .nonces
                    .get(&address)
                    .is_some_and(|nonce| candidate.standing.nonce.0 < *nonce)
            {
                continue;
            }
            if !self.waiting.is_empty()
                && let Some(waiting) = self.waiting.get_mut(&candidate.lane)
                && waiting.next != candidate.tx.hash()
            {
                waiting.behind.push_back(candidate);
                continue;
            }
            return Some(candidate);
        }
    }

    /// Advances past the last candidate, at `nonce` in `lane`, once the block included it: queues
    /// the next candidate of its lane. An account's nonce lane already moved on the write to its
    /// nonce ([`Self::wake`]), so this only moves a nonce channel or a one-time id.
    pub fn advance(&mut self, lane: LaneKey, nonce: u64) {
        if matches!(lane, LaneKey::Nonce(_)) {
            return;
        }
        if !self.waiting.is_empty() {
            self.release(lane);
        }
        self.follow(lane, nonce.saturating_add(1));
    }

    /// Leaves `lane` out of the block.
    pub fn skip(&mut self, lane: LaneKey) {
        self.skipped.insert(lane);
        if !self.waiting.is_empty() {
            self.waiting.remove(&lane);
        }
    }

    /// Parks `candidate`, which came up last and whose `condition` does not hold on the block's
    /// state so far, until a write of the block makes `condition` true; it then comes up again at
    /// its standing. Its lane waits for it meanwhile. Only that condition is filed: if another one
    /// fails when it comes up again, it is reparked on that one.
    pub fn repark(&mut self, candidate: Candidate, condition: Condition) {
        let lane = candidate.lane;
        let hash = candidate.tx.hash();
        let slot = self.hold(candidate);
        let waiting = self.waiting.entry(lane).or_default();
        waiting.next = hash;
        waiting.reparked = Some((slot, condition));
        self.reparked.entry(condition.key).or_default().insert(condition, (slot, condition));
    }

    /// Adds `elapsed` of predicate work to what is spent of the budget.
    pub fn charge_eval(&mut self, elapsed: Duration) {
        *self.eval_spent.get_or_insert(Duration::ZERO) += elapsed;
    }

    /// The predicate work charged so far, if any.
    pub const fn eval_spent(&self) -> Option<Duration> {
        self.eval_spent
    }

    /// Whether the predicate evaluation budget is spent.
    pub fn eval_budget_spent(&self) -> bool {
        self.eval_spent.is_some_and(|spent| spent >= self.eval_budget)
    }

    /// Puts `candidate` in a free slot, or in a new one if none is free.
    fn hold(&mut self, candidate: Candidate) -> usize {
        if let Some(slot) = self.free.pop() {
            self.held[slot] = Some(candidate);
            slot
        } else {
            self.held.push(Some(candidate));
            self.held.len() - 1
        }
    }

    /// The candidate taken last in waiting `lane` was consumed: queues the one held behind it, or
    /// ends the wait if there is none.
    fn release(&mut self, lane: LaneKey) {
        let Some(waiting) = self.waiting.get_mut(&lane) else {
            return;
        };
        let Some(candidate) = waiting.behind.pop_front() else {
            self.waiting.remove(&lane);
            return;
        };
        waiting.next = candidate.tx.hash();
        self.queue(candidate);
    }

    /// Queues the Parked transaction at `nonce` in `lane`, if the view has one.
    fn follow(&mut self, lane: LaneKey, nonce: u64) {
        if !self.successors.is_empty()
            && let Some(candidate) = self.successors.remove(&(lane, nonce))
        {
            self.queue(candidate);
        }
    }

    /// Holds `candidate` and queues it at its standing.
    fn queue(&mut self, candidate: Candidate) {
        let standing = candidate.standing;
        let slot = self.hold(candidate);
        self.queued.push((standing, slot));
    }

    /// A committed write moved `address`'s nonce up to `nonce`: every candidate of its lane below
    /// it is consumed. Drops the lane's reparked candidate and those held behind it below `nonce`,
    /// and queues the one at `nonce`. While the lane waits, its account nonce is that of the
    /// candidate that may come up, the lowest of the lane left: the block included every one
    /// before it and none after. So any such write consumes that candidate, by its inclusion or by
    /// another transaction's authorization; if it was queued, [`Self::pop`] passes it over.
    fn consume(&mut self, address: Address, nonce: u64) {
        self.nonces.insert(address, nonce);
        let lane = LaneKey::Nonce(address);
        if !self.waiting.is_empty()
            && let Some(WaitingLane { reparked, behind, .. }) = self.waiting.get_mut(&lane)
        {
            let reparked = reparked.take();
            while behind.front().is_some_and(|held| held.standing.nonce.0 < nonce) {
                behind.pop_front();
            }
            if let Some(reference) = reparked {
                let (slot, condition) = reference;
                if let Some(thresholds) = self.reparked.get_mut(&condition.key) {
                    thresholds.remove(condition, reference);
                    if thresholds.is_empty() {
                        self.reparked.remove(&condition.key);
                    }
                }
                self.held[slot] = None;
                self.free.push(slot);
            }
            self.release(lane);
        }
        self.follow(lane, nonce);
    }

    /// Queues the Parked transactions a write to `key`, from `old` to `new`, may make Ready, and
    /// the reparked ones whose condition it makes true, charging the scan of what waits on `key`
    /// to the budget. Once the budget is spent, it only records that the block wrote `key`. A
    /// write that raises an account's nonce moves its lane whatever the budget
    /// ([`Self::consume`]).
    pub fn wake(&mut self, key: Key, old: U256, new: U256) {
        if old == new {
            return;
        }
        if let Key::Nonce(address) = key
            && new > old
        {
            self.consume(address, new.saturating_to());
        }
        if self.eval_budget_spent() {
            self.by_key.entry(key).or_default();
            return;
        }
        let (mempool, parent, seq) = (self.mempool, self.parent, self.seq);
        // Only the first write to a key copies its wakeables; the copy's cost, timed only for a
        // key something waits on, is charged with the scan below.
        let mut copy_cost = Duration::ZERO;
        let wakeables = self.by_key.entry(key).or_insert_with(|| {
            let wakeables = mempool.wakeables(key, parent, seq);
            copy_cost = wakeables.copy_cost();
            wakeables
        });
        let rewakes = !self.reparked.is_empty() && self.reparked.contains_key(&key);
        if wakeables.is_empty() && !rewakes {
            if !copy_cost.is_zero() {
                self.charge_eval(copy_cost);
            }
            return;
        }
        let start = Instant::now();
        let woken = wakeables.wake(old, new);
        for woken in woken {
            if self.skipped.contains(&woken.lane) {
                continue;
            }
            let standing = woken.standing(self.base_fee_per_gas);
            self.queue(Candidate {
                tx: Arc::clone(&woken.tx),
                standing,
                lane: woken.lane,
                unmet: woken.unmet,
            });
        }
        if rewakes && let Some(thresholds) = self.reparked.get_mut(&key) {
            let mut flipped = Vec::new();
            thresholds.flips(old, new, &mut flipped);
            for reference in flipped {
                let (slot, condition) = reference;
                if condition.holds(new) {
                    thresholds.remove(condition, reference);
                    let held = self.held[slot].as_ref().expect("a reparked candidate is held");
                    self.queued.push((held.standing, slot));
                    if let Some(waiting) = self.waiting.get_mut(&held.lane) {
                        waiting.reparked = None;
                    }
                }
            }
            if thresholds.is_empty() {
                self.reparked.remove(&key);
            }
        }
        // A scan is charged whether or not it wakes anything: the work is the same.
        self.charge_eval(copy_cost + start.elapsed());
    }

    /// Wakes from the writes of one transaction. revm loads each account and slot afresh for
    /// each transaction, so its original values are those before the transaction. An account
    /// the transaction destroyed is deleted when it commits, whatever its final fields say, so
    /// its balance, nonce and slots become zero.
    pub fn wake_by_state(&mut self, state: &EvmState) {
        for (address, account) in state {
            let original = account.original_info();
            let destroyed = account.is_selfdestructed();
            let (balance, nonce) = if destroyed {
                (U256::ZERO, 0)
            } else {
                (account.info.balance, account.info.nonce)
            };
            self.wake(Key::Balance(*address), original.balance, balance);
            self.wake(Key::Nonce(*address), U256::from(original.nonce), U256::from(nonce));
            for (slot, value) in &account.storage {
                let key = Key::Storage(StorageSlot { address: *address, slot: *slot });
                let present = if destroyed { U256::ZERO } else { value.present_value };
                self.wake(key, value.original_value, present);
            }
        }
    }

    /// Wakes from the writes the block made before its pool transactions: the system calls and
    /// the deposits.
    pub fn wake_by_transitions(&mut self, transitions: &TransitionState) {
        for (address, account) in &transitions.transitions {
            let (old, new) = (account.previous_info.as_ref(), account.info.as_ref());
            let balance = |info: Option<&AccountInfo>| info.map_or(U256::ZERO, |info| info.balance);
            let nonce = |info: Option<&AccountInfo>| U256::from(info.map_or(0, |info| info.nonce));
            self.wake(Key::Balance(*address), balance(old), balance(new));
            self.wake(Key::Nonce(*address), nonce(old), nonce(new));
            for (slot, value) in &account.storage {
                let key = Key::Storage(StorageSlot { address: *address, slot: *slot });
                self.wake(key, value.previous_or_original_value, value.present_value);
            }
        }
    }

    /// Whether a write of the block so far explains why the EVM failed a transaction the check
    /// passed at the parent. A lack of funds is explained by a write to the balance of its sender
    /// or payer, or to the L1 fee parameters. A nonce too low is explained by a write to its
    /// sender's nonce, since a block's writes only raise a nonce. No write explains any other
    /// failure. A Base transaction's nonce failures reach the build as text, so none of them is
    /// explained.
    pub fn explains_evm_failure(
        &self,
        error: &dyn InvalidTxError,
        sender: Address,
        payer: Address,
    ) -> bool {
        let wrote = |key| self.by_key.contains_key(&key);
        let l1_fee =
            |slot| wrote(Key::Storage(StorageSlot { address: Predeploys::L1_BLOCK_INFO, slot }));
        match error.as_invalid_tx_err() {
            Some(InvalidTransaction::LackOfFundForMaxFee { .. }) => {
                wrote(Key::Balance(sender))
                    || wrote(Key::Balance(payer))
                    || [
                        L1BlockInfo::L1_BASE_FEE_SLOT,
                        L1BlockInfo::ECOTONE_L1_BLOB_BASE_FEE_SLOT,
                        L1BlockInfo::ECOTONE_L1_FEE_SCALARS_SLOT,
                        L1BlockInfo::OPERATOR_FEE_SCALARS_SLOT,
                    ]
                    .into_iter()
                    .any(l1_fee)
            }
            Some(InvalidTransaction::NonceTooLow { .. }) => wrote(Key::Nonce(sender)),
            _ => false,
        }
    }

    /// Whether every condition in `conditions`, each with its truth at the parent, holds on the
    /// block's state so far: see [`Self::first_unmet`].
    pub fn conditions_hold<DB: Database>(
        &self,
        conditions: impl IntoIterator<Item = (Condition, bool)>,
        db: &mut DB,
    ) -> Result<bool, DB::Error> {
        Ok(self.first_unmet(conditions, db)?.is_none())
    }

    /// The first condition in `conditions`, each with its truth at the parent, that does not hold
    /// on the block's state so far, if any. Only a condition on a key the block wrote is read from
    /// `db`; the others keep their truth at the parent.
    pub fn first_unmet<DB: Database>(
        &self,
        conditions: impl IntoIterator<Item = (Condition, bool)>,
        db: &mut DB,
    ) -> Result<Option<Condition>, DB::Error> {
        for (condition, at_parent) in conditions {
            let holds = if self.by_key.contains_key(&condition.key) {
                let value = match condition.key {
                    Key::Balance(address) => {
                        db.basic(address)?.map_or(U256::ZERO, |info| info.balance)
                    }
                    Key::Nonce(address) => {
                        U256::from(db.basic(address)?.map_or(0, |info| info.nonce))
                    }
                    Key::Storage(slot) => db.storage(slot.address, slot.slot)?,
                    // Candidates carry conditions on state keys only.
                    Key::Timestamp | Key::Number | Key::BaseFeePerGas => continue,
                };
                condition.holds(value)
            } else {
                at_parent
            };
            if !holds {
                return Ok(Some(condition));
            }
        }
        Ok(None)
    }
}

/// Why the build skipped a transaction, as the transaction journal names it: the
/// reason, its detail, and whether no later block can include it either.
pub type SkipReason = (&'static str, &'static str, bool);

impl<Evm, ChainSpec, Attrs> BasePayloadBuilderCtx<Evm, ChainSpec, Attrs>
where
    Evm: ConfigureEvm<
            Primitives: PayloadPrimitives,
            NextBlockEnvCtx: BuildNextEnv<Attrs, HeaderTy<Evm::Primitives>, ChainSpec>,
        >,
    ChainSpec: reth_chainspec::EthChainSpec + Upgrades,
    Attrs: Attributes<Transaction = TxTy<Evm::Primitives>>,
{
    /// What a mempool build of this block sets: the block's timestamp in milliseconds and its
    /// base fee.
    pub fn mempool_attributes<Builder>(&self, builder: &mut Builder) -> BuildAttributes
    where
        Builder: BlockBuilder<Primitives = Evm::Primitives>,
        <<Builder::Executor as BlockExecutor>::Evm as AlloyEvm>::DB: Database,
    {
        // Only deposits write the `BaseTime` predeploy, so the millisecond part the sequencer
        // transactions left holds for the whole block.
        let timestamp_millis_part =
            BaseTime::fetch_timestamp_millis_part(builder.evm_mut().db_mut()).unwrap_or_else(
                |error| {
                    warn!(target: "payload_builder", error = %error, "failed to load BaseTime millisecond part");
                    0
                },
            );
        BuildAttributes {
            timestamp_ms: BaseTime { timestamp_millis_part }
                .timestamp_ms(self.attributes().timestamp()),
            base_fee_per_gas: builder.evm_mut().block().basefee(),
        }
    }

    /// Executes the mempool's transactions on `parent` and updates the execution info. The block
    /// gets no pool transaction if the pool does not hold the parent or has stopped.
    ///
    /// `system_writes` holds the writes made before: the system calls and the deposits. A condition
    /// on a key nothing in the block wrote keeps its truth at the parent, so these writes must all
    /// be in it.
    ///
    /// A skipped transaction takes the rest of its lane with it. One whose conditions do not hold
    /// on the block's state, Ready or woken, is reparked until a later write of the block meets
    /// the first that fails, and its lane waits for it. One whose account nonce a committed write
    /// of the block consumed, such as another transaction's EIP-7702 authorization, never
    /// executes, and the rest of its lane follows from the new nonce. One the EVM fails, Ready or
    /// woken, is
    /// skipped if a write of this block explains the failure, and rejected otherwise. The
    /// rejections go to [`ExecutionInfo::mempool_report`], which the caller sends to the pool
    /// only once the build completes, so a cancelled or aborted build reports nothing.
    ///
    /// Scanning the transactions that wait on a written key and evaluating state predicates count
    /// against the predicate evaluation budget. Once it is spent, the transactions with state
    /// predicates left are deferred to a later block unevaluated, their lanes with them; one whose
    /// predicates are all on the block number has nothing to evaluate and is not deferred.
    ///
    /// Returns `Ok(Some(()))` if the job was cancelled.
    #[instrument(skip_all, fields(phase = "mempool_txs"))]
    pub fn execute_mempool_transactions<Builder>(
        &self,
        info: &mut ExecutionInfo,
        builder: &mut Builder,
        mempool: &Mempool,
        system_writes: &TransitionState,
    ) -> Result<Option<()>, PayloadBuilderError>
    where
        Builder: BlockBuilder<Primitives = Evm::Primitives>,
        <<Builder::Executor as BlockExecutor>::Evm as AlloyEvm>::DB: Database,
    {
        let block_gas_limit = self.block_gas_limit(builder.evm_mut().block().gas_limit());
        let block_da_limit = self.builder_config.da_config.max_da_block_size();
        let tx_da_limit = self.builder_config.da_config.max_da_tx_size();
        let block_uncompressed_limit = self.builder_config.max_uncompressed_block_size;
        let base_fee_per_gas = builder.evm_mut().block().basefee();
        let block_number =
            builder.evm_mut().block().number().try_into().expect("block number must fit in u64");
        let block_timestamp = self.attributes().timestamp();
        // The smallest transaction the protocol allows: the lowest intrinsic gas of any type
        // active at this block (the EVM's base cost, or a Base transaction's base cost plus its
        // sender's authentication), and the floor of the estimated compressed size, which an
        // empty encoding gets.
        let mut min_tx_gas = builder.evm_mut().cfg_env().gas_params.tx_base_stipend();
        if self.chain_spec.is_feature_active_at_timestamp(BaseFeature::TxBase, block_timestamp) {
            min_tx_gas =
                min_tx_gas.min(TxBaseGasSchedule::AA_BASE_COST + TxBaseGasSchedule::K1_AUTH_COST);
        }
        let min_tx_da_size = tx_estimated_size_fjord_bytes(&[]);

        let parent = self.parent().hash();
        let attributes = self.mempool_attributes(builder);
        // A resolved job cancels its in-flight rebuild before the next block lands, so checking
        // here avoids rewinding the pool for a block nobody will use.
        if self.cancel.is_cancelled() {
            return Ok(Some(()));
        }
        let Some(view) = mempool.build(parent, attributes) else {
            return Ok(None);
        };
        let mut selection =
            MempoolSelection::new(mempool, view, self.builder_config.predicate_eval_hard_cutoff);
        selection.wake_by_transitions(system_writes);

        let mut affordability = CoinbaseTipAffordability::load(
            builder.evm_mut().db_mut(),
            block_number,
            BaseSpecId::from_timestamp(&*self.chain_spec, block_timestamp),
            u128::from(base_fee_per_gas),
        );
        // Only deposits write the L1 block info predeploy, so the scalar the sequencer
        // transactions left holds for every pool transaction.
        let da_footprint_gas_scalar = if self
            .chain_spec
            .is_feature_active_at_timestamp(BaseFeature::DaFootprint, block_timestamp)
        {
            Some(
                L1BlockInfo::fetch_da_footprint_gas_scalar(builder.evm_mut().db_mut())
                    .map_err(PayloadBuilderError::other)?,
            )
        } else {
            None
        };
        let can_finalize_early = self.is_one_shot_building_active();
        let resource_metering = &self.builder_config.resource_metering;
        let mut resource_throttled = 0u64;
        let mut validity_index = 0u64;
        let mut validity_evaluated = 0u64;
        let mut validity_deferred = 0u64;
        let mut cancelled = false;
        let mut report = Report { parent, ..Report::default() };

        while let Some(candidate) = selection.pop() {
            if self.cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            if can_finalize_early && self.cancel.is_finalization_requested() {
                break;
            }
            // The block is full: not even the smallest transaction fits it, so no candidate left,
            // Ready or woken, can. The uncompressed size is not part of the test: the protocol
            // puts no floor on a transaction's encoded length, and filling a block by size costs
            // the gas of what it includes.
            if info.is_tx_over_limits(
                min_tx_da_size,
                block_gas_limit,
                tx_da_limit,
                block_da_limit,
                min_tx_gas,
                da_footprint_gas_scalar,
            ) {
                break;
            }
            let pooled = &candidate.tx;
            let tx = pooled.tx();
            let tx_hash = pooled.hash();
            let index = (!pooled.predicates().is_empty()).then(|| {
                validity_index += 1;
                validity_index
            });
            let lane = candidate.lane;
            if self.builder_config.rejection_cache.is_rejected(&tx_hash) {
                RejectionCacheMetrics::hits().increment(1);
                trace!(target: "payload_builder", tx_hash = %tx_hash, "skipping previously rejected transaction");
                report.rejected.push(tx_hash);
                selection.skip(lane);
                continue;
            }
            // Only state predicates are evaluated here: the view offers a transaction only when
            // its predicates on the block's environment hold.
            let evaluates =
                index.is_some() && pooled.state_conditions(candidate.unmet).next().is_some();
            if evaluates && selection.eval_budget_spent() {
                trace!(target: "payload_builder", tx_hash = %tx_hash, "deferring validity-gated transaction: predicate evaluation budget exhausted");
                validity_deferred += 1;
                selection.skip(lane);
                continue;
            }
            if index.is_some() {
                validity_evaluated += 1;
            }
            let evaluation_start = evaluates.then(Instant::now);
            let charge = |selection: &mut MempoolSelection<'_>| {
                if let Some(start) = evaluation_start {
                    selection.charge_eval(start.elapsed());
                }
            };
            match selection
                .first_unmet(pooled.state_conditions(candidate.unmet), builder.evm_mut().db_mut())
            {
                Ok(None) => charge(&mut selection),
                Ok(Some(condition)) => {
                    trace!(target: "payload_builder", tx_hash = %tx_hash, "reparking transaction whose conditions do not hold");
                    selection.repark(candidate, condition);
                    charge(&mut selection);
                    continue;
                }
                Err(error) => {
                    charge(&mut selection);
                    warn!(target: "payload_builder", tx_hash = %tx_hash, error = ?error, "failed to read validity predicate state");
                    if let Some(index) = index {
                        self.emit_validity_skip(
                            tx_hash,
                            index,
                            "validity_predicate_read_failed",
                            "failed to read state required by a validity predicate",
                            false,
                        );
                    }
                    selection.skip(lane);
                    continue;
                }
            }

            // A transaction no later block can include either leaves the pool: every build
            // would skip it, and it would hold a place among the Ready transactions offered.
            let mut skip = |selection: &mut MempoolSelection<'_>,
                            skip_reason: Option<SkipReason>| {
                if let Some((reason, detail, permanent)) = skip_reason {
                    if let Some(index) = index {
                        self.emit_validity_skip(tx_hash, index, reason, detail, permanent);
                    }
                    if permanent {
                        report.rejected.push(tx_hash);
                    }
                }
                selection.skip(lane);
            };

            let base_tx = match tx {
                BasePooledTransaction::Base(signed) => Some(signed),
                _ => None,
            };
            let payer_auth = base_tx.map_or(0, IntrinsicGas::payer_auth_cost_of);
            let tx_da_size = pooled.da_size();
            let tx_reserved_gas = tx.gas_limit().saturating_add(payer_auth);
            // Integer tests before the coinbase tip, whose price needs the transaction's
            // compressed size.
            // None is final: the block gas limit comes with each payload's attributes, and the
            // DA limits and the builder's own gas limit are set at run time.
            if info.is_tx_over_limits(
                tx_da_size,
                block_gas_limit,
                tx_da_limit,
                block_da_limit,
                tx_reserved_gas,
                da_footprint_gas_scalar,
            ) {
                skip(
                    &mut selection,
                    Some((
                        "block_limits_exceeded",
                        "transaction does not fit the remaining block gas or DA budget",
                        false,
                    )),
                );
                continue;
            }
            let tx_uncompressed_size = pooled.raw().len() as u64;
            if info.is_tx_over_uncompressed_limit(tx_uncompressed_size, block_uncompressed_limit) {
                skip(
                    &mut selection,
                    Some((
                        "block_uncompressed_size_exceeded",
                        "transaction does not fit the remaining uncompressed block size budget",
                        false,
                    )),
                );
                continue;
            }

            let coinbase_tip = base_tx.and_then(|signed| CoinbaseTip::decode(signed.tx()));
            if let Some(coinbase_tip) = coinbase_tip {
                let prepay = affordability.prepay(
                    pooled.raw(),
                    tx.gas_limit(),
                    payer_auth,
                    tx.max_fee_per_gas(),
                    tx.max_priority_fee_per_gas().unwrap_or_default(),
                );
                if CoinbaseTipAffordability::unaffordable_tip(
                    pooled.sender(),
                    pooled.payer(),
                    prepay,
                    coinbase_tip,
                    builder.evm_mut().db_mut(),
                ) {
                    trace!(target: "payload_builder", tx_hash = %tx_hash, "skipping transaction unable to pay gas plus declared coinbase tip");
                    skip(
                        &mut selection,
                        Some((
                            "unaffordable_coinbase_tip",
                            "sender and gas payer cannot cover worst-case gas plus the declared coinbase tip",
                            false,
                        )),
                    );
                    continue;
                }
            }

            let (simulated, admission) =
                resource_metering.check_simulated_usage(&tx_hash, &info.resource_metering_usage);
            if admission.should_exclude() {
                resource_throttled += 1;
                if admission.is_permanent() {
                    info.permanently_rejected_txs.push(tx_hash);
                }
                trace!(target: "payload_builder", tx_hash = %tx_hash, "skipping transaction excluded by simulated resource metering");
                skip(
                    &mut selection,
                    Some((
                        "resource_metering_excluded",
                        "simulated resource usage exceeds the resource metering budget",
                        admission.is_permanent(),
                    )),
                );
                continue;
            }

            let recovered = Recovered::new_unchecked(tx.clone().into(), pooled.sender());
            let mut pending_resource_usage = None;
            let mut executed_decision = None;
            let outcome = builder.execute_transaction_with_commit_condition(
                WithEncoded::new(pooled.raw().clone(), recovered),
                |result| {
                    let result_and_state = result.result();
                    let decision = resource_metering.check_executed_usage(
                        &tx_hash,
                        result_and_state.result.tx_gas_used(),
                        &result_and_state.state,
                        simulated.as_ref(),
                        &info.resource_metering_usage,
                    );
                    if decision.should_exclude() {
                        executed_decision = Some(decision);
                        return CommitChanges::No;
                    }
                    pending_resource_usage = decision.committed_usage();
                    selection.wake_by_state(&result_and_state.state);
                    CommitChanges::Yes
                },
            );
            let gas_output = match outcome {
                Ok(Some(gas_output)) => {
                    selection.advance(lane, candidate.standing.nonce.0);
                    gas_output
                }
                Ok(None) => {
                    resource_throttled += 1;
                    let permanent =
                        executed_decision.is_some_and(|decision| decision.is_permanent());
                    if permanent {
                        info.permanently_rejected_txs.push(tx_hash);
                    }
                    trace!(target: "payload_builder", tx_hash = %tx_hash, "skipping transaction excluded by resource metering");
                    skip(
                        &mut selection,
                        Some((
                            "resource_metering_excluded",
                            "executed resource usage exceeds the resource metering budget",
                            permanent,
                        )),
                    );
                    continue;
                }
                Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                    error,
                    ..
                })) => {
                    // The check passed it at the parent. When a write of the block explains the
                    // failure, it is skipped: the next head funds it again or consumes it.
                    // Otherwise the check and the EVM disagree, and it is rejected so no build
                    // tries it again.
                    let explained = selection.explains_evm_failure(
                        error.as_ref(),
                        pooled.sender(),
                        pooled.payer(),
                    );
                    if explained {
                        trace!(target: "payload_builder", tx_hash = %tx_hash, %error, "skipping a transaction the EVM failed after a write of its block");
                    } else {
                        warn!(target: "payload_builder", tx_hash = %tx_hash, %error, "rejecting a transaction the EVM failed although the mempool check passed it");
                    }
                    BuilderMetrics::mempool_evm_rejections_total(if explained {
                        "true"
                    } else {
                        "false"
                    })
                    .increment(1);
                    skip(
                        &mut selection,
                        Some((
                            "invalid_transaction",
                            "transaction failed EVM validation",
                            !explained,
                        )),
                    );
                    continue;
                }
                Err(err) => return Err(PayloadBuilderError::EvmExecutionError(Box::new(err))),
            };
            // Taken right after the transaction executed, before anything else runs on this
            // thread.
            let metered_gas = MeteredGas::take();

            let gas_used = gas_output.tx_gas_used();
            info.cumulative_gas_used += gas_used;
            info.cumulative_da_bytes_used += tx_da_size;
            info.cumulative_uncompressed_bytes += tx_uncompressed_size;
            if let Some(usage) = pending_resource_usage {
                resource_metering.apply_accounted_usage(
                    &tx_hash,
                    &usage,
                    &mut info.resource_metering_usage,
                );
            }

            let priority_fee_per_gas = tx
                .effective_tip_per_gas(base_fee_per_gas)
                .expect("fee is always valid; execution succeeded");
            info.total_fees += U256::from(priority_fee_per_gas) * U256::from(gas_used);
            // The coinbase tip is a phase-0 transfer, so it is revenue only if that phase
            // committed.
            let paid_coinbase_tip = coinbase_tip.filter(|_| {
                builder
                    .executor()
                    .receipts()
                    .last()
                    .and_then(DepositReceiptExt::as_base_tx_receipt)
                    .is_some_and(|receipt| receipt.phase_committed(0))
            });
            info.inclusion.record(
                index.is_some(),
                gas_used,
                priority_fee_per_gas,
                base_fee_per_gas,
                paid_coinbase_tip.unwrap_or_default(),
            );
            BuilderMetrics::record_tip_per_gas(
                index.is_some(),
                coinbase_tip.is_some(),
                priority_fee_per_gas as f64,
            );
            if let Some(index) = index {
                self.emit_validity_acceptance(
                    tx_hash,
                    index,
                    tx.gas_limit(),
                    gas_used,
                    metered_gas,
                );
            }
        }

        info.mempool_report = report;
        if let Some(spent) = selection.eval_spent() {
            ValidityMetrics::record_predicate_eval_duration(spent);
        }
        ValidityMetrics::record_predicate_evaluation_coverage(
            validity_evaluated,
            validity_deferred,
            validity_deferred > 0 || selection.eval_budget_spent(),
        );
        if resource_throttled > 0 {
            info!(
                target: "payload_builder",
                throttled = resource_throttled,
                permanently_rejected = info.permanently_rejected_txs.len(),
                "resource metering throttled transactions during payload scan"
            );
        }
        // A cancellation that raced the finalization break must still win.
        if cancelled || (can_finalize_early && self.cancel.is_cancelled()) {
            return Ok(Some(()));
        }
        Ok(None)
    }
}
