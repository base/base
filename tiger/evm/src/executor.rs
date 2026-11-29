//! Base block executor for EVM2.

use alloy_consensus::{Eip658Value, Receipt, transaction::Recovered};
use alloy_eips::eip2718::Typed2718;
use alloy_primitives::{Address, B256, Bytes, U256, address};
use base_common_consensus::{BASE_TX_TYPE_ID, BaseReceiptEnvelope, DepositReceipt, TxBaseReceipt};
use base_common_genesis::BaseFeature;
use base_common_l1_fees::L1FeeParams;
use evm2::{
    BlockStateAccumulator, Evm, ExecutedTx, SpecId, TxResultWithState,
    evm::{DynDatabase, NoopChangeSink, StateChangeSink, StateChangeSource, Tee},
    env::BlockEnv,
    evm::{BEACON_ROOTS_ADDRESS, HISTORY_STORAGE_ADDRESS, SystemTx},
    interpreter::InstrStop,
    registry::{HandlerError, HandlerResult},
};

use crate::{
    BaseBlockExecutionCtx, BaseEvmTypes, BaseForkActivations, BaseTime, BlockGasLimitExceeded, Canyon, ChainSpec,
    CumulativeGasOverflow, DaFootprintAboveGasLimit, Everest, IntrinsicGas, L1BlockInfo, PreExecutionError,
    transaction::BaseTxEnvelope,
};

/// The caller of system calls (EIP-4788, EIP-2935).
const SYSTEM_ADDRESS: Address = address!("0xfffffffffffffffffffffffffffffffffffffffe");

/// The header fields of a block that its execution depends on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockEnvInput {
    /// Block number.
    pub number: u64,
    /// Block timestamp in seconds.
    pub timestamp: u64,
    /// Fee recipient.
    pub coinbase: Address,
    /// `prevRandao` (the header's mix hash).
    pub prev_randao: B256,
    /// Block gas limit.
    pub gas_limit: u64,
    /// Base fee per gas.
    pub base_fee: u64,
    /// Parent block hash.
    pub parent_hash: B256,
    /// Parent beacon block root (from Ecotone).
    pub parent_beacon_block_root: Option<B256>,
}

/// The outcome of executing a block's transactions: one receipt per transaction (in order) and
/// the total gas used.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockExecutionResult {
    /// The transaction receipts, in execution order.
    pub receipts: Vec<BaseReceiptEnvelope>,
    /// Each transaction's return data on success, revert bytes on `REVERT`, empty on a halt.
    pub outputs: Vec<Bytes>,
    /// The block's cumulative gas used (the last receipt's cumulative gas, or zero).
    pub gas_used: u64,
    /// The block's accumulated Jovian DA footprint (zero before Jovian). Surfaced in the block
    /// result as `blob_gas_used`, mirroring the reference.
    pub blob_gas_used: u64,
}

/// Executes a Base block's transactions on an EVM2 [`Evm`], building receipts and accumulating
/// the block's state delta.
///
/// The flow is [`apply_pre_execution`](Self::apply_pre_execution) (block-boundary system calls),
/// then [`apply_transition_hooks`](Self::apply_transition_hooks) (the Canyon/Denim/Everest
/// irregular state transitions), then [`execute_transaction`](Self::execute_transaction) per
/// transaction (running it through the registry, building its receipt with running cumulative gas,
/// and committing its state into a [`BlockStateAccumulator`]), then [`finish`](Self::finish). The
/// Base transaction path and the Jovian DA-footprint checks are layered on in follow-up work.
#[derive(Debug)]
pub struct BaseBlockExecutor<'a> {
    evm: Evm<'a, BaseEvmTypes>,
    ctx: BaseBlockExecutionCtx,
    block_state: BlockStateAccumulator,
    /// Accounts whose storage a transaction run by [`Self::execute_transaction_reading`] wiped
    /// or deleted, whose slots evm2 then serves as zero without reading the database.
    wiped: Vec<Address>,
    receipts: Vec<BaseReceiptEnvelope>,
    outputs: Vec<Bytes>,
    gas_used: u64,
    da_footprint_used: u64,
    /// Whether the block's L1 fee parameters have been read (see [`L1BlockInfo`]).
    l1_loaded: bool,
}

