//! Base block executor for EVM2.

use alloc::vec::Vec;

use alloy_consensus::{Eip658Value, Receipt, Transaction, transaction::Recovered};
use alloy_eips::eip2718::{EIP8141_TX_TYPE_ID, Typed2718};
use alloy_primitives::{
    B256, Bytes,
    map::{AddressMap, Entry},
};
use base_common_consensus::{BaseReceiptEnvelope, DepositReceipt};
use base_common_genesis::BaseFeature;
use evm2::{
    BlockStateAccumulator, DatabaseError, Evm, EvmFeatures, SpecId, TxResult,
    block::{
        AccountUpdate, BlockState, GasOutput, StateUpdate, TransactionChanges,
        bundle_state::StorageSlot,
    },
    ethereum::eip8141::FrameGas,
    evm::{
        BEACON_ROOTS_ADDRESS, HISTORY_STORAGE_ADDRESS, StateChangeSink, StateChangeSource, SystemTx,
    },
    registry::{HandlerError, HandlerResult},
};

use crate::{BaseEvmTypes, BaseForkActivations, BaseTime, Canyon, transaction::BaseTxEnvelope};

/// Error returned when a block's cumulative gas used would overflow `u64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CumulativeGasOverflow;

impl core::fmt::Display for CumulativeGasOverflow {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("block cumulative gas used overflowed u64")
    }
}

impl core::error::Error for CumulativeGasOverflow {}

/// Error returned when a block's pre-execution block-boundary state is invalid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreExecutionError {
    /// A post-Cancun block did not carry a parent beacon block root. EIP-4788 requires every
    /// post-Cancun block to supply one, so its absence makes the block invalid.
    MissingParentBeaconBlockRoot,
    /// A Cancun genesis block (number 0) carried a non-zero parent beacon block root. EIP-4788
    /// requires the genesis beacon root to be zero.
    CancunGenesisParentBeaconBlockRootNotZero {
        /// The non-zero parent beacon block root the genesis block carried.
        parent_beacon_block_root: B256,
    },
}

impl core::fmt::Display for PreExecutionError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::MissingParentBeaconBlockRoot => {
                f.write_str("missing parent beacon block root for post-Cancun block")
            }
            Self::CancunGenesisParentBeaconBlockRootNotZero { parent_beacon_block_root } => write!(
                f,
                "Cancun genesis parent beacon block root must be zero, got {parent_beacon_block_root}"
            ),
        }
    }
}

impl core::error::Error for PreExecutionError {}

/// Error returned when a transaction's reserved gas exceeds the block's remaining gas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockGasLimitExceeded {
    /// The transaction's gas limit.
    pub transaction_gas_limit: u64,
    /// Remaining capacity in the dimension that rejected the transaction.
    pub block_available_gas: u64,
}

impl core::fmt::Display for BlockGasLimitExceeded {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "transaction gas limit {} is more than the block's available gas {}",
            self.transaction_gas_limit, self.block_available_gas
        )
    }
}

impl core::error::Error for BlockGasLimitExceeded {}

/// Error returned when a transaction's Jovian DA footprint exceeds the block's remaining DA
/// footprint budget.
///
/// Mirrors the reference `BaseBlockExecutionError::TransactionDaFootprintAboveGasLimit`: from
/// Jovian, each non-deposit transaction's DA footprint (its FastLZ-estimated compressed size times
/// the DA-footprint gas scalar) is metered against the block gas limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DaFootprintAboveGasLimit {
    /// The transaction's DA footprint.
    pub transaction_da_footprint: u64,
    /// The block's remaining DA footprint budget (block gas limit minus accumulated DA footprint).
    pub available_block_da_footprint: u64,
}

impl core::fmt::Display for DaFootprintAboveGasLimit {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "transaction DA footprint {} is more than the block's available DA footprint {}",
            self.transaction_da_footprint, self.available_block_da_footprint
        )
    }
}

impl core::error::Error for DaFootprintAboveGasLimit {}

