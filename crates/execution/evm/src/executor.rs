use alloc::{boxed::Box, sync::Arc, vec::Vec};

use alloy_consensus::{Signed, transaction::TxHashRef};
use alloy_eip7928::BlockAccessList;
use alloy_eips::{Encodable2718, eip7685::Requests};
use alloy_primitives::{B256, Signature, uint};
use base_common_chains::{BaseUpgrade, Upgrades};
use base_common_consensus::{BaseReceipt, BaseTransactionSigned, BaseTxEnvelope};
use base_common_evm2::{
    BaseBlockExecutionCtx, BaseBlockExecutor, BaseBlockState, BaseEvmTypes, BaseExecutedTx,
    BaseForkActivations, BlockGasLimitExceeded, PreExecutionError,
};
use evm2::{
    AnyError, Evm, PendingState,
    evm::{Bal, BlockAccessIndex},
    registry::HandlerError,
};
use reth_evm::{
    BlockExecutionError, BlockExecutionOutput, BlockExecutor, BlockValidationError, ExecutorTx,
    GasOutput, InternalBlockExecutionError, RecoveredTx, execute::map_handler_error,
};
use reth_execution_types::{BlockExecutionResult, BlockState, StateUpdate};

use crate::BaseInvalidTxError;

/// Executes Base blocks for Reth on top of the shared [`BaseBlockExecutor`].
///
/// The shared executor owns the Base execution rules; this adapter maps its errors onto Reth's
/// block-execution errors, keeps the block's state as Reth's [`BlockState`], streams per-commit
/// state updates to the installed state hook, and maintains the EIP-7928 block access list index.
#[derive(Debug)]
pub struct BaseRethBlockExecutor<'a, ChainSpec> {
    inner: BaseBlockExecutor<'a, BaseRethBlockState>,
    chain_spec: &'a Arc<ChainSpec>,
}

impl<'a, ChainSpec: Upgrades> BaseRethBlockExecutor<'a, ChainSpec> {
    /// Creates an executor for the block configured in `evm`.
    pub fn new(
        evm: Evm<'a, BaseEvmTypes>,
        ctx: BaseBlockExecutionCtx,
        chain_spec: &'a Arc<ChainSpec>,
    ) -> Self {
        let inner = BaseBlockExecutor::with_block_state(evm, ctx, BaseRethBlockState::default());
        Self { inner, chain_spec }
    }

    /// Points the block access list builder at the next transaction, when it is enabled.
    fn set_transaction_block_access_index(&mut self) {
        let index = self.inner.receipts().len() as u64 + 1;
        let state = self.inner.evm_mut().state_mut();
        if state.bal_builder().is_some() {
            state.set_bal_index(BlockAccessIndex::new(index));
        }
    }
}

impl<'a, ChainSpec: Upgrades> BlockExecutor for BaseRethBlockExecutor<'a, ChainSpec> {
    type Transaction = BaseTransactionSigned;
    type Receipt = BaseReceipt;
    type Evm = Evm<'a, BaseEvmTypes>;
    type TransactionResultWithState = BaseExecutedTx;
    type BlockAccessList = Bal;

    fn evm(&self) -> &Self::Evm {
        self.inner.evm()
    }

    fn evm_mut(&mut self) -> &mut Self::Evm {
        self.inner.evm_mut()
    }

    fn set_state_hook(&mut self, hook: impl FnMut(StateUpdate) + Send + 'static) -> bool {
        self.inner.block_state_mut().hook = Some(Box::new(hook));
        true
    }

    fn convert_block_access_list(
        block_access_list: &BlockAccessList,
    ) -> Result<Self::BlockAccessList, BlockExecutionError> {
        Bal::try_from(block_access_list.as_slice()).map_err(BlockExecutionError::other)
    }

    fn set_block_access_list(&mut self, block_access_list: Arc<Self::BlockAccessList>) {
        self.inner.evm_mut().state_mut().set_bal(block_access_list);
    }

    fn set_block_access_index(&mut self, index: BlockAccessIndex) {
        self.inner.evm_mut().state_mut().set_bal_index(index);
    }

    fn enable_block_access_list_builder(&mut self) {
        let state = self.inner.evm_mut().state_mut();
        state.enable_bal_builder();
        state.reset_bal_index();
    }