impl<'a> BaseBlockExecutor<'a> {
    /// Creates a block executor over `evm` with the given block-boundary context.
    pub fn new(evm: Evm<'a, BaseEvmTypes>, ctx: BaseBlockExecutionCtx) -> Self {
        Self {
            evm,
            ctx,
            block_state: BlockStateAccumulator::new(),
            wiped: Vec::new(),
            receipts: Vec::new(),
            outputs: Vec::new(),
            gas_used: 0,
            da_footprint_used: 0,
            l1_loaded: false,
        }
    }

    /// Creates the EVM for a block and a block executor over it, with the block's
    /// pre-execution system calls and upgrade transitions applied.
    pub fn for_block(
        chain: &ChainSpec,
        env: &BlockEnvInput,
        database: impl DynDatabase + 'a,
    ) -> HandlerResult<Self> {
        let spec = chain.spec_at(env.timestamp);
        let block = BlockEnv::<BaseEvmTypes> {
            number: U256::from(env.number),
            beneficiary: env.coinbase,
            timestamp: U256::from(env.timestamp),
            gas_limit: U256::from(env.gas_limit),
            basefee: U256::from(env.base_fee),
            prevrandao: env.prev_randao.into(),
            ..BlockEnv::<BaseEvmTypes>::default()
        };
        let evm = Evm::new_with_execution_config(
            BaseEvmTypes::execution_config(spec, chain.chain_id),
            spec,
            block,
            BaseEvmTypes::tx_registry(spec),
            database,
            BaseEvmTypes::precompiles(spec, chain),
        );
        let ctx = BaseBlockExecutionCtx {
            parent_hash: env.parent_hash,
            parent_beacon_block_root: env.parent_beacon_block_root,
        };
        let mut executor = Self::new(evm, ctx);
        executor.apply_pre_execution()?;
        executor.apply_transition_hooks(chain)?;
        Ok(executor)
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
        self.evm.ext_mut().tx_origin = SYSTEM_ADDRESS;
        // base-reth's system calls load their caller, so the system address (absent) is a read
        // of the block: its proof is in the execution witness and its root computation.
        if (spec as u8) >= (SpecId::CANCUN as u8) && !is_genesis {
            self.evm.state_mut().account_info_untracked(&SYSTEM_ADDRESS).map_err(HandlerError::Fatal)?;
        }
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
    /// Canyon create2-deployer force-deploy, the Denim `BaseTime` predeploy install, then the
    /// Everest Base transaction system-account stub. Each is fork-gated on `chain_spec` at this
    /// block's timestamp and commits its state into the block state. Must run after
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
        Everest::ensure_base_tx_system_accounts(
            chain_spec,
            timestamp,
            &mut self.evm,
            &mut self.block_state,
        )?;
        Ok(())
    }