/// Block-boundary context for pre-execution system calls.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BaseBlockExecutionCtx {
    /// Header extra data.
    pub extra_data: Bytes,
    /// The parent block hash, stored by the EIP-2935 block-hashes contract (Prague onwards).
    pub parent_hash: B256,
    /// The parent beacon block root, stored by the EIP-4788 beacon-roots contract (Cancun
    /// onwards). Required for every post-Cancun non-genesis block; `None` is only valid before
    /// Cancun. A post-Cancun `None` is rejected by [`BaseBlockExecutor::apply_pre_execution`].
    pub parent_beacon_block_root: Option<B256>,
}

/// Receipt and capacity counters shared by native execution and detached Reth commits.
#[derive(Debug, Default)]
pub struct BaseBlockGas {
    cumulative: u64,
    regular: u64,
    state: u64,
}

impl BaseBlockGas {
    /// Header gas used. Before Amsterdam only the receipt counter drives capacity.
    pub fn gas_used(&self) -> u64 {
        self.regular.max(self.state)
    }

    /// Reserves regular gas up to the execution cap and the full limit for state.
    /// The cumulative receipt total is not an additional Amsterdam capacity limit.
    pub fn validate(
        &self,
        evm: &Evm<'_, BaseEvmTypes>,
        transaction_gas_limit: u64,
    ) -> Result<(), BlockGasLimitExceeded> {
        let limit = evm.block().gas_limit.saturating_to::<u64>();
        let regular = limit.saturating_sub(self.regular);
        let state = limit.saturating_sub(self.state);
        let (_, regular_cap) = evm.version().tx_gas_caps();
        let block_available_gas = if transaction_gas_limit.min(regular_cap) > regular {
            regular
        } else if transaction_gas_limit > state {
            state
        } else {
            return Ok(());
        };
        Err(BlockGasLimitExceeded { transaction_gas_limit, block_available_gas })
    }

    /// Frame reservations are independent; their sum need not fit either dimension.
    pub fn validate_frame(
        &self,
        evm: &Evm<'_, BaseEvmTypes>,
        gas: FrameGas,
    ) -> Result<(), BlockGasLimitExceeded> {
        let limit = evm.block().gas_limit.saturating_to::<u64>();
        for (transaction_gas_limit, used) in
            [(gas.execution, self.regular), (gas.state, self.state)]
        {
            let block_available_gas = limit.saturating_sub(used);
            if transaction_gas_limit > block_available_gas {
                return Err(BlockGasLimitExceeded { transaction_gas_limit, block_available_gas });
            }
        }
        Ok(())
    }

    /// Records one committed transaction and returns its receipt and capacity deltas.
    pub fn record(
        &mut self,
        result: &TxResult<BaseEvmTypes>,
        separate: bool,
    ) -> Result<GasOutput, CumulativeGasOverflow> {
        let used = result.tx_gas_used();
        // EIP-7778 counts regular gas before both refunds and Base billing.
        let gas = if separate {
            GasOutput::new_with_regular(
                used,
                result.ext.regular_gas.unwrap_or_else(|| result.execution_gas_spent()),
                result.state_gas_spent(),
            )
        } else {
            GasOutput::new(used, 0)
        };
        *self = Self {
            cumulative: self.cumulative.checked_add(used).ok_or(CumulativeGasOverflow)?,
            regular: self
                .regular
                .checked_add(gas.regular_gas_used())
                .ok_or(CumulativeGasOverflow)?,
            state: self.state.checked_add(gas.state_gas_used()).ok_or(CumulativeGasOverflow)?,
        };
        Ok(gas)
    }

    /// Running receipt total, independent of block capacity under EIP-8037.
    pub const fn cumulative_gas_used(&self) -> u64 {
        self.cumulative
    }
}

/// The outcome of executing a block's transactions: one receipt per transaction (in order) and
/// the total gas used.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockExecutionResult {
    /// The transaction receipts, in execution order.
    pub receipts: Vec<BaseReceiptEnvelope>,
    /// Header gas used, the larger of the regular and state totals from Amsterdam.
    pub gas_used: u64,
    /// The block's accumulated Jovian DA footprint (zero before Jovian). Surfaced in the block
    /// result as `blob_gas_used`, mirroring the reference.
    pub blob_gas_used: u64,
}