    fn take_block_access_list(&mut self) -> Option<BlockAccessList> {
        self.inner.evm_mut().state_mut().take_bal_builder().map(Into::into)
    }

    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        self.inner.apply_pre_execution().map_err(pre_execution_error)?;
        self.inner
            .apply_transition_hooks(&UpgradeActivations(self.chain_spec.as_ref()))
            .map_err(map_handler_error)
    }

    fn into_state(self) -> reth_evm::BundleState {
        let (_, _, block_state) = self.inner.finish();
        block_state.state.into_bundle()
    }

    /// Checks a gas limit against the block's remaining gas. Block execution additionally reserves
    /// a Base transaction's payer-authentication gas and exempts pre-Regolith deposits.
    fn validate_transaction_gas_limit(
        &mut self,
        gas_limit: u64,
    ) -> Result<(), BlockExecutionError> {
        let block_gas_limit = self.inner.evm().block().gas_limit.saturating_to::<u64>();
        let block_available_gas = block_gas_limit.saturating_sub(self.inner.gas_used());
        if gas_limit > block_available_gas {
            return Err(BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit: gas_limit,
                block_available_gas,
            }
            .into());
        }
        Ok(())
    }

    fn execute_transaction_without_commit(
        &mut self,
        transaction: impl ExecutorTx<Self>,
    ) -> Result<Self::TransactionResultWithState, BlockExecutionError> {
        let (tx_env, tx) = transaction.into_parts();
        self.set_transaction_block_access_index();
        self.inner
            .execute_transaction_without_commit_with_da_fallback(&tx_env, || {
                simulation_encoded_2718(tx.tx())
            })
            .map_err(|error| transaction_error(error, *TxHashRef::tx_hash(tx.tx())))
    }

    fn commit_transaction(
        &mut self,
        output: Self::TransactionResultWithState,
    ) -> Result<GasOutput, BlockExecutionError> {
        self.set_transaction_block_access_index();
        let tx_gas_used =
            self.inner.commit_transaction(output).map_err(BlockExecutionError::other)?;
        Ok(GasOutput::new(tx_gas_used, 0))
    }

    fn receipts(&self) -> &[Self::Receipt] {
        self.inner.receipts()
    }

    fn finish_with_block_access_list(
        self,
    ) -> Result<(BlockExecutionOutput<Self::Receipt>, Option<BlockAccessList>), BlockExecutionError>
    {
        let (output, bal) = self.finish_with_prepared_block_access_list()?;
        Ok((output, bal.map(Into::into)))
    }

    fn finish_with_prepared_block_access_list(
        mut self,
    ) -> Result<(BlockExecutionOutput<Self::Receipt>, Option<Bal>), BlockExecutionError> {
        let block_access_list = self.inner.evm_mut().state_mut().take_bal_builder();
        let (_, result, block_state) = self.inner.finish();
        let output = BlockExecutionOutput::new(
            BlockExecutionResult {
                receipts: result.receipts,
                requests: Requests::default(),
                gas_used: result.gas_used,
                blob_gas_used: result.blob_gas_used,
            },
            block_state.state.into_bundle(),
        );
        Ok((output, block_access_list))
    }
}

/// Clears any installed per-commit state hook on a block executor.
pub trait ClearStateHook {
    /// Removes the installed state hook so subsequent commits skip building [`StateUpdate`]s.
    fn clear_state_hook(&mut self);
}

impl<ChainSpec> ClearStateHook for BaseRethBlockExecutor<'_, ChainSpec> {
    fn clear_state_hook(&mut self) {
        self.inner.block_state_mut().hook = None;
    }
}

/// The block state of a [`BaseRethBlockExecutor`]: Reth's [`BlockState`], plus the hook that
/// receives each commit's state update.
#[derive(Default)]
pub struct BaseRethBlockState {
    /// The block's account transitions.
    pub state: BlockState,
    /// Receives the state update of every commit, when installed.
    pub hook: Option<Box<dyn FnMut(StateUpdate) + Send>>,
}

impl core::fmt::Debug for BaseRethBlockState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BaseRethBlockState")
            .field("state", &self.state)
            .field("hook", &self.hook.is_some())
            .finish()
    }
}

impl BaseBlockState for BaseRethBlockState {
    fn commit(&mut self, evm: &mut Evm<'_, BaseEvmTypes>, state: PendingState) {
        let mut update = self.hook.is_some().then(StateUpdate::default);
        for changes in state.account_changes() {
            self.state.commit_account_changes(changes, update.as_mut());
        }
        if let (Some(hook), Some(update)) = (self.hook.as_mut(), update)
            && !update.is_empty()
        {
            hook(update);
        }
        evm.state_mut().set_pending_state(state);
        evm.state_mut().commit_transaction();
    }
}

