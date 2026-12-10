//! Building a block from the new mempool: the Ready transactions at the parent, best first,
//! merged with the Parked transactions the block's own writes make Ready.

use std::{
    collections::{BinaryHeap, HashSet},
    iter::Peekable,
    sync::Arc,
    vec,
};

use alloy_consensus::{Transaction, transaction::Recovered};
use alloy_evm::{
    Evm as AlloyEvm,
    block::{CommitChanges, TxResult},
};
use alloy_primitives::{Address, B256, U256, map::HashMap};
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::{BasePooledTransaction, CoinbaseTip, DepositReceiptExt};
use base_common_evm::{BaseSpecId, BaseTime, L1BlockInfo, MeteredGas};
use base_common_flz::tx_estimated_size_fjord_bytes;
use base_execution_base_tx::{IntrinsicGas, TxBaseGasSchedule};
use base_mempool::{CondKind, Key, LaneKey, LiveCond, Predicate, Standing, StorageSlot, Wakeable};
use base_mempool_actor::{BuildAttributes, BuildView, Candidate, Mempool, Report, Waiters};
use base_mempool_check::PooledTx;
use reth_evm::{
    ConfigureEvm, Database,
    execute::{BlockBuilder, BlockExecutionError, BlockExecutor, BlockValidationError},
};
use reth_payload_builder_primitives::PayloadBuilderError;
use reth_payload_primitives::BuildNextEnv;
use reth_primitives_traits::{HeaderTy, TxTy, WithEncoded};
use revm::{
    context::Block,
    database::TransitionState,
    state::{AccountInfo, EvmState},
};
use tracing::{info, instrument, trace, warn};

use crate::{
    Attributes, BuilderMetrics, CoinbaseTipAffordability, PayloadPrimitives, RejectionCacheMetrics,
    builder::{BasePayloadBuilderCtx, ExecutionInfo},
};

/// One block's pick from the mempool: the Ready transactions at the parent in the pool's order,
/// and the Parked ones the block's writes make Ready, each at its standing. A woken transaction
/// ranks below the transactions before it in its lane, so it comes after them, and a backrun
/// lands right after the write it waits for.
///
/// A lane left out of the block stays out: its later transactions would fail on the nonce.
///
/// The selection takes a copy of a key's waiters on its first write to the key and wakes each
/// transaction at most once, so its waking work is bounded by the number of wakeable
/// transactions, however often the block's writes move a key. A woken transaction whose
/// condition a later write falsified before it came up is left out, and waits for the next
/// block. Nothing behind it in its lane is in the selection, so leaving its lane out costs
/// nothing.
///
/// A candidate's conditions are read from state only on the keys the block wrote, hits in the
/// block's cache; every other condition keeps its truth at the parent. So a build reads no state
/// for conditions beyond its own writes.
#[derive(Debug)]
pub struct MempoolSelection<'a> {
    mempool: &'a Mempool,
    parent: B256,
    base_fee: u64,
    ready: Peekable<vec::IntoIter<Candidate>>,
    woken: BinaryHeap<(Standing, usize)>,
    wakeables: Vec<Arc<Wakeable<PooledTx>>>,
    /// Every key the block changed so far, with what is left of its waiters.
    waiters: HashMap<Key, Waiters>,
    skipped: HashSet<LaneKey>,
}

impl<'a> MempoolSelection<'a> {
    /// The pick from `view`, for a block with `base_fee`, waking from `mempool`.
    pub fn new(mempool: &'a Mempool, view: BuildView, base_fee: u64) -> Self {
        Self {
            mempool,
            parent: view.parent.hash,
            base_fee,
            ready: view.txs.into_iter().peekable(),
            woken: BinaryHeap::new(),
            wakeables: Vec::new(),
            waiters: HashMap::default(),
            skipped: HashSet::new(),
        }
    }