/// Executes a Base block's transactions on an EVM2 [`Evm`], building receipts and accumulating
/// the block's state delta.
///
/// The flow is [`apply_pre_execution`](Self::apply_pre_execution) (block-boundary system calls),
/// then [`apply_transition_hooks`](Self::apply_transition_hooks) (the Canyon/Denim
/// irregular state transitions), then [`execute_transaction`](Self::execute_transaction) per
/// transaction (running it through the registry, building its receipt with running cumulative gas,
/// and committing its state into a [`BlockStateAccumulator`]), then [`finish`](Self::finish).
#[derive(Debug)]
pub struct BaseBlockExecutor<'a> {
    evm: Evm<'a, BaseEvmTypes>,
    ctx: BaseBlockExecutionCtx,
    block_state: BlockStateAccumulator,
    receipts: Vec<BaseReceiptEnvelope>,
    gas: BaseBlockGas,
    da_footprint_used: u64,
}

impl<'a> BaseBlockExecutor<'a> {
    /// Creates a block executor over `evm` with the given block-boundary context.
    pub fn new(evm: Evm<'a, BaseEvmTypes>, ctx: BaseBlockExecutionCtx) -> Self {
        Self {
            evm,
            ctx,
            block_state: BlockStateAccumulator::new(),
            receipts: Vec::new(),
            gas: BaseBlockGas::default(),
            da_footprint_used: 0,
        }
    }

    /// Applies the block-boundary pre-execution system calls, in the reference order: the
    /// EIP-2935 block-hashes call (Prague onwards) then the EIP-4788 beacon-roots call (Cancun
    /// onwards). Each is a system call whose state changes are committed into the block state; if
    /// the target system contract is not deployed, the call is a no-op.
    ///
    /// The genesis block (number 0) runs neither call, matching the reference: EIP-2935 no-ops at
    /// genesis, and EIP-4788 requires the genesis beacon root to be zero and performs no system
    /// call. A post-Cancun block that carries no parent beacon block root, or a Cancun genesis
    /// block whose beacon root is non-zero, is rejected as invalid ([`PreExecutionError`]).
    pub fn apply_pre_execution(&mut self) -> HandlerResult<()> {
        let spec = self.evm.spec_id();
        // The genesis block never runs the pre-execution system calls, matching the reference.
        let is_genesis = self.evm.block().number.is_zero();

        // EIP-2935 block-hashes call (Prague onwards), skipped at genesis.
        if (spec as u8) >= (SpecId::PRAGUE as u8) && !is_genesis {
            let data = Bytes::copy_from_slice(self.ctx.parent_hash.as_slice());
            let executed = self.evm.system_call(SystemTx::new(HISTORY_STORAGE_ADDRESS, data))?;
            let _ = executed.commit_to(&mut self.block_state);
        }

        // EIP-4788 beacon-roots call (Cancun onwards). A post-Cancun block must carry a parent
        // beacon block root; at genesis that root must be zero and no system call runs.
        if (spec as u8) >= (SpecId::CANCUN as u8) {
            let root = self.ctx.parent_beacon_block_root.ok_or_else(|| {
                HandlerError::external(PreExecutionError::MissingParentBeaconBlockRoot)
            })?;
            if is_genesis {
                if !root.is_zero() {
                    return Err(HandlerError::external(
                        PreExecutionError::CancunGenesisParentBeaconBlockRootNotZero {
                            parent_beacon_block_root: root,
                        },
                    ));
                }
            } else {
                let data = Bytes::copy_from_slice(root.as_slice());
                let executed = self.evm.system_call(SystemTx::new(BEACON_ROOTS_ADDRESS, data))?;
                let _ = executed.commit_to(&mut self.block_state);
            }
        }
        Ok(())
    }

    /// Applies the Base transition-block irregular state changes, in the reference order: the
    /// Canyon create2-deployer force-deploy and the Denim `BaseTime` predeploy install.
    /// Each is fork-gated at this block's timestamp and commits its changes to the block state.
    /// Must run after
    /// [`apply_pre_execution`](Self::apply_pre_execution) and before any transactions.
    pub fn apply_transition_hooks(
        &mut self,
        chain_spec: &impl BaseForkActivations,
    ) -> HandlerResult<()> {
        let timestamp = self.evm.block().timestamp.saturating_to::<u64>();
        Canyon::ensure_create2_deployer(
            chain_spec,
            timestamp,
            &mut self.evm,
            &mut self.block_state,
        )?;
        BaseTime::ensure_predeploy(chain_spec, timestamp, &mut self.evm, &mut self.block_state)?;
        Ok(())
    }