/// A chain spec's Base upgrade schedule, as the transition hooks read it.
#[derive(Debug)]
pub struct UpgradeActivations<'a, ChainSpec>(pub &'a ChainSpec);

impl<ChainSpec: Upgrades> BaseForkActivations for UpgradeActivations<'_, ChainSpec> {
    fn is_active_at_timestamp(&self, upgrade: BaseUpgrade, timestamp: u64) -> bool {
        self.0.fork_condition(upgrade).active_at_timestamp(timestamp)
    }
}

/// Maps a pre-execution error onto the matching Reth block-validation error.
fn pre_execution_error(error: HandlerError) -> BlockExecutionError {
    match error.external_ref::<PreExecutionError>() {
        Some(PreExecutionError::MissingParentBeaconBlockRoot) => {
            BlockValidationError::MissingParentBeaconBlockRoot.into()
        }
        Some(&PreExecutionError::CancunGenesisParentBeaconBlockRootNotZero {
            parent_beacon_block_root,
        }) => BlockValidationError::CancunGenesisParentBeaconBlockRootNotZero {
            parent_beacon_block_root,
        }
        .into(),
        None => map_handler_error(error),
    }
}

/// Maps a transaction's execution error onto Reth's block-execution errors, keeping invalid
/// transactions classifiable through [`reth_evm::InvalidTxError`].
///
/// Pool transactions that fail with [`BlockValidationError::InvalidTx`] are skipped by the payload
/// builder rather than aborting block construction:
/// - `HandlerError::Database` is classified by `DatabaseError::is_fatal()`: provider/state-read
///   failures set `fatal == true` and stay [`InternalBlockExecutionError::EVM`]; non-fatal database
///   errors are reserved by EVM2 for invalid block inputs such as BAL mismatches
///   ([`BlockValidationError::EVM`]).
/// - `HandlerError::Fatal` (e.g., host storage faults, `TxBaseError::FatalStorage`, or fatal
///   precompile faults) and `HandlerError::WrongTransactionType` are never caused by valid pool
///   input and remain [`InternalBlockExecutionError::EVM`].
fn transaction_error(error: HandlerError, hash: B256) -> BlockExecutionError {
    if let Some(&BlockGasLimitExceeded { transaction_gas_limit, block_available_gas }) =
        error.external_ref()
    {
        return BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
            transaction_gas_limit,
            block_available_gas,
        }
        .into();
    }
    let error = match BaseInvalidTxError::try_from(error) {
        Ok(error) => {
            return BlockValidationError::InvalidTx { hash, error: Box::new(error) }.into();
        }
        Err(error) => error,
    };
    if let HandlerError::Database(database_error) = &error
        && !database_error.is_fatal()
    {
        BlockValidationError::EVM { hash, error: AnyError::new(error) }.into()
    } else {
        InternalBlockExecutionError::EVM { hash, error: AnyError::new(error) }.into()
    }
}

/// Full-width placeholder signature for pricing simulated calls.
///
/// `r` and `s` are fixed, incompressible 32-byte values so an encoding carrying them has the
/// length and `FastLZ` size of a signed transaction rather than the zero signature `eth_simulateV1`
/// attaches (~64 bytes shorter).
const SIMULATION_SIGNATURE: Signature = Signature::new(
    uint!(0x61b76954f202204169b91da65dc54f540c2a11b327ab49d044d8a5ea955aab09_U256),
    uint!(0x6f7112eabafd3d109fe0d44d4f86f01b6093264a18ab4e8ffb350136622c28e8_U256),
    false,
);

/// Returns the EIP-2718 encoding with [`SIMULATION_SIGNATURE`] in place of the signature, or the
/// plain encoding for unsigned variants (deposits and Base transactions).
fn simulation_encoded_2718(tx: &BaseTxEnvelope) -> Vec<u8> {
    let priced: BaseTxEnvelope = match tx {
        BaseTxEnvelope::Legacy(tx) => {
            Signed::new_unhashed(tx.tx().clone(), SIMULATION_SIGNATURE).into()
        }
        BaseTxEnvelope::Eip2930(tx) => {
            Signed::new_unhashed(tx.tx().clone(), SIMULATION_SIGNATURE).into()
        }
        BaseTxEnvelope::Eip1559(tx) => {
            Signed::new_unhashed(tx.tx().clone(), SIMULATION_SIGNATURE).into()
        }
        BaseTxEnvelope::Eip7702(tx) => {
            Signed::new_unhashed(tx.tx().clone(), SIMULATION_SIGNATURE).into()
        }
        BaseTxEnvelope::Base(_) | BaseTxEnvelope::Deposit(_) => return tx.encoded_2718(),
    };
    priced.encoded_2718()
}