    /// The best transaction left that is not in a lane left out of the block.
    pub fn pop(&mut self) -> Option<Candidate> {
        loop {
            let woken_first = match (self.ready.peek(), self.woken.peek()) {
                (_, None) => false,
                (None, Some(_)) => true,
                (Some(ready), Some((standing, _))) => *standing > ready.standing,
            };
            let candidate = if woken_first {
                let (standing, index) = self.woken.pop()?;
                let woken = &self.wakeables[index];
                let conds = woken.preds.iter().map(|&(pred, holds)| LiveCond {
                    pred,
                    kind: CondKind::User,
                    holds,
                });
                Candidate {
                    tx: Arc::clone(&woken.tx),
                    standing,
                    lane: woken.lane,
                    conds: Some(conds.collect()),
                }
            } else {
                self.ready.next()?
            };
            if !self.skipped.contains(&candidate.lane) {
                return Some(candidate);
            }
        }
    }

    /// Leaves `lane` out of the block.
    pub fn skip(&mut self, lane: LaneKey) {
        self.skipped.insert(lane);
    }

    /// Queues the Parked transactions a write to `key`, from `old` to `new`, may make Ready.
    pub fn wake(&mut self, key: Key, old: U256, new: U256) {
        if old == new {
            return;
        }
        let (mempool, parent) = (self.mempool, self.parent);
        let waiters = self.waiters.entry(key).or_insert_with(|| mempool.waiters(key, parent));
        for woken in waiters.wake(old, new) {
            let standing = woken.standing(self.base_fee);
            if self.skipped.contains(&woken.lane) {
                continue;
            }
            self.woken.push((standing, self.wakeables.len()));
            self.wakeables.push(woken);
        }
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

    /// Whether the block wrote the balance or the nonce of `address` so far.
    pub fn wrote(&self, address: Address) -> bool {
        self.waiters.contains_key(&Key::Balance(address))
            || self.waiters.contains_key(&Key::Nonce(address))
    }

    /// Whether every condition in `preds`, each with its truth at the parent, holds on the
    /// block's state so far. Only a condition on a key the block wrote is read from `db`; the
    /// others keep their truth at the parent.
    pub fn conditions_hold<DB: Database>(
        &self,
        preds: impl IntoIterator<Item = (Predicate, bool)>,
        db: &mut DB,
    ) -> Result<bool, DB::Error> {
        for (pred, at_parent) in preds {
            let holds = if self.waiters.contains_key(&pred.key) {
                let value = match pred.key {
                    Key::Balance(address) => {
                        db.basic(address)?.map_or(U256::ZERO, |info| info.balance)
                    }
                    Key::Nonce(address) => {
                        U256::from(db.basic(address)?.map_or(0, |info| info.nonce))
                    }
                    Key::Storage(slot) => db.storage(slot.address, slot.slot)?,
                    // Candidates carry conditions on state keys only.
                    Key::Timestamp | Key::Number | Key::BaseFee => continue,
                };
                pred.holds(value)
            } else {
                at_parent
            };
            if !holds {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Why a transaction was left out of the block, as the transaction journal names it: the
/// reason, its detail, and whether no later block can include it either.
pub type Rejection = (&'static str, &'static str, bool);

impl<Evm, ChainSpec, Attrs> BasePayloadBuilderCtx<Evm, ChainSpec, Attrs>
where
    Evm: ConfigureEvm<
            Primitives: PayloadPrimitives,
            NextBlockEnvCtx: BuildNextEnv<Attrs, HeaderTy<Evm::Primitives>, ChainSpec>,
        >,
    ChainSpec: reth_chainspec::EthChainSpec + Upgrades,
    Attrs: Attributes<Transaction = TxTy<Evm::Primitives>>,
{
    /// What a mempool build of this block sets: the block's timestamp in milliseconds.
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
        }
    }

    /// Executes the mempool's transactions on `parent` and updates the execution info. The block
    /// gets no pool transaction if the pool does not hold the parent or has stopped.
    ///
    /// `system_writes` holds the writes made before: the system calls and the deposits. A
    /// condition on a key nothing in the block wrote keeps its truth at the parent, so these
    /// writes must all be in it.
    ///
    /// A transaction left out takes the rest of its lane with it. One whose condition a write of
    /// this block falsified is left out silently; one the EVM refuses, Ready or woken, leaves
    /// the pool. The build reports both to the pool once, before it returns, so the pool files
    /// the report at this parent.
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
        let base_fee = builder.evm_mut().block().basefee();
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
        let Some(view) = mempool.build(parent, attributes) else {
            return Ok(None);
        };
        let mut selection = MempoolSelection::new(mempool, view, base_fee);
        selection.wake_by_transitions(system_writes);

        let mut affordability = CoinbaseTipAffordability::load(
            builder.evm_mut().db_mut(),
            block_number,
            BaseSpecId::from_timestamp(&*self.chain_spec, block_timestamp),
            u128::from(base_fee),
        );
        // Only deposits write the L1 block info predeploy, so the scalar the sequencer
        // transactions left holds for every pool transaction.
        let da_footprint_gas_scalar = self
            .chain_spec
            .is_feature_active_at_timestamp(BaseFeature::DaFootprint, block_timestamp)
            .then(|| {
                L1BlockInfo::fetch_da_footprint_gas_scalar(builder.evm_mut().db_mut())
                    .expect("DA footprint should always be available from the database post jovian")
            });
        let can_finalize_early = self.is_one_shot_building_active();
        let resource_metering = &self.builder_config.resource_metering;
        let mut resource_throttled = 0u64;
        let mut validity_index = 0u64;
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
            let index = (!pooled.validity().predicates.is_empty()).then(|| {
                validity_index += 1;
                validity_index
            });
            let lane = candidate.lane;
            if self.builder_config.rejection_cache.is_rejected(&tx_hash) {
                RejectionCacheMetrics::hits().increment(1);
                trace!(target: "payload_builder", tx_hash = %tx_hash, "skipping previously rejected transaction");
                report.refused.push(tx_hash);
                selection.skip(lane);
                continue;
            }
            match selection.conditions_hold(candidate.preds(), builder.evm_mut().db_mut()) {
                Ok(true) => {}
                Ok(false) => {
                    trace!(target: "payload_builder", tx_hash = %tx_hash, "skipping transaction whose condition this block falsified");
                    // A woken one is not woken again until it has been Ready at a head, so no
                    // build evaluates it again on writes alone. One whose conditions held but
                    // did not fit is woken again: a later block may have room for it.
                    if candidate.is_woken() {
                        report.left_out.push(tx_hash);
                    }
                    selection.skip(lane);
                    continue;
                }
                Err(error) => {
                    warn!(target: "payload_builder", tx_hash = %tx_hash, error = ?error, "failed to read validity predicate state");
                    if let Some(index) = index {
                        self.emit_validity_left_out(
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
            let mut leave_out = |selection: &mut MempoolSelection<'_>,
                                 rejection: Option<Rejection>| {
                if let Some((reason, detail, permanent)) = rejection {
                    if let Some(index) = index {
                        self.emit_validity_left_out(tx_hash, index, reason, detail, permanent);
                    }
                    if permanent {
                        report.refused.push(tx_hash);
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
            // Integer tests before the tip, whose price needs the transaction's compressed size.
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
                leave_out(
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
                leave_out(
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
            if let Some(tip) = coinbase_tip {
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
                    tip,
                    builder.evm_mut().db_mut(),
                ) {
                    trace!(target: "payload_builder", tx_hash = %tx_hash, "skipping transaction unable to pay gas plus declared coinbase tip");
                    leave_out(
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
                leave_out(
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
                Ok(Some(gas_output)) => gas_output,
                Ok(None) => {
                    resource_throttled += 1;
                    let permanent =
                        executed_decision.is_some_and(|decision| decision.is_permanent());
                    if permanent {
                        info.permanently_rejected_txs.push(tx_hash);
                    }
                    trace!(target: "payload_builder", tx_hash = %tx_hash, "skipping transaction excluded by resource metering");
                    leave_out(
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
                    // The check passed it at the parent: an earlier write of the block explains
                    // the refusal, or the check and the EVM disagree. Either way it leaves the
                    // pool, so no build tries it again; its sender can send it again.
                    let block_wrote =
                        selection.wrote(pooled.sender()) || selection.wrote(pooled.payer());
                    if block_wrote {
                        trace!(target: "payload_builder", tx_hash = %tx_hash, %error, "refusing a transaction the EVM refused after a write of its block");
                    } else {
                        warn!(target: "payload_builder", tx_hash = %tx_hash, %error, "refusing a transaction the EVM refused although the mempool check passed it");
                    }
                    BuilderMetrics::mempool_evm_refusals_total(if block_wrote {
                        "true"
                    } else {
                        "false"
                    })
                    .increment(1);
                    leave_out(
                        &mut selection,
                        Some(("invalid_transaction", "transaction failed EVM validation", true)),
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

            let miner_fee = tx
                .effective_tip_per_gas(base_fee)
                .expect("fee is always valid; execution succeeded");
            info.total_fees += U256::from(miner_fee) * U256::from(gas_used);
            // The tip is a phase-0 transfer, so it is revenue only if that phase committed.
            let paid_tip = coinbase_tip.filter(|_| {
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
                miner_fee,
                base_fee,
                paid_tip.unwrap_or_default(),
            );
            BuilderMetrics::record_tip_per_gas(
                index.is_some(),
                coinbase_tip.is_some(),
                miner_fee as f64,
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

        mempool.report(report);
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_consensus::Header;
    use alloy_primitives::{B256, U256};
    use base_common_chains::BaseUpgrade;
    use base_common_consensus::{BaseTxEnvelope, Predeploys};
    use base_execution_chainspec::{BaseChainSpec, BaseChainSpecBuilder};
    use base_execution_evm::BaseEvmConfig;
    use base_mempool_actor::{
        ChainSource, Mempool, MempoolConfig, Verdict,
        test_utils::{
            CHAIN_ID, EXPIRY, GWEI, MemoryChain, hash_of, signer, transfer, with_predicates,
        },
    };
    use base_mempool_check::{Submission, test_utils::MemoryState};
    use base_observability_events::{
        TransactionEvent, TransactionEventCapture, TransactionEventProducer, TransactionEventType,
    };
    use reth_basic_payload_builder::PayloadConfig;
    use reth_ethereum_forks::ForkCondition;
    use reth_evm::execute::{BlockBuilder, BlockExecutor};
    use reth_payload_builder::PayloadId;
    use reth_primitives_traits::SealedHeader;
    use reth_revm::db::State;
    use revm::{
        database::{InMemoryDB, TransitionState},
        state::AccountInfo,
    };
    use serde_json::{Value, json};
    use tokio::runtime::Runtime;

    use super::tx_estimated_size_fjord_bytes;
    use crate::{
        BasePayloadBuilderAttributes,
        builder::{BasePayloadBuilderCtx, ExecutionInfo},
        config::BaseBuilderConfig,
        payload::EthPayloadBuilderAttributes,
    };

    const TRANSFER_GAS: u64 = 21_000;
    const DENIM_TIMESTAMP: u64 = 1;

    /// One build from a mempool holding `txs`, each from a sender funded at the mempool's head.
    /// The block's state funds only the senders in `funded`.
    struct Build {
        ctx: BasePayloadBuilderCtx<BaseEvmConfig, BaseChainSpec>,
        txs: Vec<Submission>,
        funded: Vec<u64>,
    }

    impl Build {
        /// Two plain transfers paying the best tips, then one validity-gated transfer, in the
        /// block's order, on a block with `gas_limit`.
        fn two_then_validity(gas_limit: u64) -> Self {
            let txs = vec![
                transfer(&signer(0), 0, 10 * GWEI, 3),
                transfer(&signer(1), 0, 10 * GWEI, 2),
                with_predicates(transfer(&signer(2), 0, 10 * GWEI, 1), vec![EXPIRY]),
            ];
            Self { ctx: Self::context(gas_limit), txs, funded: vec![0, 1, 2] }
        }

        /// One validity-gated transfer on a block with room for ten transfers, its sender funded
        /// in the block's state if `funded`.
        fn lone_validity(funded: bool) -> Self {
            let txs = vec![with_predicates(transfer(&signer(0), 0, 10 * GWEI, 1), vec![EXPIRY])];
            let funded = if funded { vec![0] } else { Vec::new() };
            Self { ctx: Self::context(10 * TRANSFER_GAS), txs, funded }
        }

        /// A Denim payload context whose block has `gas_limit`, with no transaction type newer
        /// than Denim active.
        fn context(gas_limit: u64) -> BasePayloadBuilderCtx<BaseEvmConfig, BaseChainSpec> {
            let chain_spec = Arc::new(
                BaseChainSpecBuilder::base_mainnet()
                    .with_fork(BaseUpgrade::Denim, ForkCondition::Timestamp(DENIM_TIMESTAMP))
                    .build(),
            );
            let parent =
                Arc::new(SealedHeader::seal_slow(Header { gas_limit, ..Default::default() }));
            let payload_id = PayloadId::new([0; 8]);
            let attributes = BasePayloadBuilderAttributes::<BaseTxEnvelope> {
                payload_attributes: EthPayloadBuilderAttributes {
                    id: payload_id,
                    parent: parent.hash(),
                    timestamp: DENIM_TIMESTAMP,
                    parent_beacon_block_root: Some(B256::ZERO),
                    ..Default::default()
                },
                gas_limit: Some(gas_limit),
                ..Default::default()
            };
            BasePayloadBuilderCtx {
                evm_config: BaseEvmConfig::base(Arc::clone(&chain_spec)),
                builder_config: BaseBuilderConfig::default(),
                chain_spec,
                config: PayloadConfig::new(parent, attributes, payload_id),
                cancel: Default::default(),
                best_payload: None,
            }
        }

        /// Runs the build and returns how many transactions it included and the events it
        /// journaled.
        fn run(mut self) -> (usize, Vec<TransactionEvent>) {
            let capture = TransactionEventCapture::install();
            let mut genesis = MemoryState::default();
            let mut db = InMemoryDB::default();
            for n in 0..self.txs.len() as u64 {
                genesis.fund(signer(n).address(), U256::from(u128::MAX));
            }
            for n in &self.funded {
                db.insert_account_info(
                    signer(*n).address(),
                    AccountInfo { balance: U256::from(u128::MAX), ..Default::default() },
                );
            }
            let chain = Arc::new(MemoryChain::new(genesis, BaseUpgrade::Jovian, &[]));
            let (mempool, threads) = Mempool::start(
                MempoolConfig::new(CHAIN_ID),
                Arc::clone(&chain) as Arc<dyn ChainSource>,
            )
            .expect("the mempool starts");
            let verdicts =
                Runtime::new().expect("a runtime").block_on(mempool.submit(self.txs.clone()));
            assert_eq!(verdicts, vec![Verdict::Held; self.txs.len()]);
            let parent = self.ctx.config.parent_header.header().clone();
            self.ctx.config.parent_header = Arc::new(SealedHeader::new(parent, chain.tip_hash()));

            let mut state = State::builder().with_database(db).with_bundle_update().build();
            state.load_cache_account(Predeploys::L1_BLOCK_INFO).expect("in-memory load");
            let mut builder = self.ctx.block_builder(&mut state).expect("block builder");
            let mut info = ExecutionInfo::default();
            self.ctx
                .execute_mempool_transactions(
                    &mut info,
                    &mut builder,
                    &mempool,
                    &TransitionState::default(),
                )
                .expect("in-memory execution cannot fail");
            let included = builder.executor().receipts().len();
            mempool.stop();
            threads.join().expect("the mempool threads end");
            (included, capture.events())
        }
    }

    /// The events the builder journaled for `tx`.
    fn events_of(events: &[TransactionEvent], tx: &Submission) -> Vec<TransactionEventType> {
        let hash = hash_of(tx);
        events
            .iter()
            .filter(|event| {
                event.producer == TransactionEventProducer::BaseBuilder
                    && event.tx_hash == Some(hash)
            })
            .map(|event| event.event_type)
            .collect()
    }

    /// The type and data of each event the builder journaled for `tx`, without the parent hash.
    fn journal_of(
        events: &[TransactionEvent],
        tx: &Submission,
    ) -> Vec<(TransactionEventType, Value)> {
        let hash = hash_of(tx);
        events
            .iter()
            .filter(|event| {
                event.producer == TransactionEventProducer::BaseBuilder
                    && event.tx_hash == Some(hash)
            })
            .map(|event| {
                let mut data = event.data.clone();
                assert!(data.remove("parent_hash").is_some());
                (event.event_type, Value::Object(data))
            })
            .collect()
    }

    /// The estimated compressed size of each of `txs`, which counts toward the block's DA limit.
    fn da_sizes(txs: &[Submission]) -> Vec<u64> {
        txs.iter().map(|tx| tx_estimated_size_fjord_bytes(&tx.raw)).collect()
    }

    /// A block with gas left for no transfer stops the walk, even with gas left for a Base
    /// transaction's floor, when no Base transaction is active: the validity candidate after
    /// the block filled is never looked at, so it gets no event.
    #[test]
    fn a_block_full_by_gas_stops_the_walk() {
        let build = Build::two_then_validity(2 * TRANSFER_GAS + TRANSFER_GAS - 1);
        let validity = build.txs[2].clone();

        let (included, events) = build.run();

        assert_eq!(included, 2);
        assert_eq!(events_of(&events, &validity), []);
    }

    /// A block with DA room left for no transaction stops the walk, with gas to spare.
    #[test]
    fn a_block_full_by_da_stops_the_walk() {
        let build = Build::two_then_validity(10 * TRANSFER_GAS);
        let da = da_sizes(&build.txs);
        let room = da[0] + da[1] + tx_estimated_size_fjord_bytes(&[]) - 1;
        build.ctx.builder_config.da_config.set_max_block_size(room);
        let validity = build.txs[2].clone();

        let (included, events) = build.run();

        assert_eq!(included, 2);
        assert_eq!(events_of(&events, &validity), []);
    }

    /// A transaction that still fits the block is included: the walk stops only once the
    /// smallest transaction cannot fit.
    #[test]
    fn a_transaction_that_fits_the_rest_of_the_block_is_included() {
        let build = Build::two_then_validity(3 * TRANSFER_GAS);
        build.ctx.builder_config.da_config.set_max_block_size(da_sizes(&build.txs).iter().sum());
        let validity = build.txs[2].clone();

        let (included, events) = build.run();

        assert_eq!(included, 3);
        assert_eq!(events_of(&events, &validity), [TransactionEventType::BuilderAccepted]);
    }

    /// A validity candidate the block has no room for now is journaled as deferred, with the
    /// reason and its detail.
    #[test]
    fn a_validity_candidate_left_out_for_now_is_deferred_with_its_detail() {
        let mut build = Build::lone_validity(true);
        build.ctx.builder_config.max_uncompressed_block_size = Some(1);
        let validity = build.txs[0].clone();

        let (included, events) = build.run();

        assert_eq!(included, 0);
        let data = json!({
            "builder_mode": "native",
            "source_queue": "txpool_best",
            "defer_reason": "block_uncompressed_size_exceeded",
            "defer_detail": "transaction does not fit the remaining uncompressed block size budget",
        });
        assert_eq!(journal_of(&events, &validity), [(TransactionEventType::BuilderDeferred, data)]);
    }

    /// A validity candidate the EVM refuses is journaled as rejected for good.
    #[test]
    fn a_validity_candidate_the_evm_refuses_is_rejected() {
        let build = Build::lone_validity(false);
        let validity = build.txs[0].clone();

        let (included, events) = build.run();

        assert_eq!(included, 0);
        let data = json!({
            "builder_mode": "native",
            "source_queue": "txpool_best",
            "rejection_reason": "invalid_transaction",
            "rejection_detail": "transaction failed EVM validation",
            "permanent": true,
        });
        assert_eq!(journal_of(&events, &validity), [(TransactionEventType::BuilderRejected, data)]);
    }
}