    /// Drains system calls and fork transitions into `state` before transaction execution.
    ///
    /// The EVM overlay already contains these writes. Only the block bundle and optional
    /// state hook need them. A failed database read leaves the accumulator intact.
    pub fn commit_pre_execution_changes(
        &mut self,
        state: &mut BlockState,
        hook: Option<&mut dyn FnMut(StateUpdate)>,
    ) -> Result<(), DatabaseError> {
        let native = &self.block_state;
        if native.is_empty() {
            return Ok(());
        }
        let mut changes = TransactionChanges::default();
        let Ok(()) = native.visit(&mut changes);
        let mut accounts = AddressMap::default();
        for (address, delta) in native.accounts() {
            accounts.insert(
                address,
                AccountUpdate {
                    address,
                    original: delta.original.clone(),
                    current: delta.current.clone(),
                    created: delta.original.is_none() && delta.current.is_some(),
                    wiped: false,
                    storage: Default::default(),
                },
            );
        }

        // The accumulator omits unchanged headers. Without an account read, TransactionChanges
        // would commit an empty header for a storage-only write (e.g. the Denim proxy link).
        for address in native.storage_wipes().chain(native.storage().map(|(key, _)| key.address()))
        {
            if let Entry::Vacant(entry) = accounts.entry(address) {
                let info = self.evm.state_mut().account_info_untracked(&address)?;
                let Ok(()) = changes.account_read(address, info.as_ref());
                entry.insert(AccountUpdate {
                    address,
                    original: info.clone(),
                    current: info,
                    created: false,
                    wiped: false,
                    storage: Default::default(),
                });
            }
        }
        state.commit(&changes);
        if let Some(hook) = hook {
            for address in native.storage_wipes() {
                accounts.get_mut(&address).expect("wipe account").wiped = true;
            }
            for (key, slot) in native.storage() {
                accounts
                    .get_mut(&key.address())
                    .expect("storage account")
                    .storage
                    .push((key.key(), StorageSlot::new_changed(slot.original, slot.current)));
            }
            hook(StateUpdate { accounts: accounts.into_values().collect() });
        }
        self.block_state = BlockStateAccumulator::new();
        Ok(())
    }