#[cfg(test)]
mod tests {
    use alloy_primitives::U256;
    use base_common_evm2::DaFootprintAboveGasLimit;
    use evm2::DatabaseError;

    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("test db error")]
    struct TestDbError;

    #[derive(Debug, thiserror::Error)]
    #[error("bad payer signature")]
    struct TestBaseTxRejection;

    #[test]
    fn transaction_error_maps_pool_invalid_txs_to_invalid_tx() {
        let hash = B256::repeat_byte(0x11);
        let cases = [
            HandlerError::InsufficientFunds { balance: U256::ZERO, fee: U256::from(100) },
            HandlerError::external(DaFootprintAboveGasLimit {
                transaction_da_footprint: 50_000,
                available_block_da_footprint: 21_000,
            }),
            HandlerError::IntrinsicGasTooLow { required: 21_000, got: 10_000 },
            HandlerError::TxGasLimitGreaterThanCap { gas_limit: 30_000_000, cap: 16_777_216 },
            HandlerError::UnsupportedTransactionType(99),
            HandlerError::external(TestBaseTxRejection),
            HandlerError::InvalidNonce { expected: 5, got: 4 },
        ];

        for err in cases {
            let mapped = transaction_error(err, hash);
            assert!(
                matches!(mapped, BlockExecutionError::Validation(BlockValidationError::InvalidTx { hash: h, .. }) if h == hash),
                "expected InvalidTx, got {mapped:?}"
            );
        }

        // Verify InvalidTxError classification helpers used by the payload builder.
        let BlockExecutionError::Validation(BlockValidationError::InvalidTx { error, .. }) =
            transaction_error(HandlerError::InvalidNonce { expected: 5, got: 4 }, hash)
        else {
            panic!("expected InvalidTx");
        };
        assert!(error.is_nonce_too_low());

        let BlockExecutionError::Validation(BlockValidationError::InvalidTx { error, .. }) =
            transaction_error(
                HandlerError::TxGasLimitGreaterThanCap { gas_limit: 30_000_000, cap: 16_777_216 },
                hash,
            )
        else {
            panic!("expected InvalidTx");
        };
        assert!(error.is_gas_limit_too_high());

        let BlockExecutionError::Validation(BlockValidationError::InvalidTx { error, .. }) =
            transaction_error(
                HandlerError::IntrinsicGasTooLow { required: 21_000, got: 10_000 },
                hash,
            )
        else {
            panic!("expected InvalidTx");
        };
        assert!(error.is_gas_limit_too_low());
    }

    #[test]
    fn transaction_error_classifies_block_gas_database_and_fatal_errors() {
        let hash = B256::repeat_byte(0x22);

        let block_gas = transaction_error(
            HandlerError::external(BlockGasLimitExceeded {
                transaction_gas_limit: 100,
                block_available_gas: 50,
            }),
            hash,
        );
        assert!(matches!(
            block_gas,
            BlockExecutionError::Validation(
                BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                    transaction_gas_limit: 100,
                    block_available_gas: 50,
                }
            )
        ));

        let fatal_db =
            transaction_error(HandlerError::Database(DatabaseError::new(TestDbError, true)), hash);
        assert!(matches!(
            fatal_db,
            BlockExecutionError::Internal(InternalBlockExecutionError::EVM { hash: h, .. }) if h == hash
        ));

        let non_fatal_db =
            transaction_error(HandlerError::Database(DatabaseError::new(TestDbError, false)), hash);
        assert!(matches!(
            non_fatal_db,
            BlockExecutionError::Validation(BlockValidationError::EVM { hash: h, .. }) if h == hash
        ));

        let fatal = transaction_error(HandlerError::Fatal(AnyError::new(TestDbError)), hash);
        assert!(matches!(
            fatal,
            BlockExecutionError::Internal(InternalBlockExecutionError::EVM { hash: h, .. }) if h == hash
        ));

        let wrong_type =
            transaction_error(HandlerError::WrongTransactionType { expected: 0x7b }, hash);
        assert!(matches!(
            wrong_type,
            BlockExecutionError::Internal(InternalBlockExecutionError::EVM { hash: h, .. }) if h == hash
        ));
    }
}