    /// Returns the EVM.
    pub const fn evm(&self) -> &Evm<'a, BaseEvmTypes> {
        &self.evm
    }

    /// Executes `tx`, appending its receipt (with running cumulative gas) and committing its
    /// state changes into the block-state accumulator.
    pub fn execute_transaction(&mut self, tx: &Recovered<BaseTxEnvelope>) -> HandlerResult<()> {
        self.execute_transaction_observed(tx, &mut NoopChangeSink::default())
    }

    /// [`Self::execute_transaction`], also streaming the transaction's committed state changes
    /// into `observer` (nothing when it fails), so work on the block's changes, such as its
    /// state root, can start before the block ends.
    pub fn execute_transaction_observed(
        &mut self,
        tx: &Recovered<BaseTxEnvelope>,
        observer: &mut impl StateChangeSink<Error = core::convert::Infallible>,
    ) -> HandlerResult<()> {
        self.execute_with(tx, |executed, block_state| {
            let Ok(_) = executed.commit_with(&mut Tee::new(block_state, observer));
        })
    }

    /// [`Self::execute_transaction`] without committing the transaction: its result and state
    /// changes, while the EVM still holds the state before it, as the RPC tracers read them.
    /// [`Self::commit_detached`] commits it.
    pub fn execute_transaction_detached(
        &mut self,
        tx: &Recovered<BaseTxEnvelope>,
    ) -> HandlerResult<TxResultWithState<BaseEvmTypes>> {
        self.execute_with(tx, |executed, _| executed.detach())
    }

    /// [`Self::execute_transaction`], also streaming into `reads` the storage slots the
    /// transaction loaded (in reverted frames too) of accounts an earlier transaction of the block
    /// run this way wiped or deleted, with every account change. evm2 serves those slots as zero
    /// from its block cache without asking the database, and base-reth's execution witness still
    /// names them; every other slot the transaction loads, the database read already shows.
    pub fn execute_transaction_reading(
        &mut self,
        tx: &Recovered<BaseTxEnvelope>,
        reads: &mut impl StateChangeSink<Error = core::convert::Infallible>,
    ) -> HandlerResult<()> {
        let detached = self.execute_with(tx, |executed, _| executed.detach())?;
        let mut slots = WipedSlots { wiped: &self.wiped, wipes: Vec::new(), inner: reads };
        let Ok(()) = detached.pending_state.visit(&mut Tee::new(&mut Committed(&mut self.block_state), &mut slots));
        let wipes = slots.wipes;
        self.wiped.extend(wipes);
        self.evm.overlay_db_mut().commit_pending(&detached.pending_state);
        Ok(())
    }

    /// Commits a transaction [`Self::execute_transaction_detached`] ran.
    pub fn commit_detached(&mut self, detached: &TxResultWithState<BaseEvmTypes>) {
        let Ok(()) = detached.pending_state.visit(&mut self.block_state);
        self.evm.commit_source(&detached.pending_state);
    }

    /// Returns the EVM, to install an inspector on it.
    pub const fn evm_mut(&mut self) -> &mut Evm<'a, BaseEvmTypes> {
        &mut self.evm
    }

    /// Runs `tx` with the block's checks and receipt bookkeeping, resolving its state with `finish`.
    fn execute_with<R>(
        &mut self,
        tx: &Recovered<BaseTxEnvelope>,
        finish: impl FnOnce(ExecutedTx<'_, 'a, BaseEvmTypes>, &mut BlockStateAccumulator) -> R,
    ) -> HandlerResult<R> {
        let ty = tx.ty();
        let is_deposit = tx.is_deposit();
        let signer = tx.signer();

        // Reject a transaction whose reserved gas exceeds the block's remaining gas, before
        // executing it. For a Base transaction the reservation adds the payer's
        // authentication gas (metered on top of the sender-signed gas limit), matching the
        // reference `reserved_block_gas`. Pre-Regolith deposits are exempt (matching the reference's
        // `is_regolith || !is_deposit` guard); every other transaction is checked.
        let mut reserved_gas = tx.gas_limit();
        if let Some(signed) = tx.as_base_tx() {
            reserved_gas = reserved_gas.saturating_add(IntrinsicGas::payer_auth_cost_of(signed));
        }
        let block_gas_limit = self.evm.block().gas_limit.saturating_to::<u64>();
        let block_available_gas = block_gas_limit.saturating_sub(self.gas_used);
        let deposit_gas_accounting =
            self.evm.config_spec_id().is_feature_enabled(BaseFeature::DepositGasAccounting);
        if reserved_gas > block_available_gas && (deposit_gas_accounting || !is_deposit) {
            return Err(HandlerError::external(BlockGasLimitExceeded {
                transaction_gas_limit: reserved_gas,
                block_available_gas,
            }));
        }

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
            let scalar = L1BlockInfo::da_footprint_gas_scalar(&mut self.evm)?;
            let footprint = L1FeeParams {
                da_footprint_gas_scalar: Some(U256::from(scalar)),
                ..L1FeeParams::default()
            }
            .jovian_da_footprint(enveloped);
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

        // The L1 fee parameters are read once per block, before the first non-deposit
        // transaction runs, from the state the deposits before it left.
        if !is_deposit && !self.l1_loaded {
            let spec = self.evm.config_spec_id();
            self.evm.ext_mut().l1 = L1BlockInfo::fetch(&mut self.evm, spec)?;
            self.l1_loaded = true;
        }

        // The deposit receipt records the depositor's nonce *before* the deposit executes (and
        // bumps it), read untracked so it does not perturb execution. Matches the reference.
        let deposit_nonce = if is_deposit {
            let nonce = self
                .evm
                .state_mut()
                .account_info_untracked(&signer)
                .map_err(HandlerError::Fatal)?
                .map(|info| info.nonce)
                .unwrap_or_default();
            Some(nonce)
        } else {
            None
        };

        let executed = self.evm.transact(tx)?;
        let result = executed.result();
        let success = result.status;
        let logs = result.logs.clone();
        let output = if success || result.stop == InstrStop::Revert { result.output.clone() } else { Bytes::new() };
        let committed_phases = result.ext.committed_phases;
        // Fail on overflow rather than silently saturating, which would corrupt this and every
        // later receipt's cumulative gas. Practically unreachable given the block-gas pre-check
        // above, but kept as a hard guard against a corrupted cumulative total.
        self.gas_used = self
            .gas_used
            .checked_add(result.tx_gas_used())
            .ok_or_else(|| HandlerError::external(CumulativeGasOverflow))?;
        let cumulative_gas_used = self.gas_used;
        // Accumulate the DA footprint metered above (zero for deposits and before Jovian).
        self.da_footprint_used = self.da_footprint_used.saturating_add(tx_da_footprint);
        let finished = finish(executed, &mut self.block_state);

        let receipt = Receipt { status: Eip658Value::Eip658(success), cumulative_gas_used, logs };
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
                BASE_TX_TYPE_ID => BaseReceiptEnvelope::Base(
                    receipt.map_receipt(|inner| TxBaseReceipt::new(inner, committed_phases)),
                ),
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
        self.outputs.push(output);
        Ok(finished)
    }

    /// Finalizes the block, returning the EVM, the execution result (receipts + gas used), and
    /// the accumulated block-state delta.
    pub fn finish(self) -> (Evm<'a, BaseEvmTypes>, BlockExecutionResult, BlockStateAccumulator) {
        let result = BlockExecutionResult {
            receipts: self.receipts,
            outputs: self.outputs,
            gas_used: self.gas_used,
            blob_gas_used: self.da_footprint_used,
        };
        (self.evm, result, self.block_state)
    }
}