    /// Returns the EVM.
    pub const fn evm(&self) -> &Evm<'a, BaseEvmTypes> {
        &self.evm
    }

    /// Returns a mutable reference to the EVM, e.g. to seed accounts before execution.
    pub const fn evm_mut(&mut self) -> &mut Evm<'a, BaseEvmTypes> {
        &mut self.evm
    }

    /// Executes `tx`, appending its receipt (with running cumulative gas) and committing its
    /// state changes into the block-state accumulator.
    pub fn execute_transaction(&mut self, tx: &Recovered<BaseTxEnvelope>) -> HandlerResult<()> {
        let ty = tx.ty();
        let is_deposit = tx.is_deposit();
        let signer = tx.signer();

        // Pre-Regolith deposits are exempt from the block gas limit check.
        if let Some(frame) =
            tx.frame_transaction().filter(|_| self.evm.version().feature(EvmFeatures::EIP8141))
        {
            let gas = FrameGas::calculate(frame, self.evm.version())?;
            self.gas.validate_frame(&self.evm, gas).map_err(HandlerError::external)?;
        } else if !is_deposit
            || self.evm.config_spec_id().is_feature_enabled(BaseFeature::DepositGasAccounting)
        {
            self.gas.validate(&self.evm, tx.gas_limit()).map_err(HandlerError::external)?;
        }
        let block_gas_limit = self.evm.block().gas_limit.saturating_to::<u64>();

        // From Jovian, meter each non-deposit transaction's DA footprint against the block's DA
        // footprint budget (the block gas limit less what earlier transactions consumed). Deposits
        // are exempt. Accumulated below into `da_footprint_used` (surfaced as `blob_gas_used`).
        let tx_da_footprint = if self
            .evm
            .config_spec_id()
            .is_feature_enabled(BaseFeature::DaFootprint)
            && !is_deposit
        {
            let enveloped = tx.enveloped().map(|bytes| bytes.as_ref()).unwrap_or_default();
            let footprint = self.evm.block().ext.jovian_da_footprint(enveloped);
            let available = block_gas_limit.saturating_sub(self.da_footprint_used);
            if footprint > available {
                return Err(HandlerError::external(DaFootprintAboveGasLimit {
                    transaction_da_footprint: footprint,
                    available_block_da_footprint: available,
                }));
            }
            footprint
        } else {
            0
        };

        // The deposit receipt records the depositor's nonce *before* the deposit executes (and
        // bumps it), read untracked so it does not perturb execution. Matches the reference.
        let deposit_nonce = if is_deposit
            && self.evm.config_spec_id().is_feature_enabled(BaseFeature::DepositNonce)
        {
            let nonce = self
                .evm
                .state_mut()
                .account_info_untracked(&signer)?
                .map(|info| info.nonce)
                .unwrap_or_default();
            Some(nonce)
        } else {
            None
        };

        let separate = self.evm.version().feature(EvmFeatures::EIP8037);
        let executed = self.evm.transact(tx)?;
        let result = executed.result();
        self.gas.record(result, separate).map_err(HandlerError::external)?;
        let cumulative_gas_used = self.gas.cumulative_gas_used();
        // Accumulate the DA footprint metered above (zero for deposits and before Jovian).
        self.da_footprint_used = self.da_footprint_used.saturating_add(tx_da_footprint);
        let result = executed.commit_to(&mut self.block_state);
        if ty == EIP8141_TX_TYPE_ID {
            let frame = result.frame.expect("frame handler produces native receipt data");
            self.receipts
                .push(BaseReceiptEnvelope::Eip8141(frame.into_receipt(cumulative_gas_used).into()));
            return Ok(());
        }

        let receipt = Receipt {
            status: Eip658Value::Eip658(result.status),
            cumulative_gas_used,
            logs: result.logs,
        };
        let envelope = if is_deposit {
            // The deposit receipt version is set once Canyon is active.
            let deposit_receipt_version = self
                .evm
                .config_spec_id()
                .is_feature_enabled(BaseFeature::DepositReceiptVersion)
                .then_some(1);
            BaseReceiptEnvelope::Deposit(
                DepositReceipt { inner: receipt, deposit_nonce, deposit_receipt_version }
                    .with_bloom(),
            )
        } else {
            let receipt = receipt.with_bloom();
            match ty {
                1 => BaseReceiptEnvelope::Eip2930(receipt),
                2 => BaseReceiptEnvelope::Eip1559(receipt),
                4 => BaseReceiptEnvelope::Eip7702(receipt),
                // Legacy (type 0) uses the legacy receipt shape. These type bytes mirror the
                // handlers registered in tx_registry(); the assert flags any registered type that
                // gains a handler but not a receipt arm here (which would mis-type its receipt).
                other => {
                    debug_assert_eq!(other, 0, "unmapped standard tx type {other:#x} in receipts");
                    BaseReceiptEnvelope::Legacy(receipt)
                }
            }
        };
        self.receipts.push(envelope);
        Ok(())
    }

    /// Finalizes the block, returning the EVM, the execution result (receipts + gas used), and
    /// the accumulated block-state delta.
    pub fn finish(self) -> (Evm<'a, BaseEvmTypes>, BlockExecutionResult, BlockStateAccumulator) {
        let result = BlockExecutionResult {
            receipts: self.receipts,
            gas_used: self.gas.gas_used(),
            blob_gas_used: self.da_footprint_used,
        };
        (self.evm, result, self.block_state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refunds_reduce_receipt_gas_but_not_amsterdam_capacity() {
        let result = TxResult::<BaseEvmTypes> {
            total_gas_spent: 50_000,
            refunded: 10_000,
            ..Default::default()
        };
        let mut legacy = BaseBlockGas::default();
        legacy.record(&result, false).unwrap();
        assert_eq!(legacy.cumulative_gas_used(), 40_000);
        assert_eq!(legacy.gas_used(), 40_000);
        let mut amsterdam = BaseBlockGas::default();
        let delta = amsterdam.record(&result, true).unwrap();
        assert_eq!(delta.tx_gas_used(), 40_000);
        assert_eq!(delta.regular_gas_used(), 50_000);
        assert_eq!(amsterdam.cumulative_gas_used(), 40_000);
        assert_eq!(amsterdam.gas_used(), 50_000);
    }
}
