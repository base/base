use alloc::{boxed::Box, sync::Arc};
use core::fmt;

use alloy_consensus::{Eip658Value, Receipt};
use alloy_eip7928::{BlockAccessIndex, BlockAccessList};
use alloy_primitives::map::AddressMap;
use base_common_chains::{BaseFeature, BaseUpgrade, Upgrades};
use base_common_consensus::{BaseReceipt, BaseTransactionSigned, OpTxType};
use base_common_evm::{L1BlockInfo, SimulationEncoding};
use base_common_evm2::{
    BaseBlockExecutionCtx, BaseBlockExecutor as NativeExecutor, BaseEvmTypes, BaseForkActivations,
    BaseTxEnvelope, CumulativeGasOverflow, DaFootprintAboveGasLimit,
};
use base_common_flz::{flz_compress_len, tx_estimated_size_fjord_from_fastlz_size};
use evm2::{
    Evm, EvmFeatures, TxResultWithState,
    block::{
        AccountUpdate, BlockState, TransactionChanges,
        bundle_state::StorageSlot,
        ethereum::execution::{
            commit_detached_transaction, execute_transaction_without_commit, map_transaction_error,
        },
    },
    evm::{Bal, StateChangeSink, StateChangeSource},
};
use reth_evm::{
    BlockExecutionError, BlockExecutionOutput, BlockExecutor, BlockTransactionResult,
    BlockValidationError, BundleState, ExecutorTx, GasOutput, RecoveredTx, StateUpdate,
};
use reth_execution_types::BlockExecutionResult;
use reth_primitives_traits::Recovered;

use crate::BaseReceiptBuilder;

/// Adapts the node's fork schedule to Base's EVM2 transition hooks.
#[derive(Debug)]
pub struct BaseForkSchedule<'a, S>(pub &'a S);
impl<S: Upgrades> BaseForkActivations for BaseForkSchedule<'_, S> {
    fn is_active_at_timestamp(&self, upgrade: BaseUpgrade, timestamp: u64) -> bool {
        self.0.fork_condition(upgrade).active_at_timestamp(timestamp)
    }
}

/// Detached transaction result with metadata required for ordered commit.
#[derive(Debug)]
pub struct BaseTxResult {
    result: TxResultWithState<BaseEvmTypes>,
    ty: OpTxType,
    deposit_nonce: Option<u64>,
    footprint: u64,
}
impl BlockTransactionResult<BaseEvmTypes> for BaseTxResult {
    fn result(&self) -> &TxResultWithState<BaseEvmTypes> {
        &self.result
    }
    fn into_result(self) -> TxResultWithState<BaseEvmTypes> {
        self.result
    }
}