/// The changes of a detached transaction's [`evm2::evm::PendingState`] that committing it in
/// place streams ([`ExecutedTx::commit_with`]): no reads, and accounts only when their info
/// changed (the pending state also reports created or selfdestructed ones that did not).
#[derive(Debug)]
pub struct Committed<S>(pub S);

impl<S: StateChangeSink> StateChangeSink for Committed<S> {
    type Error = S::Error;

    fn bytecode(&mut self, code_hash: B256, code: &evm2::bytecode::Bytecode) -> Result<(), Self::Error> {
        self.0.bytecode(code_hash, code)
    }

    fn account(&mut self, change: evm2::evm::AccountChangeRef<'_>) -> Result<(), Self::Error> {
        if change.original == change.current {
            return Ok(());
        }
        self.0.account(change)
    }

    fn storage_wipe(&mut self, address: Address) -> Result<(), Self::Error> {
        self.0.storage_wipe(address)
    }

    fn storage(&mut self, change: evm2::evm::StorageChange) -> Result<(), Self::Error> {
        self.0.storage(change)
    }
}

/// The storage slots of the accounts in `wiped` streamed to `inner`, with every account change,
/// collecting the accounts a transaction wipes or deletes in `wipes`.
#[derive(Debug)]
pub struct WipedSlots<'w, S> {
    /// Accounts whose storage the block wiped before the transaction.
    pub wiped: &'w [Address],
    /// Accounts whose storage the transaction wiped or deleted.
    pub wipes: Vec<Address>,
    /// The sink.
    pub inner: S,
}

impl<S: StateChangeSink> StateChangeSink for WipedSlots<'_, S> {
    type Error = S::Error;

    fn account(&mut self, change: evm2::evm::AccountChangeRef<'_>) -> Result<(), Self::Error> {
        if change.current.is_none() {
            self.wipes.push(change.address);
        }
        self.inner.account(change)
    }

    fn storage_wipe(&mut self, address: Address) -> Result<(), Self::Error> {
        self.wipes.push(address);
        Ok(())
    }

    fn storage(&mut self, change: evm2::evm::StorageChange) -> Result<(), Self::Error> {
        if !self.wiped.contains(&change.address) {
            return Ok(());
        }
        self.inner.storage(change)
    }

    fn storage_read(&mut self, address: Address, key: U256, value: U256) -> Result<(), Self::Error> {
        if !self.wiped.contains(&address) {
            return Ok(());
        }
        self.inner.storage_read(address, key, value)
    }
}
