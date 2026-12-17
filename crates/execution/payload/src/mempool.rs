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
    Evm as AlloyEvm, InvalidTxError,
    block::{CommitChanges, TxResult},
};
use alloy_primitives::{Address, B256, U256, map::HashMap};
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::{BasePooledTransaction, CoinbaseTip, DepositReceiptExt, Predeploys};
use base_common_evm::{BaseSpecId, BaseTime, L1BlockInfo, MeteredGas};
use base_common_flz::tx_estimated_size_fjord_bytes;
use base_execution_base_tx::{IntrinsicGas, TxBaseGasSchedule};
use base_mempool::{Condition, Conditional, Key, LaneKey, Standing, StorageSlot, Wakeable};
use base_mempool_actor::{BuildAttributes, BuildView, Candidate, KeyWakeables, Mempool, Report};
use base_mempool_check::PooledTx;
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
    builder::{BasePayloadBuilderCtx, ExecutionInfo},
};

/// One block's pick from the mempool: the Ready transactions at the parent in the pool's order,
/// and the Parked ones the block's writes make Ready, each at its standing. A woken transaction
/// ranks below the transactions before it in its lane, so it comes after them, and a backrun
/// lands right after the write it waits for.
///
/// A lane skipped in the block stays out: its later transactions would fail on the nonce.
///
/// The selection takes a copy of a key's wakeables on its first write to the key and visits each
/// wakeable record at most once: it wakes it or, if set after the view, drops it. So each write
/// costs the active fields filed under its key, and the block's waking work is bounded by that
/// plus one visit per wakeable record, however often its writes move a key. A woken transaction
/// whose condition a later write falsified before it came up is a false wake: it is skipped, and
/// is not woken again until it has been Ready at a head. Nothing behind it in its lane is in the
/// selection, so skipping its lane costs nothing.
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
    woken: BinaryHeap<(Standing, usize)>,
    wakeables: Vec<Arc<Wakeable<PooledTx>>>,
    /// Every key the block changed so far, with what is left of its wakeables.
    by_key: HashMap<Key, KeyWakeables>,
    skipped: HashSet<LaneKey>,
}

impl<'a> MempoolSelection<'a> {
    /// The pick from `view`, waking from `mempool`.
    pub fn new(mempool: &'a Mempool, view: BuildView) -> Self {
        Self {
            mempool,
            parent: view.parent.hash,
            seq: view.seq,
            base_fee_per_gas: view.env.base_fee_per_gas,
            ready: view.txs.into_iter().peekable(),
            woken: BinaryHeap::new(),
            wakeables: Vec::new(),
            by_key: HashMap::default(),
            skipped: HashSet::new(),
        }
    }

    /// The best transaction left that is not in a lane skipped in the block.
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
                Candidate {
                    tx: Arc::clone(&woken.tx),
                    standing,
                    lane: woken.lane,
                    unmet: woken.unmet,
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
        let (mempool, parent, seq) = (self.mempool, self.parent, self.seq);
        let wakeables =
            self.by_key.entry(key).or_insert_with(|| mempool.wakeables(key, parent, seq));
        for woken in wakeables.wake(old, new) {
            let standing = woken.standing(self.base_fee_per_gas);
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
    /// block's state so far. Only a condition on a key the block wrote is read from `db`; the
    /// others keep their truth at the parent.
    pub fn conditions_hold<DB: Database>(
        &self,
        conditions: impl IntoIterator<Item = (Condition, bool)>,
        db: &mut DB,
    ) -> Result<bool, DB::Error> {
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
                return Ok(false);
            }
        }
        Ok(true)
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
    /// A skipped transaction takes the rest of its lane with it. One whose condition a write of
    /// this block falsified is skipped silently, or reported as a false wake if it was woken. One
    /// the EVM fails, Ready or woken, is skipped if a write of this block explains the failure,
    /// and rejected otherwise. The build sends its false wakes and rejections to the pool in one
    /// report, before it returns, so the pool files the report at this parent.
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
        let mut selection = MempoolSelection::new(mempool, view);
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
            match selection.conditions_hold(
                pooled.state_conditions(candidate.unmet),
                builder.evm_mut().db_mut(),
            ) {
                Ok(true) => {}
                Ok(false) => {
                    trace!(target: "payload_builder", tx_hash = %tx_hash, "skipping transaction whose condition this block falsified");
                    // A woken one is not woken again until it has been Ready at a head, so no
                    // build evaluates it again on writes alone. One whose conditions held but
                    // did not fit is woken again: a later block may have block room for it.
                    if candidate.is_woken() {
                        report.false_wakes.push(tx_hash);
                    }
                    selection.skip(lane);
                    continue;
                }
                Err(error) => {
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
                Ok(Some(gas_output)) => gas_output,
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