/// Reth block executor over Base's native transaction handlers and transition hooks.
pub struct BaseBlockExecutor<'a, R, S> {
    inner: NativeExecutor<'a>,
    builder: &'a R,
    schedule: BaseForkSchedule<'a, S>,
    state: BlockState,
    output: BlockExecutionResult<BaseReceipt>,
    hook: Option<Box<dyn FnMut(StateUpdate) + Send>>,
    fees_loaded: bool,
}
impl<R, S> fmt::Debug for BaseBlockExecutor<'_, R, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BaseBlockExecutor").field("output", &self.output).finish_non_exhaustive()
    }
}
impl<'a, R, S: Upgrades> BaseBlockExecutor<'a, R, S> {
    /// Creates an executor with no committed transactions.
    pub fn new(
        evm: Evm<'a, BaseEvmTypes>,
        ctx: BaseBlockExecutionCtx,
        builder: &'a R,
        spec: &'a S,
    ) -> Self {
        Self {
            inner: NativeExecutor::new(evm, ctx),
            builder,
            schedule: BaseForkSchedule(spec),
            state: BlockState::new(),
            output: Default::default(),
            hook: None,
            fees_loaded: false,
        }
    }
    /// Returns the accumulated block state.
    pub const fn block_state(&self) -> &BlockState {
        &self.state
    }
    /// Checks the feature against the configured schedule at this block's timestamp.
    pub fn active(&self, feature: BaseFeature) -> bool {
        self.schedule.is_feature_active_at_timestamp(
            feature,
            self.inner.evm().block().timestamp.saturating_to(),
        )
    }
}
impl<'a, R: BaseReceiptBuilder, S: Upgrades> BlockExecutor for BaseBlockExecutor<'a, R, S> {
    type Transaction = BaseTransactionSigned;
    type Receipt = BaseReceipt;
    type Evm = Evm<'a, BaseEvmTypes>;
    type TransactionResultWithState = BaseTxResult;
    type BlockAccessList = Bal;
    fn evm(&self) -> &Self::Evm {
        self.inner.evm()
    }
    fn evm_mut(&mut self) -> &mut Self::Evm {
        self.inner.evm_mut()
    }
    fn set_state_hook(&mut self, hook: impl FnMut(StateUpdate) + Send + 'static) -> bool {
        self.hook = Some(Box::new(hook));
        true
    }
    fn convert_block_access_list(list: &BlockAccessList) -> Result<Bal, BlockExecutionError> {
        Bal::try_from(list.as_slice()).map_err(BlockExecutionError::other)
    }
    fn set_block_access_list(&mut self, list: Arc<Bal>) {
        self.evm_mut().state_mut().set_bal(list);
    }
    fn set_block_access_index(&mut self, index: BlockAccessIndex) {
        self.evm_mut().state_mut().set_bal_index(index);
    }
    fn enable_block_access_list_builder(&mut self) {
        self.evm_mut().state_mut().enable_bal_builder();
        self.evm_mut().state_mut().reset_bal_index();
    }
    fn take_block_access_list(&mut self) -> Option<BlockAccessList> {
        self.evm_mut().state_mut().take_bal_builder().map(Into::into)
    }
    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        self.inner.apply_pre_execution().map_err(BlockExecutionError::other)?;
        self.inner.apply_transition_hooks(&self.schedule).map_err(BlockExecutionError::other)?;
        let native = core::mem::take(self.inner.block_state_mut());
        if !native.is_empty() {
            let mut changes = TransactionChanges::default();
            native.visit(&mut changes).unwrap();
            // The native accumulator elides unchanged account headers. TransactionChanges
            // otherwise interprets storage-only updates as writes to an empty account.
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
            for address in
                native.storage_wipes().chain(native.storage().map(|(key, _)| key.address()))
            {
                if let alloy_primitives::map::Entry::Vacant(entry) = accounts.entry(address) {
                    let info = self
                        .evm_mut()
                        .state_mut()
                        .account_info_untracked(&address)
                        .map_err(BlockExecutionError::other)?;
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
            self.state.commit(&changes);
            if let Some(hook) = &mut self.hook {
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
        }
        Ok(())
    }
    fn into_state(self) -> BundleState {
        self.state.into_bundle()
    }
    fn validate_transaction_gas_limit(
        &mut self,
        transaction_gas_limit: u64,
    ) -> Result<(), BlockExecutionError> {
        let block_available_gas = self
            .evm()
            .block()
            .gas_limit
            .saturating_to::<u64>()
            .saturating_sub(self.output.gas_used);
        if transaction_gas_limit > block_available_gas {
            return Err(BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit,
                block_available_gas,
            }
            .into());
        }
        Ok(())
    }
    fn execute_transaction_without_commit(
        &mut self,
        transaction: impl ExecutorTx<Self>,
    ) -> Result<BaseTxResult, BlockExecutionError> {
        let (mut env, tx) = transaction.into_parts();
        if self.evm().state().bal_builder().is_some() {
            self.set_block_access_index(BlockAccessIndex::new(
                self.output.receipts.len() as u64 + 1,
            ));
        }
        let deposit = env.is_deposit();
        if !deposit || self.active(BaseFeature::DepositGasAccounting) {
            self.validate_transaction_gas_limit(env.gas_limit())?;
        }
        if !deposit && !self.fees_loaded {
            L1BlockInfo::refresh(self.evm_mut()).map_err(BlockExecutionError::other)?;
            self.fees_loaded = true;
        }
        // Simulation passes an empty envelope. DA admission still uses its signed size.
        let simulated = env
            .enveloped()
            .is_some_and(|bytes| bytes.is_empty())
            .then(|| tx.tx().simulation_encoded_2718());
        let footprint = if !deposit && self.active(BaseFeature::DaFootprint) {
            let encoded =
                simulated.as_ref().or_else(|| env.enveloped()).map_or(&[][..], AsRef::as_ref);
            // Reuse the compression pass in the L1 fee handler for signed transactions.
            let size = flz_compress_len(encoded);
            if simulated.is_none() {
                env.inner_mut().set_fastlz_size(size);
            }
            let bytes = tx_estimated_size_fjord_from_fastlz_size(size) / 1_000_000;
            let scalar = self.evm().block().ext.da_footprint_gas_scalar.unwrap_or_default();
            let footprint = bytes.saturating_mul(scalar.saturating_to());
            let available = self
                .evm()
                .block()
                .gas_limit
                .saturating_to::<u64>()
                .saturating_sub(self.output.blob_gas_used);
            if footprint > available {
                return Err(BlockValidationError::other(DaFootprintAboveGasLimit {
                    transaction_da_footprint: footprint,
                    available_block_da_footprint: available,
                })
                .into());
            }
            footprint
        } else {
            0
        };
        if let Some(encoded) = simulated
            && self.evm().version().feature(EvmFeatures::FEE_CHARGE)
        {
            env = Recovered::new_unchecked(
                BaseTxEnvelope::from_encoded(tx.tx(), encoded),
                env.signer(),
            );
        }
        let deposit_nonce = if deposit && self.active(BaseFeature::DepositNonce) {
            Some(
                self.evm_mut()
                    .state_mut()
                    .account_info_untracked(tx.signer())
                    .map_err(BlockExecutionError::other)?
                    .unwrap_or_default()
                    .nonce,
            )
        } else {
            None
        };
        let result = execute_transaction_without_commit(self.evm_mut(), &env)
            .map_err(|err| map_transaction_error(err, tx.tx().tx_hash()))?;
        Ok(BaseTxResult { result, ty: tx.tx().tx_type(), deposit_nonce, footprint })
    }
    fn commit_transaction(
        &mut self,
        output: BaseTxResult,
    ) -> Result<GasOutput, BlockExecutionError> {
        let used = output.result.result.tx_gas_used();
        let cumulative_gas_used = self
            .output
            .gas_used
            .checked_add(used)
            .ok_or_else(|| BlockExecutionError::other(CumulativeGasOverflow))?;
        let hook = &mut self.hook;
        let result = commit_detached_transaction(
            self.inner.evm_mut(),
            &mut self.state,
            hook.is_some(),
            &mut |update| {
                if let Some(hook) = hook {
                    hook(update);
                }
            },
            output.result,
        );
        let gas = GasOutput::new(used, result.state_gas_spent());
        self.output.gas_used = cumulative_gas_used;
        self.output.blob_gas_used = self.output.blob_gas_used.saturating_add(output.footprint);
        let version = (output.ty == OpTxType::Deposit
            && self.active(BaseFeature::DepositReceiptVersion))
        .then_some(1);
        let receipt = Receipt {
            status: Eip658Value::Eip658(result.status),
            cumulative_gas_used,
            logs: result.logs,
        };
        self.output.receipts.push(self.builder.build_receipt(
            output.ty,
            receipt,
            output.deposit_nonce,
            version,
        ));
        Ok(gas)
    }
    fn receipts(&self) -> &[BaseReceipt] {
        &self.output.receipts
    }
    fn finish_with_block_access_list(
        mut self,
    ) -> Result<(BlockExecutionOutput<BaseReceipt>, Option<BlockAccessList>), BlockExecutionError>
    {
        let bal = self.take_block_access_list();
        Ok((BlockExecutionOutput::new(self.output, self.state.into_bundle()), bal))
    }
}
